//! High-level camera controller, Phase 0 motion engine, single-axis locking,
//! guaranteed-stop continuous jog sessions, and remote sleep/wake.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::time::{sleep, sleep_until};
use uuid::Uuid;

use crate::config::{
    CameraProfile, Config, DEFAULT_RECALL_SPEED, DEFAULT_ROLL_ENCODER_DEADBAND_DEG,
};
use crate::error::{Error, Result};
use crate::http::{GimbalTelemetry, HttpClient, PowerState, clamp_roll_bias, clamp_zoom};
use crate::shot::Shot;
use crate::visca::{PanTiltPosition, ViscaTransport, validate_pan_tilt_degrees};

/// Minimum pan magnitude on opposite sides of zero to consider a center-crossing move.
const CENTER_CROSS_PAN_EPS_DEG: f64 = 1.0;
/// Tilt threshold below which a center-crossing move arcs up to avoid `-90°` roll lock.
const CENTER_CROSS_TILT_THRESHOLD_DEG: f64 = -22.0;
/// Safe shallow center waypoint tilt used during cross-center arcs.
const SAFE_ARC_TILT_DEG: f64 = -15.0;
/// Maximum `x_joint_angle` discrepancy that automatic roll-encoder trim will attempt to correct.
const MAX_ROLL_TRIM_ERROR_DEG: f64 = 5.0;
/// Allowed pan/tilt arrival tolerance in degrees after settling.
const PAN_TILT_ARRIVAL_TOL_DEG: f64 = 1.5;
/// Allowed zoom arrival tolerance after verification retry.
const ZOOM_ARRIVAL_TOL: f64 = 0.15;
/// Allowed `roll_bias` readback tolerance (strictly below the `0.1°` step size).
const ROLL_BIAS_TOL_DEG: f64 = 0.06;

/// Single-axis lock mode for continuous joystick and game controller input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxisLock {
    /// Both pan and tilt respond simultaneously.
    #[default]
    Free,
    /// Only pan responds; tilt input is ignored.
    PanOnly,
    /// Only tilt responds; pan input is ignored.
    TiltOnly,
}

/// Normalized joystick / gamepad stick input (`-1.0..=1.0` per axis).
///
/// Convention: `+pan` = right, `+tilt` = up.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct JogInput {
    /// Horizontal pan input (`-1.0` = full left, `+1.0` = full right).
    pub pan: f64,
    /// Vertical tilt input (`-1.0` = full down, `+1.0` = full up).
    pub tilt: f64,
}

/// Response curve, sign, and deadman configuration for continuous [`JogSession`] moves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JogMapping {
    /// Stick deadzone magnitude (`0.0..0.95`, default `0.10`).
    pub deadzone: f64,
    /// Non-linear curve exponent (`>= 1.0`, default `1.6` for fine slow control).
    pub curve_exponent: f64,
    /// Maximum gimbal velocity sent to `/camera/sdk/ptz/gimbalcontrol` (`1..=100`).
    pub max_speed: i32,
    /// Whether the Tail 2 is mounted inverted (verified Phase 0 sign convention).
    pub inverted_mount: bool,
    /// Deadman timeout: if no jog update arrives within this window while moving, auto-stop.
    pub deadman_timeout: Duration,
}

impl Default for JogMapping {
    fn default() -> Self {
        Self {
            deadzone: 0.10,
            curve_exponent: 1.6,
            max_speed: 45,
            inverted_mount: true,
            deadman_timeout: Duration::from_millis(600),
        }
    }
}

impl JogMapping {
    /// Build a [`JogMapping`] wired to `cfg.inverted_mount`.
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            inverted_mount: cfg.inverted_mount,
            ..Self::default()
        }
    }

    /// Build a [`JogMapping`] wired to a specific [`CameraProfile`].
    pub fn from_camera_profile(cam: &CameraProfile) -> Self {
        Self {
            inverted_mount: cam.inverted_mount,
            ..Self::default()
        }
    }

    /// Map normalized joystick/controller input + [`AxisLock`] into `(pitch_speed, yaw_speed)`
    /// ready for `POST /camera/sdk/ptz/gimbalcontrol`.
    ///
    /// Rejects non-finite (`NaN`/`Infinity`) inputs rather than silently encoding them.
    pub fn map_speeds(&self, input: JogInput, axis_lock: AxisLock) -> Result<(i32, i32)> {
        if !input.pan.is_finite() || !input.tilt.is_finite() {
            return Err(Error::InvalidParameter(format!(
                "jog input must be finite, got pan={}, tilt={}",
                input.pan, input.tilt
            )));
        }
        let raw_pan = match axis_lock {
            AxisLock::TiltOnly => 0.0,
            AxisLock::Free | AxisLock::PanOnly => input.pan,
        };
        let raw_tilt = match axis_lock {
            AxisLock::PanOnly => 0.0,
            AxisLock::Free | AxisLock::TiltOnly => input.tilt,
        };

        let shaped_pan = self.shape_axis(raw_pan);
        let shaped_tilt = self.shape_axis(raw_tilt);
        let max_speed = f64::from(self.max_speed.clamp(1, 100));

        // Phase 0 verified on inverted mount:
        //   +yaw   -> increases pan (right)
        //   +pitch -> decreases tilt (down), so +tilt (up) maps to negative HTTP pitch.
        let yaw_speed = (shaped_pan * max_speed).round() as i32;
        let pitch_sign = if self.inverted_mount { -1.0 } else { 1.0 };
        let pitch_speed = (shaped_tilt * pitch_sign * max_speed).round() as i32;

        Ok((pitch_speed.clamp(-100, 100), yaw_speed.clamp(-100, 100)))
    }

    fn shape_axis(&self, value: f64) -> f64 {
        let clamped = value.clamp(-1.0, 1.0);
        let dz = self.deadzone.clamp(0.0, 0.95);
        let mag = clamped.abs();
        if mag <= dz {
            return 0.0;
        }
        let normalized = (mag - dz) / (1.0 - dz);
        let exp = self.curve_exponent.max(1.0);
        normalized.powf(exp).copysign(clamped)
    }
}

enum JogCmd {
    Update {
        input: JogInput,
        axis_lock: AxisLock,
        reply: oneshot::Sender<Result<()>>,
    },
    SetMapping(JogMapping),
    Stop {
        reply: oneshot::Sender<Result<()>>,
    },
    Shutdown {
        reply: oneshot::Sender<Result<()>>,
    },
}

