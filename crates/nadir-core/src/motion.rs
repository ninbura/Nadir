//! High-level camera controller, Phase 0 motion engine, single-axis locking,
//! guaranteed-stop continuous jog sessions, and remote sleep/wake.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use tokio::time::sleep;
use uuid::Uuid;

use crate::config::{Config, DEFAULT_RECALL_SPEED, DEFAULT_ROLL_ENCODER_DEADBAND_DEG};
use crate::error::{Error, Result};
use crate::http::{GimbalTelemetry, HttpClient, PowerState, clamp_roll_bias, clamp_zoom};
use crate::shot::Shot;
use crate::visca::{PanTiltPosition, ViscaTransport};

/// Minimum pan magnitude on opposite sides of zero to consider a center-crossing move.
const CENTER_CROSS_PAN_EPS_DEG: f64 = 1.0;
/// Interpolated tilt threshold at `pan = 0°` below which we arc up to avoid `-90°` roll lock.
const CENTER_CROSS_TILT_THRESHOLD_DEG: f64 = -22.0;
/// Safe shallow center waypoint tilt used during cross-center arcs.
const SAFE_ARC_TILT_DEG: f64 = -15.0;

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

/// Response curve and sign configuration for continuous [`JogSession`] moves.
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
}

impl Default for JogMapping {
    fn default() -> Self {
        Self {
            deadzone: 0.10,
            curve_exponent: 1.6,
            max_speed: 45,
            inverted_mount: true,
        }
    }
}

impl JogMapping {
    /// Map normalized joystick/controller input + [`AxisLock`] into `(pitch_speed, yaw_speed)`
    /// ready for `POST /camera/sdk/ptz/gimbalcontrol`.
    pub fn map_speeds(&self, input: JogInput, axis_lock: AxisLock) -> (i32, i32) {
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

        (pitch_speed.clamp(-100, 100), yaw_speed.clamp(-100, 100))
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

/// Guaranteed-stop guard for continuous joystick / gamepad pan-tilt motion.
///
/// Any error during [`Self::update`] immediately attempts `gimbal_stop()`, and
/// dropping a moving [`JogSession`] spawns an emergency `gimbal_stop()` on the
/// active Tokio runtime so the gimbal is never left spinning.
#[derive(Debug)]
pub struct JogSession {
    http: HttpClient,
    mapping: JogMapping,
    moving: bool,
    last_speeds: (i32, i32),
}

impl JogSession {
    /// Create a new idle jog session.
    pub fn new(http: HttpClient, mapping: JogMapping) -> Self {
        Self {
            http,
            mapping,
            moving: false,
            last_speeds: (0, 0),
        }
    }

    /// Update the mapping settings (deadzone, curve, max speed, mount orientation).
    pub fn set_mapping(&mut self, mapping: JogMapping) {
        self.mapping = mapping;
    }

    /// Returns `true` if the gimbal is currently commanded to move.
    pub fn is_moving(&self) -> bool {
        self.moving
    }

    /// Apply a new joystick/controller vector under `axis_lock`.
    ///
    /// Deduplicates identical consecutive velocity commands to avoid flooding HTTP.
    pub async fn update(&mut self, input: JogInput, axis_lock: AxisLock) -> Result<()> {
        let speeds = self.mapping.map_speeds(input, axis_lock);
        if speeds == self.last_speeds && (self.moving || speeds == (0, 0)) {
            return Ok(());
        }
        if speeds == (0, 0) {
            return self.stop().await;
        }
        self.moving = true;
        self.last_speeds = speeds;
        if let Err(err) = self.http.gimbal_control(speeds.0, 0, speeds.1).await {
            // Guaranteed cleanup path on send failure.
            let _ = self.http.gimbal_stop().await;
            self.moving = false;
            self.last_speeds = (0, 0);
            return Err(err);
        }
        Ok(())
    }

    /// Explicitly stop all gimbal motion.
    pub async fn stop(&mut self) -> Result<()> {
        self.last_speeds = (0, 0);
        let res = self.http.gimbal_stop().await;
        if res.is_ok() {
            self.moving = false;
        }
        res
    }
}

impl Drop for JogSession {
    fn drop(&mut self) {
        if self.moving {
            let http = self.http.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Err(err) = http.gimbal_stop().await {
                        tracing::warn!("JogSession Drop emergency gimbal_stop failed: {err}");
                    }
                });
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
            roll_encoder_deadband_deg: cfg.roll_encoder_deadband_deg.max(0.05),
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
/// Returns `Some((waypoint_pan, waypoint_tilt))` when an arc is recommended.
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
    if tilt_at_zero < CENTER_CROSS_TILT_THRESHOLD_DEG {
        Some((0.0, SAFE_ARC_TILT_DEG))
    } else {
        None
    }
}

/// Async high-level controller combining VISCA over IP and HTTP SDK transports.
pub struct CameraController {
    ip: IpAddr,
    http: HttpClient,
    visca: Mutex<ViscaTransport>,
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

    /// Create a guaranteed-stop [`JogSession`] bound to this camera.
    pub fn jog_session(&self, mapping: JogMapping) -> JogSession {
        JogSession::new(self.http.clone(), mapping)
    }

    /// Immediately stop any active continuous gimbal motion.
    pub async fn stop_motion(&self) -> Result<()> {
        self.http.gimbal_stop().await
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
            pan_deg: (pos.pan_deg() * 1000.0).round() / 1000.0,
            tilt_deg: (pos.tilt_deg() * 1000.0).round() / 1000.0,
            zoom: clamp_zoom(zoom),
            roll_bias: clamp_roll_bias(roll_bias),
            roll_joint_deg,
            exposure,
            white_balance,
            focus,
        })
    }