/// Guaranteed-stop handle for continuous joystick / gamepad pan-tilt motion.
///
/// Backed by a dedicated Tokio worker task that owns the gimbal stop invariant:
/// - **Cancellation-safe:** cancelling or timing out [`Self::update`] does not corrupt stop tracking.
/// - **Retry on failed stop:** `is_moving()` stays `true` until a stop succeeds, and subsequent
///   centered updates or the deadman watchdog retry `gimbal_stop()`.
/// - **Deadman watchdog:** if updates stop arriving while moving (e.g., gamepad or UI disconnect),
///   the worker automatically stops the gimbal after `mapping.deadman_timeout`.
/// - **Thread-agnostic `Drop`:** dropping `JogSession` from a non-Tokio thread (such as a GPUI
///   UI thread) closes the command channel and wakes the Tokio worker to send `gimbal_stop()`.
/// - **Clean exit:** call [`Self::shutdown`] before Tokio runtime teardown to await confirmed stop.
#[derive(Debug)]
pub struct JogSession {
    cmd_tx: Option<mpsc::UnboundedSender<JogCmd>>,
    worker: Option<tokio::task::JoinHandle<()>>,
    moving: Arc<AtomicBool>,
}

impl JogSession {
    /// Spawn a new jog session on the currently active Tokio runtime.
    pub fn spawn(http: HttpClient, mapping: JogMapping) -> Self {
        let handle = tokio::runtime::Handle::current();
        Self::spawn_on(&handle, http, mapping)
    }

    /// Spawn a new jog session on an explicit Tokio runtime handle (safe to drop from non-Tokio threads).
    pub fn spawn_on(
        handle: &tokio::runtime::Handle,
        http: HttpClient,
        mapping: JogMapping,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let moving = Arc::new(AtomicBool::new(false));
        let worker_moving = Arc::clone(&moving);
        let worker = handle.spawn(run_jog_worker(http, mapping, cmd_rx, worker_moving));
        Self {
            cmd_tx: Some(cmd_tx),
            worker: Some(worker),
            moving,
        }
    }