    /// Recall a saved [`Shot`] using the hardware-verified Phase 0 motion strategy:
    /// 1. Optional center-crossing arc over `(0°, -15°)` to avoid `-90°` roll-stop wrapping.
    /// 2. Final VISCA pan/tilt sent **before** VISCA zoom (firmware cancels zoom if PT arrives later),
    ///    with HTTP `roll_bias` sent alongside so all axes move simultaneously.
    /// 3. Poll VISCA pan/tilt until settled, wait/verify zoom, verify `roll_bias`.
    /// 4. Optional bounded motor-encoder (`x_joint_angle`) roll trim when `shot.roll_joint_deg` is set.
    /// 5. Optional exposure/white balance/focus restoration.
    pub async fn recall_shot(&self, shot: &Shot, opts: &RecallOptions) -> Result<RecallReport> {
        let t0 = Instant::now();
        let target_zoom = clamp_zoom(shot.zoom);
        let target_roll = clamp_roll_bias(shot.roll_bias);

        let mut arced = false;
        let (settled, final_zoom) = {
            let mut visca = self.visca.lock().await;

            if opts.singularity_arc {
                let start = visca.inquire_pan_tilt().await?;
                if let Some((wp_pan, wp_tilt)) = plan_center_crossing_arc(
                    start.pan_deg(),
                    start.tilt_deg(),
                    shot.pan_deg,
                    shot.tilt_deg,
                ) {
                    arced = true;
                    visca
                        .move_pan_tilt_absolute(wp_pan, wp_tilt, opts.speed)
                        .await?;
                    let wp_deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < wp_deadline {
                        sleep(Duration::from_millis(60)).await;
                        let cur = visca.inquire_pan_tilt().await?;
                        if cur.tilt_deg() >= -20.0 && cur.pan_deg().abs() <= 8.0 {
                            break;
                        }
                    }
                }
            }

            // Critical firmware quirk: final VISCA pan/tilt must precede zoom,
            // otherwise the pan/tilt command cancels the in-flight zoom move.
            visca
                .move_pan_tilt_absolute(shot.pan_deg, shot.tilt_deg, opts.speed)
                .await?;
            visca.set_zoom_direct(target_zoom).await?;

            // Send roll_bias alongside the final slew so roll adjusts during motion.
            let _ = self.http.set_roll_bias(target_roll).await;

            let settled = wait_pan_tilt_settled(&mut visca, Duration::from_secs(6)).await?;
            let final_zoom =
                wait_and_verify_zoom(&mut visca, target_zoom, Duration::from_secs(2)).await?;
            (settled, final_zoom)
        };

        let mut final_roll = ensure_roll_bias(&self.http, target_roll).await?;
        let mut final_joint = None;
        let mut roll_trim_steps = 0;

        if opts.roll_encoder_trim
            && let Some(target_joint) = shot.roll_joint_deg
        {
            let (trimmed_bias, settled_joint, steps) = trim_roll_to_joint(
                &self.http,
                final_roll,
                target_joint,
                opts.roll_encoder_deadband_deg,
            )
            .await?;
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

    /// Nudge ONLY the pan axis by `delta_deg` without changing tilt.
    pub async fn nudge_pan(&self, delta_deg: f64, speed: u8) -> Result<PanTiltPosition> {
        let mut visca = self.visca.lock().await;
        let cur = visca.inquire_pan_tilt().await?;
        visca
            .move_pan_tilt_absolute(cur.pan_deg() + delta_deg, cur.tilt_deg(), speed)
            .await?;
        wait_pan_tilt_settled(&mut visca, Duration::from_secs(3)).await
    }

    /// Nudge ONLY the tilt axis by `delta_deg` without changing pan.
    pub async fn nudge_tilt(&self, delta_deg: f64, speed: u8) -> Result<PanTiltPosition> {
        let mut visca = self.visca.lock().await;
        let cur = visca.inquire_pan_tilt().await?;
        visca
            .move_pan_tilt_absolute(cur.pan_deg(), cur.tilt_deg() + delta_deg, speed)
            .await?;
        wait_pan_tilt_settled(&mut visca, Duration::from_secs(3)).await
    }

    /// Set zoom directly over VISCA (`1.0..=12.0`).
    pub async fn set_zoom(&self, ratio: f64) -> Result<f64> {
        let target = clamp_zoom(ratio);
        let mut visca = self.visca.lock().await;
        visca.set_zoom_direct(target).await?;
        wait_and_verify_zoom(&mut visca, target, Duration::from_secs(2)).await
    }

    /// Set zoom over HTTP with an explicit speed (`0..=10`), ideal for smooth UI/trigger zooming.
    pub async fn set_zoom_with_speed(&self, ratio: f64, speed: u8) -> Result<f64> {
        self.http.set_zoom(ratio, speed).await
    }

    /// Nudge zoom relative to the current ratio using HTTP zoom at `speed` (`0..=10`).
    pub async fn nudge_zoom(&self, delta: f64, speed: u8) -> Result<f64> {
        let current = self.http.get_zoom().await?;
        self.http.set_zoom(current + delta, speed).await
    }

    /// Set global roll trim (`-10.0..=10.0`) and verify by readback.
    pub async fn set_roll_bias(&self, angle: f64) -> Result<f64> {
        ensure_roll_bias(&self.http, angle).await
    }

    /// Nudge global roll trim relative to the current angle.
    pub async fn nudge_roll_bias(&self, delta_deg: f64) -> Result<f64> {
        let current = self.http.get_roll_bias().await?;
        ensure_roll_bias(&self.http, current + delta_deg).await
    }

    /// Save the camera's current pose into preset `slot` (`0..=2`) and promote it to Boot Initial State.
    pub async fn set_current_as_boot_home(&self, slot: u8, name: &str) -> Result<()> {
        if slot > 2 {
            return Err(Error::InvalidParameter(format!(
                "hardware preset slot must be 0..=2, got {slot}"
            )));
        }
        self.http.set_preset(slot, name).await?;
        self.http.set_preset_as_initial_state(slot, name).await
    }

    /// Put the camera into Ethernet soft-hibernate and wait until SDK endpoints report hibernating.
    ///
    /// Only call when explicitly requested by the user.
    pub async fn sleep(&self) -> Result<()> {
        self.http.power_off().await?;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            sleep(Duration::from_secs(1)).await;
            if self.http.probe_power_state().await == PowerState::Hibernating {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Wake the camera from Ethernet soft-hibernate and wait until `READY` (plus optional gimbal un-stow).
    ///
    /// Only call when explicitly requested by the user.
    pub async fn wake(&self, wait_for_unstow: bool) -> Result<GimbalTelemetry> {
        wake_camera(&self.http, wait_for_unstow).await
    }
}

/// Wake a hibernating camera over HTTP without needing an active VISCA socket first.
///
/// Only call when explicitly requested by the user.
pub async fn wake_camera(http: &HttpClient, wait_for_unstow: bool) -> Result<GimbalTelemetry> {
    if http.probe_power_state().await != PowerState::Awake {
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
            // Tail 2 takes ~4-5 s after READY to complete its physical un-stow slew.
            if first_ready.elapsed() >= Duration::from_secs(5) && telemetry.is_still(0.3) {
                return Ok(telemetry);
            }
        }
    }

    Err(Error::Timeout(
        "camera wake and gimbal un-stow settle".to_owned(),
    ))
}

async fn wait_pan_tilt_settled(
    visca: &mut ViscaTransport,
    max_wait: Duration,
) -> Result<PanTiltPosition> {
    let deadline = Instant::now() + max_wait;
    let mut last = visca.inquire_pan_tilt().await?;
    let mut stable = 0u8;
    while Instant::now() < deadline {
        sleep(Duration::from_millis(100)).await;
        let cur = visca.inquire_pan_tilt().await?;
        if (cur.pan_steps - last.pan_steps).abs() <= 1
            && (cur.tilt_steps - last.tilt_steps).abs() <= 1
        {
            stable += 1;
            if stable >= 3 {
                return Ok(cur);
            }
        } else {
            stable = 0;
        }
        last = cur;
    }
    Ok(last)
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
        sleep(Duration::from_millis(800)).await;
        cur = visca.inquire_zoom().await?;
    }
    Ok(cur)
}

async fn ensure_roll_bias(http: &HttpClient, angle: f64) -> Result<f64> {
    let target = clamp_roll_bias(angle);
    let initial = http.get_roll_bias().await?;
    if (initial - target).abs() <= 0.15 {
        return Ok(initial);
    }
    for _ in 0..4 {
        http.set_roll_bias(target).await?;
        sleep(Duration::from_millis(350)).await;
        let readback = http.get_roll_bias().await?;
        if (readback - target).abs() <= 0.15 {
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
    let mut last_joint = None;
    while Instant::now() < deadline {
        if let Ok(t) = http.get_gimbal_telemetry().await {
            last_joint = Some(t.x_joint_deg);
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
    last_joint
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
        let next_bias = clamp_roll_bias(cur_bias + err * 0.9);
        if (next_bias - cur_bias).abs() < 0.05 {
            break;
        }
        http.set_roll_bias(next_bias).await?;
        steps += 1;
        sleep(Duration::from_millis(500)).await;
        let Some(new_joint) = wait_roll_settled(http, Duration::from_millis(1800)).await else {
            cur_bias = next_bias;
            break;
        };
        let new_err = target_joint - new_joint;
        cur_bias = next_bias;
        cur_joint = new_joint;
        if new_err.abs() >= err.abs() {
            break;
        }
    }

    Ok((cur_bias, Some(cur_joint), steps))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn singularity_arc_triggers_only_on_steep_center_crossing() {
        // Opposite pan sides with steep tilt (-40°) -> arc!
        assert_eq!(
            plan_center_crossing_arc(38.25, -38.7, -27.375, -43.05),
            Some((0.0, -15.0))
        );
        // Same side of pan = 0 -> no arc
        assert_eq!(plan_center_crossing_arc(38.25, -38.7, 2.25, -30.0), None);
        // Opposite pan sides with shallow tilt (-10°) -> no arc
        assert_eq!(plan_center_crossing_arc(30.0, -10.0, -30.0, -12.0), None);
    }

    #[test]
    fn jog_mapping_applies_axis_lock_deadzone_and_inverted_signs() {
        let map = JogMapping {
            deadzone: 0.1,
            curve_exponent: 1.0,
            max_speed: 50,
            inverted_mount: true,
        };
        // Inside deadzone -> (0, 0)
        assert_eq!(
            map.map_speeds(
                JogInput {
                    pan: 0.05,
                    tilt: -0.09
                },
                AxisLock::Free
            ),
            (0, 0)
        );
        // Full right + full up on inverted mount -> pitch=-50 (up), yaw=+50 (right)
        assert_eq!(
            map.map_speeds(
                JogInput {
                    pan: 1.0,
                    tilt: 1.0
                },
                AxisLock::Free
            ),
            (-50, 50)
        );
        // PanOnly zeroes pitch regardless of tilt input
        assert_eq!(
            map.map_speeds(
                JogInput {
                    pan: 1.0,
                    tilt: 1.0
                },
                AxisLock::PanOnly
            ),
            (0, 50)
        );
        // TiltOnly zeroes yaw regardless of pan input
        assert_eq!(
            map.map_speeds(
                JogInput {
                    pan: 1.0,
                    tilt: -1.0
                },
                AxisLock::TiltOnly
            ),
            (50, 0)
        );
        // Upright mount flips pitch sign
        let upright = JogMapping {
            inverted_mount: false,
            ..map
        };
        assert_eq!(
            upright.map_speeds(
                JogInput {
                    pan: 0.0,
                    tilt: 1.0
                },
                AxisLock::Free
            ),
            (50, 0)
        );
    }

    #[tokio::test]
    async fn jog_session_drop_sends_emergency_stop() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let _ = tx.send(req);
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let http = HttpClient::with_base_url(format!("http://{addr}")).unwrap();
        {
            let mut jog = JogSession::new(http, JogMapping::default());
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
            // Drop without explicit stop() -> must fire guaranteed emergency stop!
        }

        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(first.contains("\"stop\":false"));
        assert!(first.contains("\"pitch\":0"));
        assert!(second.contains("\"stop\":true"));
        assert!(second.contains("\"yaw\":0"));

        server.await.unwrap();
    }
}