    /// Update the mapping settings (deadzone, curve, max speed, mount orientation, deadman timeout).
    pub fn set_mapping(&self, mapping: JogMapping) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(JogCmd::SetMapping(mapping));
        }
    }

    /// Returns `true` while the gimbal may still be moving (cleared only on confirmed stop).
    pub fn is_moving(&self) -> bool {
        self.moving.load(Ordering::Acquire)
    }

    /// Apply a new joystick/controller vector under `axis_lock`.
    ///
    /// Callers should resend updates at least faster than `mapping.deadman_timeout` while holding
    /// the stick off-center; otherwise the deadman watchdog stops the gimbal automatically.
    pub async fn update(&self, input: JogInput, axis_lock: AxisLock) -> Result<()> {
        let tx = self.cmd_tx.as_ref().ok_or_else(|| {
            Error::InvalidParameter("jog session has already been shut down".to_owned())
        })?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(JogCmd::Update {
            input,
            axis_lock,
            reply: reply_tx,
        })
        .map_err(|_| Error::InvalidParameter("jog worker is no longer running".to_owned()))?;
        reply_rx
            .await
            .map_err(|_| Error::InvalidParameter("jog worker exited unexpectedly".to_owned()))?
    }

    /// Explicitly stop gimbal motion and wait for confirmation (with retries).
    pub async fn stop(&self) -> Result<()> {
        let tx = self.cmd_tx.as_ref().ok_or_else(|| {
            Error::InvalidParameter("jog session has already been shut down".to_owned())
        })?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(JogCmd::Stop { reply: reply_tx })
            .map_err(|_| Error::InvalidParameter("jog worker is no longer running".to_owned()))?;
        reply_rx
            .await
            .map_err(|_| Error::InvalidParameter("jog worker exited unexpectedly".to_owned()))?
    }

    /// Stop gimbal motion and wait for the background worker task to exit cleanly.
    pub async fn shutdown(mut self) -> Result<()> {
        let res = if let Some(tx) = self.cmd_tx.take() {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx.send(JogCmd::Shutdown { reply: reply_tx }).is_ok() {
                reply_rx.await.unwrap_or(Ok(()))
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
        res
    }
}

impl Drop for JogSession {
    fn drop(&mut self) {
        // Closing cmd_tx wakes the Tokio worker immediately from any thread (including GPUI UI)
        // so it runs stop_with_retry without needing Handle::try_current().
        drop(self.cmd_tx.take());
    }
}

async fn stop_with_retry(http: &HttpClient) -> Result<()> {
    let mut last_err = None;
    for attempt in 0..4u32 {
        match http.gimbal_stop().await {
            Ok(()) => return Ok(()),
            Err(err) => {
                tracing::warn!("gimbal_stop attempt {} failed: {err}", attempt + 1);
                last_err = Some(err);
                if attempt < 3 {
                    sleep(Duration::from_millis(100 * u64::from(attempt + 1))).await;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Timeout("gimbal_stop retries exhausted".to_owned())))
}

async fn run_jog_worker(
    http: HttpClient,
    mut mapping: JogMapping,
    mut cmd_rx: mpsc::UnboundedReceiver<JogCmd>,
    moving_flag: Arc<AtomicBool>,
) {
    let mut last_speeds: Option<(i32, i32)> = None;
    let mut deadman_at: Option<tokio::time::Instant> = None;

    let set_stopped = |flag: &Arc<AtomicBool>,
                       speeds: &mut Option<(i32, i32)>,
                       deadline: &mut Option<tokio::time::Instant>| {
        flag.store(false, Ordering::Release);
        *speeds = None;
        *deadline = None;
    };

    loop {
        let next_cmd = match deadman_at {
            Some(deadline) => {
                tokio::select! {
                    cmd = cmd_rx.recv() => cmd,
                    () = sleep_until(deadline) => {
                        tracing::debug!("JogSession deadman expired; issuing gimbal_stop");
                        match stop_with_retry(&http).await {
                            Ok(()) => set_stopped(&moving_flag, &mut last_speeds, &mut deadman_at),
                            Err(err) => {
                                tracing::warn!("JogSession deadman stop failed: {err}");
                                // Keep moving_flag=true and reschedule retry quickly.
                                deadman_at = Some(tokio::time::Instant::now() + Duration::from_millis(300));
                            }
                        }
                        continue;
                    }
                }
            }
            None => cmd_rx.recv().await,
        };

        let Some(cmd) = next_cmd else {
            // Channel closed (JogSession dropped) — guarantee stop if moving.
            if moving_flag.load(Ordering::Acquire) {
                if let Err(err) = stop_with_retry(&http).await {
                    tracing::warn!("JogSession drop emergency stop failed: {err}");
                } else {
                    set_stopped(&moving_flag, &mut last_speeds, &mut deadman_at);
                }
            }
            break;
        };

        match cmd {
            JogCmd::SetMapping(new_map) => {
                mapping = new_map;
            }
            JogCmd::Update {
                input,
                axis_lock,
                reply,
            } => {
                let speeds = match mapping.map_speeds(input, axis_lock) {
                    Ok(s) => s,
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        continue;
                    }
                };
                if speeds == (0, 0) {
                    if moving_flag.load(Ordering::Acquire) {
                        let res = stop_with_retry(&http).await;
                        if res.is_ok() {
                            set_stopped(&moving_flag, &mut last_speeds, &mut deadman_at);
                        } else {
                            // Keep moving_flag=true so deadman & future updates retry stop.
                            deadman_at =
                                Some(tokio::time::Instant::now() + Duration::from_millis(300));
                        }
                        let _ = reply.send(res);
                    } else {
                        let _ = reply.send(Ok(()));
                    }
                    continue;
                }

                // Refresh deadman timer on every off-center heartbeat.
                let timeout = mapping.deadman_timeout.max(Duration::from_millis(100));
                deadman_at = Some(tokio::time::Instant::now() + timeout);

                if last_speeds == Some(speeds) && moving_flag.load(Ordering::Acquire) {
                    let _ = reply.send(Ok(()));
                    continue;
                }

                // Mark moving *before* awaiting HTTP so even a transport timeout triggers stop cleanup.
                moving_flag.store(true, Ordering::Release);
                match http.gimbal_control(speeds.0, 0, speeds.1).await {
                    Ok(()) => {
                        last_speeds = Some(speeds);
                        let _ = reply.send(Ok(()));
                    }
                    Err(err) => {
                        last_speeds = None;
                        if stop_with_retry(&http).await.is_ok() {
                            set_stopped(&moving_flag, &mut last_speeds, &mut deadman_at);
                        } else {
                            // Cleanup stop also failed: keep moving=true so deadman retries.
                            deadman_at =
                                Some(tokio::time::Instant::now() + Duration::from_millis(300));
                        }
                        let _ = reply.send(Err(err));
                    }
                }
            }
            JogCmd::Stop { reply } => {
                let res = stop_with_retry(&http).await;
                if res.is_ok() {
                    set_stopped(&moving_flag, &mut last_speeds, &mut deadman_at);
                } else if moving_flag.load(Ordering::Acquire) {
                    deadman_at = Some(tokio::time::Instant::now() + Duration::from_millis(300));
                }
                let _ = reply.send(res);
            }
            JogCmd::Shutdown { reply } => {
                let res = if moving_flag.load(Ordering::Acquire) {
                    let r = stop_with_retry(&http).await;
                    if r.is_ok() {
                        set_stopped(&moving_flag, &mut last_speeds, &mut deadman_at);
                    }
                    r
                } else {
                    Ok(())
                };
                let _ = reply.send(res);
                break;
            }
        }
    }
}

/// Options controlling how [`CameraController::recall_shot`] moves the camera.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecallOptions {
    /// VISCA pan/tilt speed (`1..=24`).
    pub speed: u8,
    /// Arc over `(0°, -15°)` when crossing `pan = 0°` with steep tilt to avoid `-90°` roll lock.
    pub singularity_arc: bool,
    /// Trim `roll_bias` after settle to match `shot.roll_joint_deg` when saved on the shot.
    pub roll_encoder_trim: bool,
    /// Minimum `x_joint_angle` error in degrees before firing a trim adjustment.
    pub roll_encoder_deadband_deg: f64,
    /// Apply optional exposure, white balance, and focus settings saved on the shot.
    pub apply_image_settings: bool,
}

impl Default for RecallOptions {
    fn default() -> Self {
        Self {
            speed: DEFAULT_RECALL_SPEED,
            singularity_arc: true,
            roll_encoder_trim: true,
            roll_encoder_deadband_deg: DEFAULT_ROLL_ENCODER_DEADBAND_DEG,
            apply_image_settings: true,
        }
    }
}

impl From<&Config> for RecallOptions {
    fn from(cfg: &Config) -> Self {
        Self {
            speed: cfg.default_speed.clamp(1, 24),
            singularity_arc: cfg.singularity_arc_enabled,
            roll_encoder_trim: cfg.roll_encoder_trim_enabled,
            roll_encoder_deadband_deg: if cfg.roll_encoder_deadband_deg.is_finite() {
                cfg.roll_encoder_deadband_deg.max(0.05)
            } else {
                DEFAULT_ROLL_ENCODER_DEADBAND_DEG
            },
            apply_image_settings: true,
        }
    }
}

impl From<&CameraProfile> for RecallOptions {
    fn from(cam: &CameraProfile) -> Self {
        Self {
            speed: cam.default_speed.clamp(1, 24),
            singularity_arc: cam.singularity_arc_enabled,
            roll_encoder_trim: cam.roll_encoder_trim_enabled,
            roll_encoder_deadband_deg: if cam.roll_encoder_deadband_deg.is_finite() {
                cam.roll_encoder_deadband_deg.max(0.05)
            } else {
                DEFAULT_ROLL_ENCODER_DEADBAND_DEG
            },
            apply_image_settings: true,
        }
    }
}

/// Summary of a completed shot recall, including settled readback values.
#[derive(Debug, Clone, PartialEq)]
pub struct RecallReport {
    /// Total elapsed time from start to verified settle.
    pub elapsed: Duration,
    /// Whether a center-crossing singularity-avoidance waypoint was inserted.
    pub arced: bool,
    /// Settled pan angle in degrees.
    pub pan_deg: f64,
    /// Settled tilt angle in degrees.
    pub tilt_deg: f64,
    /// Settled zoom ratio.
    pub zoom: f64,
    /// Final applied global `roll_bias` in degrees.
    pub roll_bias: f64,
    /// Settled physical roll motor angle (`x_joint_angle`) when telemetry was available.
    pub roll_joint_deg: Option<f64>,
    /// Number of motor-encoder roll trim adjustments executed.
    pub roll_trim_steps: u8,
}

/// Decide whether moving from `(start_pan, start_tilt)` to `(target_pan, target_tilt)`
/// crosses `pan = 0°` steep enough to risk `-90°` roll-stop wrapping on a forward-tilted mount.
///
/// Uses the conservative steeper bound (`start_tilt.min(target_tilt)`) in case the pan and tilt
/// axes slew independently at different completion times. Returns `Some((0.0, -15.0))` when an
/// arc is recommended.
pub fn plan_center_crossing_arc(
    start_pan: f64,
    start_tilt: f64,
    target_pan: f64,
    target_tilt: f64,
) -> Option<(f64, f64)> {
    let crosses_center = (start_pan < -CENTER_CROSS_PAN_EPS_DEG
        && target_pan > CENTER_CROSS_PAN_EPS_DEG)
        || (start_pan > CENTER_CROSS_PAN_EPS_DEG && target_pan < -CENTER_CROSS_PAN_EPS_DEG);
    if !crosses_center {
        return None;
    }
    let frac = (0.0 - start_pan) / (target_pan - start_pan);
    let tilt_at_zero = start_tilt + frac * (target_tilt - start_tilt);
    let steepest_tilt = tilt_at_zero.min(start_tilt).min(target_tilt);
    if steepest_tilt < CENTER_CROSS_TILT_THRESHOLD_DEG {
        Some((0.0, SAFE_ARC_TILT_DEG))
    } else {
        None
    }
}

/// Async high-level controller combining VISCA over IP and HTTP SDK transports.
///
/// High-level motion and write commands are serialized through `motion_lock` so overlapping
/// recalls, nudges, zoom changes, and roll trims never race or corrupt one another.
pub struct CameraController {
    ip: IpAddr,
    http: HttpClient,
    visca: Mutex<ViscaTransport>,
    motion_lock: Mutex<()>,
}

impl CameraController {
    /// Connect VISCA and HTTP transports to the camera at `ip`.
    pub async fn connect(ip: IpAddr) -> Result<Self> {
        let http = HttpClient::new(ip)?;
        let visca = ViscaTransport::connect(ip).await?;
        Ok(Self {
            ip,
            http,
            visca: Mutex::new(visca),
            motion_lock: Mutex::new(()),
        })
    }

    /// Camera IP address targeted by this controller.
    pub fn ip(&self) -> IpAddr {
        self.ip
    }

    /// Borrow the underlying HTTP client.
    pub fn http(&self) -> &HttpClient {
        &self.http
    }

    /// Spawn a guaranteed-stop [`JogSession`] on the current Tokio runtime.
    pub fn jog_session(&self, mapping: JogMapping) -> JogSession {
        JogSession::spawn(self.http.clone(), mapping)
    }

    /// Spawn a guaranteed-stop [`JogSession`] on an explicit Tokio runtime handle.
    pub fn jog_session_on(
        &self,
        handle: &tokio::runtime::Handle,
        mapping: JogMapping,
    ) -> JogSession {
        JogSession::spawn_on(handle, self.http.clone(), mapping)
    }

    /// Immediately stop any active continuous gimbal motion.
    pub async fn stop_motion(&self) -> Result<()> {
        stop_with_retry(&self.http).await
    }

    /// Read current pan/tilt position over VISCA.
    pub async fn pan_tilt(&self) -> Result<PanTiltPosition> {
        self.visca.lock().await.inquire_pan_tilt().await
    }

    /// Read current zoom ratio over VISCA.
    pub async fn zoom(&self) -> Result<f64> {
        self.visca.lock().await.inquire_zoom().await
    }

    /// Capture the camera's current pose (pan, tilt, zoom, `roll_bias`, `roll_joint_deg`,
    /// and optionally exposure/WB/focus) as a new [`Shot`].
    pub async fn capture_shot(
        &self,
        name: impl Into<String>,
        include_image_settings: bool,
    ) -> Result<Shot> {
        let (pos, zoom) = {
            let mut visca = self.visca.lock().await;
            let pos = visca.inquire_pan_tilt().await?;
            let zoom = visca.inquire_zoom().await?;
            (pos, zoom)
        };
        let roll_bias = self.http.get_roll_bias().await?;
        let roll_joint_deg = self
            .http
            .get_gimbal_telemetry()
            .await
            .ok()
            .map(|t| (t.x_joint_deg * 100.0).round() / 100.0);

        let (exposure, white_balance, focus) = if include_image_settings {
            let img = self.http.get_image().await?;
            (Some(img.exposure), Some(img.balance), Some(img.focus))
        } else {
            (None, None, None)
        };

        Ok(Shot {
            id: Uuid::new_v4(),
            name: name.into(),
            camera_id: None,
            pan_deg: (pos.pan_deg() * 1000.0).round() / 1000.0,
            tilt_deg: (pos.tilt_deg() * 1000.0).round() / 1000.0,
            zoom: clamp_zoom(zoom)?,
            roll_bias: clamp_roll_bias(roll_bias)?,
            roll_joint_deg,
            roll_encoder_trim: None,
            exposure,
            white_balance,
            focus,
            linked_poses: Vec::new(),
        })
    }

    /// Recall a saved [`Shot`] using the hardware-verified Phase 0 motion strategy:
    /// 1. Validate shot bounds before sending any wire command.
    /// 2. Optional fail-closed center-crossing arc over `(0°, -15°)` to avoid `-90°` roll-stop wrapping.
    /// 3. Final VISCA pan/tilt sent **before** VISCA zoom (firmware cancels zoom if PT arrives later),
    ///    with HTTP `roll_bias` sent alongside so all axes move simultaneously.
    /// 4. Poll VISCA pan/tilt until settled & verify target arrival, wait/verify zoom, verify `roll_bias`.
    /// 5. Optional bounded motor-encoder (`x_joint_angle`) roll trim when `shot.roll_joint_deg` is set.
    /// 6. Optional exposure/white balance/focus restoration.
    pub async fn recall_shot(&self, shot: &Shot, opts: &RecallOptions) -> Result<RecallReport> {
        shot.validate()?;
        let _guard = self.motion_lock.lock().await;

        let t0 = Instant::now();
        let target_zoom = clamp_zoom(shot.zoom)?;
        let target_roll = clamp_roll_bias(shot.roll_bias)?;
        let speed = opts.speed.clamp(1, 24);

        let mut arced = false;
        let (settled, final_zoom) = {
            let mut visca = self.visca.lock().await;

            if opts.singularity_arc {
                arced =
                    maybe_execute_singularity_arc(&mut visca, shot.pan_deg, shot.tilt_deg, speed)
                        .await?;
            }

            // Critical firmware quirk: final VISCA pan/tilt must precede zoom,
            // otherwise the pan/tilt command cancels the in-flight zoom move.
            visca
                .move_pan_tilt_absolute(shot.pan_deg, shot.tilt_deg, speed)
                .await?;
            visca.set_zoom_direct(target_zoom).await?;

            // Send roll_bias alongside the final slew so roll adjusts during motion.
            let _ = self.http.set_roll_bias(target_roll).await;

            let settled = wait_pan_tilt_settled(
                &mut visca,
                shot.pan_deg,
                shot.tilt_deg,
                Duration::from_secs(8),
            )
            .await?;
            let final_zoom =
                wait_and_verify_zoom(&mut visca, target_zoom, Duration::from_secs(2)).await?;
            (settled, final_zoom)
        };

        let mut final_roll = ensure_roll_bias(&self.http, target_roll, false).await?;
        let mut final_joint = None;
        let mut roll_trim_steps = 0;

        if shot.effective_roll_encoder_trim(opts.roll_encoder_trim)
            && let Some(target_joint) = shot.roll_joint_deg
        {
            let deadband = if opts.roll_encoder_deadband_deg.is_finite() {
                opts.roll_encoder_deadband_deg.max(0.05)
            } else {
                DEFAULT_ROLL_ENCODER_DEADBAND_DEG
            };
            let (trimmed_bias, settled_joint, steps) =
                trim_roll_to_joint(&self.http, final_roll, target_joint, deadband).await?;
            final_roll = trimmed_bias;
            final_joint = settled_joint;
            roll_trim_steps = steps;
        }

        if opts.apply_image_settings {
            if let Some(exp) = &shot.exposure {
                self.http.set_exposure(exp).await?;
            }
            if let Some(wb) = &shot.white_balance {
                self.http.set_white_balance(wb).await?;
            }
            if let Some(focus) = &shot.focus {
                self.http.set_focus(focus).await?;
            }
        }

        Ok(RecallReport {
            elapsed: t0.elapsed(),
            arced,
            pan_deg: settled.pan_deg(),
            tilt_deg: settled.tilt_deg(),
            zoom: final_zoom,
            roll_bias: final_roll,
            roll_joint_deg: final_joint,
            roll_trim_steps,
        })
    }

    /// Move pan and tilt to exact absolute angles in degrees over VISCA.
    ///
    /// When `singularity_arc` is `true`, cross-center steep moves first arc over `(0°, -15°)`
    /// to avoid `-90°` gravity singularity roll wrapping.
    pub async fn set_pan_tilt(
        &self,
        pan_deg: f64,
        tilt_deg: f64,
        speed: u8,
        singularity_arc: bool,
    ) -> Result<PanTiltPosition> {
        validate_pan_tilt_degrees(pan_deg, tilt_deg)?;
        let speed = speed.clamp(1, 24);
        let _guard = self.motion_lock.lock().await;
        let mut visca = self.visca.lock().await;

        if singularity_arc {
            let _ = maybe_execute_singularity_arc(&mut visca, pan_deg, tilt_deg, speed).await?;
        }

        visca
            .move_pan_tilt_absolute(pan_deg, tilt_deg, speed)
            .await?;
        wait_pan_tilt_settled(&mut visca, pan_deg, tilt_deg, Duration::from_secs(8)).await
    }

    /// Nudge ONLY the pan axis by `delta_deg` without changing tilt.
    pub async fn nudge_pan(&self, delta_deg: f64, speed: u8) -> Result<PanTiltPosition> {
        if !delta_deg.is_finite() {
            return Err(Error::InvalidParameter(format!(
                "pan nudge delta must be finite, got {delta_deg}"
            )));
        }
        let _guard = self.motion_lock.lock().await;
        let mut visca = self.visca.lock().await;
        let cur = visca.inquire_pan_tilt().await?;
        let target_pan = cur.pan_deg() + delta_deg;
        let target_tilt = cur.tilt_deg();
        validate_pan_tilt_degrees(target_pan, target_tilt)?;
        visca
            .move_pan_tilt_absolute(target_pan, target_tilt, speed)
            .await?;
        wait_pan_tilt_settled(&mut visca, target_pan, target_tilt, Duration::from_secs(4)).await
    }

    /// Nudge ONLY the tilt axis by `delta_deg` without changing pan.
    pub async fn nudge_tilt(&self, delta_deg: f64, speed: u8) -> Result<PanTiltPosition> {
        if !delta_deg.is_finite() {
            return Err(Error::InvalidParameter(format!(
                "tilt nudge delta must be finite, got {delta_deg}"
            )));
        }
        let _guard = self.motion_lock.lock().await;
        let mut visca = self.visca.lock().await;
        let cur = visca.inquire_pan_tilt().await?;
        let target_pan = cur.pan_deg();
        let target_tilt = cur.tilt_deg() + delta_deg;
        validate_pan_tilt_degrees(target_pan, target_tilt)?;
        visca
            .move_pan_tilt_absolute(target_pan, target_tilt, speed)
            .await?;
        wait_pan_tilt_settled(&mut visca, target_pan, target_tilt, Duration::from_secs(4)).await
    }

    /// Set zoom directly over VISCA (`1.0..=12.0`).
    pub async fn set_zoom(&self, ratio: f64) -> Result<f64> {
        let target = clamp_zoom(ratio)?;
        let _guard = self.motion_lock.lock().await;
        let mut visca = self.visca.lock().await;
        visca.set_zoom_direct(target).await?;
        wait_and_verify_zoom(&mut visca, target, Duration::from_secs(2)).await
    }

    /// Set zoom over HTTP with an explicit speed (`0..=10`), ideal for smooth UI/trigger zooming.
    pub async fn set_zoom_with_speed(&self, ratio: f64, speed: u8) -> Result<f64> {
        let _guard = self.motion_lock.lock().await;
        self.http.set_zoom(ratio, speed).await
    }

    /// Nudge zoom relative to the current ratio using HTTP zoom at `speed` (`0..=10`).
    pub async fn nudge_zoom(&self, delta: f64, speed: u8) -> Result<f64> {
        if !delta.is_finite() {
            return Err(Error::InvalidParameter(format!(
                "zoom nudge delta must be finite, got {delta}"
            )));
        }
        let _guard = self.motion_lock.lock().await;
        let current = self.http.get_zoom().await?;
        self.http.set_zoom(current + delta, speed).await
    }

    /// Set global roll trim (`-10.0..=10.0`) and verify by readback.
    pub async fn set_roll_bias(&self, angle: f64) -> Result<f64> {
        let target = clamp_roll_bias(angle)?;
        let _guard = self.motion_lock.lock().await;
        ensure_roll_bias(&self.http, target, true).await
    }

    /// Nudge global roll trim relative to the current angle and verify by readback.
    pub async fn nudge_roll_bias(&self, delta_deg: f64) -> Result<f64> {
        if !delta_deg.is_finite() {
            return Err(Error::InvalidParameter(format!(
                "roll nudge delta must be finite, got {delta_deg}"
            )));
        }
        let _guard = self.motion_lock.lock().await;
        let current = self.http.get_roll_bias().await?;
        ensure_roll_bias(&self.http, current + delta_deg, true).await
    }

    /// Nudge global roll trim relative to the current angle without the 350 ms readback settle
    /// wait, for responsive continuous analog-stick roll adjustments.
    pub async fn nudge_roll_bias_fast(&self, delta_deg: f64) -> Result<f64> {
        if !delta_deg.is_finite() {
            return Err(Error::InvalidParameter(format!(
                "roll nudge delta must be finite, got {delta_deg}"
            )));
        }
        let _guard = self.motion_lock.lock().await;
        let current = self.http.get_roll_bias().await?;
        self.http.set_roll_bias(current + delta_deg).await
    }

    /// Save the camera's current pose into preset `slot` (`0..=2`) and promote it to Boot Initial State.
    pub async fn set_current_as_boot_home(&self, slot: u8, name: &str) -> Result<()> {
        let _guard = self.motion_lock.lock().await;
        self.http.set_preset(slot, name).await?;
        self.http.set_preset_as_initial_state(slot, name).await
    }

    /// Switch motorized barrel orientation between landscape (`false`) and portrait (`true`).
    pub async fn set_portrait(&self, portrait: bool) -> Result<()> {
        let _guard = self.motion_lock.lock().await;
        self.http.set_portrait(portrait).await
    }

    /// Set camera AI tracking workmode (e.g. `"none"` to disable tracking).
    pub async fn set_ai_mode(&self, mode: &str) -> Result<()> {
        let _guard = self.motion_lock.lock().await;
        self.http.set_ai_mode(mode).await
    }

    /// Put the camera into Ethernet soft-hibernate and confirm hibernation (`HTTP 405`).
    ///
    /// Returns `Error::Timeout` if hibernation is not confirmed within 25 seconds.
    /// Only call when explicitly requested by the user.
    pub async fn sleep(&self) -> Result<()> {
        let _guard = self.motion_lock.lock().await;
        self.http.power_off().await?;
        let deadline = Instant::now() + Duration::from_secs(25);
        while Instant::now() < deadline {
            sleep(Duration::from_secs(1)).await;
            if self.http.probe_power_state().await == PowerState::Hibernating {
                return Ok(());
            }
        }
        Err(Error::Timeout(
            "camera hibernate confirmation (HTTP 405)".to_owned(),
        ))
    }

    /// Wake the camera from Ethernet soft-hibernate and wait until `READY` (plus optional gimbal un-stow).
    ///
    /// Only call when explicitly requested by the user.
    pub async fn wake(&self, wait_for_unstow: bool) -> Result<GimbalTelemetry> {
        let _guard = self.motion_lock.lock().await;
        wake_camera(&self.http, wait_for_unstow).await
    }
}

/// Wake a hibernating camera over HTTP without needing an active VISCA socket first.
///
/// Only call when explicitly requested by the user.
pub async fn wake_camera(http: &HttpClient, wait_for_unstow: bool) -> Result<GimbalTelemetry> {
    // Only skip power_on when telemetry explicitly confirms READY (handles waking from SUSPENDING).
    let already_ready = matches!(
        http.get_gimbal_telemetry().await,
        Ok(ref t) if t.power_status == "REMO_CAMERA_POWER_STATUS_READY"
    );
    if !already_ready {
        http.power_on().await?;
    }

    let deadline = Instant::now() + Duration::from_secs(35);
    let mut ready_at: Option<Instant> = None;

    while Instant::now() < deadline {
        sleep(Duration::from_secs(1)).await;
        if let Ok(telemetry) = http.get_gimbal_telemetry().await
            && telemetry.power_status == "REMO_CAMERA_POWER_STATUS_READY"
        {
            if !wait_for_unstow {
                return Ok(telemetry);
            }
            let first_ready = *ready_at.get_or_insert_with(Instant::now);
            let elapsed = first_ready.elapsed();
            // Tail 2 takes ~4-5 s after READY to complete its physical un-stow slew.
            if elapsed >= Duration::from_secs(5) && telemetry.is_still(0.3) {
                return Ok(telemetry);
            }
            // If READY for 8 s with persistent roll hunting (e.g. tilted boot pose), return anyway
            // so the caller can recall out of the hunting zone.
            if elapsed >= Duration::from_secs(8) {
                tracing::debug!(
                    "wake_camera: READY for 8s with non-zero velocity (x_velo={:.2}); proceeding",
                    telemetry.x_velo
                );
                return Ok(telemetry);
            }
        }
    }

    Err(Error::Timeout(
        "camera wake and gimbal un-stow settle".to_owned(),
    ))
}

async fn maybe_execute_singularity_arc(
    visca: &mut ViscaTransport,
    target_pan: f64,
    target_tilt: f64,
    speed: u8,
) -> Result<bool> {
    let start = visca.inquire_pan_tilt().await?;
    let Some((wp_pan, wp_tilt)) =
        plan_center_crossing_arc(start.pan_deg(), start.tilt_deg(), target_pan, target_tilt)
    else {
        return Ok(false);
    };
    visca.move_pan_tilt_absolute(wp_pan, wp_tilt, speed).await?;
    // Scale waypoint deadline to distance & speed and fail closed if not reached.
    let dist = (start.pan_deg() - wp_pan)
        .abs()
        .max((start.tilt_deg() - wp_tilt).abs());
    let secs = ((dist / f64::from(speed).max(4.0)) + 4.0).clamp(5.0, 10.0);
    let wp_deadline = Instant::now() + Duration::from_secs_f64(secs);
    let mut reached = false;
    while Instant::now() < wp_deadline {
        sleep(Duration::from_millis(60)).await;
        let cur = visca.inquire_pan_tilt().await?;
        if cur.tilt_deg() >= -20.0 && cur.pan_deg().abs() <= 8.0 {
            reached = true;
            break;
        }
    }
    if !reached {
        return Err(Error::Timeout(
            "center-crossing safe waypoint (aborted before final slew to avoid roll stop)"
                .to_owned(),
        ));
    }
    Ok(true)
}

async fn wait_pan_tilt_settled(
    visca: &mut ViscaTransport,
    target_pan: f64,
    target_tilt: f64,
    max_wait: Duration,
) -> Result<PanTiltPosition> {
    let deadline = Instant::now() + max_wait;
    let mut last = visca.inquire_pan_tilt().await?;
    let mut stable = 0u8;
    while Instant::now() < deadline {
        sleep(Duration::from_millis(100)).await;
        let cur = visca.inquire_pan_tilt().await?;
        let near_target = (cur.pan_deg() - target_pan).abs() <= PAN_TILT_ARRIVAL_TOL_DEG
            && (cur.tilt_deg() - target_tilt).abs() <= PAN_TILT_ARRIVAL_TOL_DEG;
        if (cur.pan_steps - last.pan_steps).abs() <= 1
            && (cur.tilt_steps - last.tilt_steps).abs() <= 1
        {
            stable += 1;
            if stable >= 3 && near_target {
                return Ok(cur);
            }
            // If motion has completely stopped for 600 ms away from target, fail fast.
            if stable >= 6 && !near_target {
                return Err(Error::VerificationFailed {
                    setting: "pan/tilt",
                    detail: format!(
                        "wanted ({target_pan:+.2}°, {target_tilt:+.2}°), settled at ({:+.2}°, {:+.2}°)",
                        cur.pan_deg(),
                        cur.tilt_deg()
                    ),
                });
            }
        } else {
            stable = 0;
        }
        last = cur;
    }
    Err(Error::Timeout(format!(
        "pan/tilt settle to ({target_pan:+.2}°, {target_tilt:+.2}°); last was ({:+.2}°, {:+.2}°)",
        last.pan_deg(),
        last.tilt_deg()
    )))
}

async fn wait_and_verify_zoom(
    visca: &mut ViscaTransport,
    target_zoom: f64,
    max_wait: Duration,
) -> Result<f64> {
    let deadline = Instant::now() + max_wait;
    let mut cur = visca.inquire_zoom().await?;
    while (cur - target_zoom).abs() > 0.05 && Instant::now() < deadline {
        sleep(Duration::from_millis(100)).await;
        cur = visca.inquire_zoom().await?;
    }
    if (cur - target_zoom).abs() > 0.05 {
        visca.set_zoom_direct(target_zoom).await?;
        let retry_deadline = Instant::now() + Duration::from_secs(2);
        while (cur - target_zoom).abs() > 0.05 && Instant::now() < retry_deadline {
            sleep(Duration::from_millis(100)).await;
            cur = visca.inquire_zoom().await?;
        }
    }
    if (cur - target_zoom).abs() > ZOOM_ARRIVAL_TOL {
        return Err(Error::VerificationFailed {
            setting: "zoom",
            detail: format!("wanted {target_zoom:.2}x, read back {cur:.2}x"),
        });
    }
    Ok(cur)
}

async fn ensure_roll_bias(http: &HttpClient, angle: f64, force_send: bool) -> Result<f64> {
    let target = clamp_roll_bias(angle)?;
    if !force_send {
        let initial = http.get_roll_bias().await?;
        if (initial - target).abs() <= ROLL_BIAS_TOL_DEG {
            return Ok(initial);
        }
    }
    for _ in 0..4 {
        http.set_roll_bias(target).await?;
        sleep(Duration::from_millis(350)).await;
        let readback = http.get_roll_bias().await?;
        if (readback - target).abs() <= ROLL_BIAS_TOL_DEG {
            return Ok(readback);
        }
    }
    let final_val = http.get_roll_bias().await?;
    Err(Error::VerificationFailed {
        setting: "roll_bias",
        detail: format!("wanted {target:.1}°, read back {final_val:.1}°"),
    })
}

async fn wait_roll_settled(http: &HttpClient, max_wait: Duration) -> Option<f64> {
    let deadline = Instant::now() + max_wait;
    let mut stable = 0u8;
    while Instant::now() < deadline {
        if let Ok(t) = http.get_gimbal_telemetry().await {
            if t.x_velo.abs() <= 0.15 {
                stable += 1;
                if stable >= 2 {
                    return Some(t.x_joint_deg);
                }
            } else {
                stable = 0;
            }
        }
        sleep(Duration::from_millis(150)).await;
    }
    // Never return an unsettled angle on timeout.
    None
}

async fn trim_roll_to_joint(
    http: &HttpClient,
    initial_bias: f64,
    target_joint: f64,
    deadband_deg: f64,
) -> Result<(f64, Option<f64>, u8)> {
    let Some(mut cur_joint) = wait_roll_settled(http, Duration::from_millis(2500)).await else {
        return Ok((initial_bias, None, 0));
    };
    let mut cur_bias = initial_bias;
    let mut steps = 0u8;
    let deadband = deadband_deg.max(0.05);

    for _ in 0..3 {
        let err = target_joint - cur_joint;
        if err.abs() <= deadband {
            break;
        }
        // Sanity guard: skip large discrepancies (e.g. wrapped roll end-stop or moved mount).
        if err.abs() > MAX_ROLL_TRIM_ERROR_DEG {
            tracing::warn!(
                "skipping roll encoder trim: |err|={:.2}° exceeds safety cap {:.1}° (cur={:.2}°, target={:.2}°)",
                err.abs(),
                MAX_ROLL_TRIM_ERROR_DEG,
                cur_joint,
                target_joint
            );
            break;
        }
        let next_bias = clamp_roll_bias(cur_bias + err * 0.9)?;
        if (next_bias - cur_bias).abs() < 0.05 {
            break;
        }
        let prev_bias = cur_bias;
        http.set_roll_bias(next_bias).await?;
        steps += 1;
        sleep(Duration::from_millis(500)).await;
        let Some(new_joint) = wait_roll_settled(http, Duration::from_millis(1800)).await else {
            cur_bias = next_bias;
            break;
        };
        let new_err = target_joint - new_joint;
        if new_err.abs() >= err.abs() {
            // Revert if the trim step did not reduce roll error.
            let _ = http.set_roll_bias(prev_bias).await;
            cur_bias = prev_bias;
            break;
        }
        cur_bias = next_bias;
        cur_joint = new_joint;
    }

    Ok((cur_bias, Some(cur_joint), steps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn singularity_arc_triggers_on_steep_and_asymmetric_center_crossing() {
        // Opposite pan sides with steep tilt (-40°) -> arc
        assert_eq!(
            plan_center_crossing_arc(38.25, -38.7, -27.375, -43.05),
            Some((0.0, -15.0))
        );
        // Independent-axis safety: shallow start (-5°) to steep target (-38°) across center -> arc
        assert_eq!(
            plan_center_crossing_arc(30.0, -5.0, -60.0, -38.0),
            Some((0.0, -15.0))
        );
        // Same side of pan = 0 -> no arc
        assert_eq!(plan_center_crossing_arc(38.25, -38.7, 2.25, -30.0), None);
        // Opposite pan sides with shallow tilt on both ends -> no arc
        assert_eq!(plan_center_crossing_arc(30.0, -10.0, -30.0, -12.0), None);
    }

    #[test]
    fn jog_mapping_applies_axis_lock_deadzone_signs_and_rejects_nan() {
        let map = JogMapping {
            deadzone: 0.1,
            curve_exponent: 1.0,
            max_speed: 50,
            inverted_mount: true,
            deadman_timeout: Duration::from_millis(500),
        };
        assert_eq!(
            map.map_speeds(
                JogInput {
                    pan: 0.05,
                    tilt: -0.09
                },
                AxisLock::Free
            )
            .unwrap(),
            (0, 0)
        );
        assert_eq!(
            map.map_speeds(
                JogInput {
                    pan: 1.0,
                    tilt: 1.0
                },
                AxisLock::Free
            )
            .unwrap(),
            (-50, 50)
        );
        assert_eq!(
            map.map_speeds(
                JogInput {
                    pan: 1.0,
                    tilt: 1.0
                },
                AxisLock::PanOnly
            )
            .unwrap(),
            (0, 50)
        );
        assert_eq!(
            map.map_speeds(
                JogInput {
                    pan: 1.0,
                    tilt: -1.0
                },
                AxisLock::TiltOnly
            )
            .unwrap(),
            (50, 0)
        );
        assert!(
            map.map_speeds(
                JogInput {
                    pan: f64::NAN,
                    tilt: 0.0
                },
                AxisLock::Free
            )
            .is_err()
        );

        let cfg = Config {
            inverted_mount: false,
            ..Config::default()
        };
        let upright = JogMapping::from_config(&cfg);
        assert!(!upright.inverted_mount);
    }

    async fn spawn_mock_gimbal_server(
        responses: Vec<u16>,
    ) -> (std::net::SocketAddr, mpsc::UnboundedReceiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            for status in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        (addr, rx)
    }

    #[tokio::test]
    async fn jog_session_retries_failed_stop_until_confirmed() {
        // 1st req (move) -> 200, 2nd req (stop attempt 1) -> 500, 3rd req (stop retry 2) -> 200
        let (addr, mut rx) = spawn_mock_gimbal_server(vec![200, 500, 200]).await;
        let http = HttpClient::with_base_url(format!("http://{addr}")).unwrap();
        let jog = JogSession::spawn(http, JogMapping::default());

        jog.update(
            JogInput {
                pan: 1.0,
                tilt: 0.0,
            },
            AxisLock::PanOnly,
        )
        .await
        .unwrap();
        assert!(jog.is_moving());

        jog.update(JogInput::default(), AxisLock::Free)
            .await
            .unwrap();
        assert!(!jog.is_moving());

        let r1 = rx.recv().await.unwrap();
        let r2 = rx.recv().await.unwrap();
        let r3 = rx.recv().await.unwrap();
        assert!(r1.contains("\"stop\":false"));
        assert!(r2.contains("\"stop\":true"));
        assert!(r3.contains("\"stop\":true"));

        jog.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn jog_session_deadman_watchdog_auto_stops() {
        let (addr, mut rx) = spawn_mock_gimbal_server(vec![200, 200]).await;
        let http = HttpClient::with_base_url(format!("http://{addr}")).unwrap();
        let jog = JogSession::spawn(
            http,
            JogMapping {
                deadman_timeout: Duration::from_millis(120),
                ..JogMapping::default()
            },
        );

        jog.update(
            JogInput {
                pan: 1.0,
                tilt: 0.0,
            },
            AxisLock::PanOnly,
        )
        .await
        .unwrap();
        assert!(jog.is_moving());

        let _move_req = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let stop_req = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(stop_req.contains("\"stop\":true"));
        // Wait for the worker to process the 200 OK reply and clear `moving`.
        let clear_deadline = Instant::now() + Duration::from_secs(1);
        while jog.is_moving() && Instant::now() < clear_deadline {
            sleep(Duration::from_millis(10)).await;
        }
        assert!(!jog.is_moving());

        jog.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn jog_session_drop_from_non_tokio_thread_sends_emergency_stop() {
        let (addr, mut rx) = spawn_mock_gimbal_server(vec![200, 200]).await;
        let http = HttpClient::with_base_url(format!("http://{addr}")).unwrap();
        let handle = tokio::runtime::Handle::current();
        let jog = JogSession::spawn_on(&handle, http, JogMapping::default());

        jog.update(
            JogInput {
                pan: 1.0,
                tilt: 0.0,
            },
            AxisLock::PanOnly,
        )
        .await
        .unwrap();
        assert!(jog.is_moving());

        // Drop JogSession on a plain OS thread (simulating GPUI UI thread without Tokio context).
        std::thread::spawn(move || drop(jog)).join().unwrap();

        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(first.contains("\"stop\":false"));
        assert!(second.contains("\"stop\":true"));
    }
}
