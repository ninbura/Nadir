//! Dedicated Tokio backend runtime bridging `nadir-core`, GPUI, and the local WebSocket server.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::future::join_all;
use nadir_core::{
    AppTheme, CameraController, CameraProfile, Config, DEFAULT_VIRTUAL_CAMERA_ID, HttpClient,
    JogInput, JogMapping, JogSession, LinkedCameraPose, MAX_VIRTUAL_CAMERAS,
    PowerState as CorePower, RecallOptions, ShotStore, StatusWatcher, VirtualCameraConfig,
    wake_camera,
};
use nadir_protocol::{
    AxisLock, CameraStatusPayload, Command, ErrorCode, Event, MotionReason, NudgeAxis, Orientation,
    PowerState, RecallSummary, ServerMessage, Shot,
};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot, watch};
use uuid::Uuid;

use crate::convert::{
    anti_flicker_to_firmware_str, axis_lock_from_wire, core_error_to_code, exposure_from_wire,
    focus_from_wire, image_to_wire, picture_from_wire, power_state_to_wire, recall_report_to_wire,
    shot_to_wire, telemetry_to_wire, white_balance_from_wire,
};
use crate::gamepad::GamepadStatus;
use crate::server::{self, BoundWsServer};

/// Caller identity `0` represents the local desktop UI; `1` represents the local gamepad;
/// WebSocket clients use IDs `>= 2`.
pub const UI_CALLER_ID: u64 = 0;
/// Dedicated caller identity for the local `gilrs` game controller polling thread.
pub const GAMEPAD_CALLER_ID: u64 = 1;

/// Status or error feedback banner displayed in the desktop UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BannerMessage {
    /// Monotonic sequence number so repeated messages still register as fresh.
    pub seq: u64,
    /// `true` for errors, `false` for informational confirmations.
    pub is_error: bool,
    /// Human-readable message text.
    pub text: String,
}

/// Lightweight per-camera summary exposed to the desktop UI switcher and manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraSummary {
    /// Stable camera profile UUID.
    pub id: Uuid,
    /// User-assigned camera label (e.g. `"Overhead"`).
    pub name: String,
    /// Configured LAN IP address, if any.
    pub ip: Option<IpAddr>,
    /// Whether this camera currently has an active control connection.
    pub connected: bool,
    /// Latest reachability / hibernate power state.
    pub power_state: PowerState,
    /// Firmware-advertised camera name when connected, if known.
    pub camera_name: Option<String>,
    /// Preferred local UVC preview device name, if saved.
    pub preview_device: Option<String>,
    /// Preferred GPUI preview render resolution `(width, height)`, if saved.
    pub preview_resolution: Option<(u32, u32)>,
    /// Preferred hardware UVC capture resolution `(width, height)`, if saved.
    pub capture_resolution: Option<(u32, u32)>,
    /// Preferred locked hardware capture FPS (`None` = Auto), if saved.
    pub capture_fps: Option<u32>,
    /// Whether strict AVFoundation configuration locking is enabled for this camera.
    pub lock_capture_config: bool,
}

/// Complete live state snapshot observed by GPUI and used to hydrate newly connected WS clients.
#[derive(Debug, Clone, PartialEq)]
pub struct AppSnapshot {
    /// Currently selected active camera profile UUID.
    pub active_camera_id: Uuid,
    /// Summaries of all configured camera profiles in display order.
    pub cameras: Vec<CameraSummary>,
    /// Configured IP address of the active camera, if any.
    pub camera_ip: Option<IpAddr>,
    /// Actual bound loopback WebSocket address (`127.0.0.1:<port>`).
    pub api_addr: SocketAddr,
    /// Number of currently connected local WebSocket clients.
    pub ws_clients: usize,
    /// Ordered list of saved shots.
    pub shots: Vec<Shot>,
    /// Configured post-wake boot shot UUID for the active camera, if any.
    pub boot_shot_id: Option<Uuid>,
    /// Currently active/recalled shot UUID, if any.
    pub active_shot_id: Option<Uuid>,
    /// Most recent shot recall summary, if any.
    pub last_recall: Option<RecallSummary>,
    /// Latest live camera status and telemetry for the active camera.
    pub status: CameraStatusPayload,
    /// Whether motion or a power transition is currently active.
    pub moving: bool,
    /// Reason for active motion, if any.
    pub moving_reason: Option<MotionReason>,
    /// Current persisted configuration.
    pub config: Config,
    /// Latest user-facing status/error banner for the UI.
    pub banner: Option<BannerMessage>,
    /// Live local game controller status and enable flag.
    pub gamepad: GamepadStatus,
}

/// Structured command execution error returned to WebSocket callers and UI feedback.
#[derive(Debug, Clone)]
pub struct CommandError {
    pub code: ErrorCode,
    pub message: String,
}

impl CommandError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Requests sent from GPUI, the gamepad thread, or the local WebSocket server to the Tokio backend.
pub enum BackendRequest {
    /// Execute a v1 protocol command.
    Protocol {
        caller_id: u64,
        /// For `GAMEPAD_CALLER_ID`, the `GamepadGate` epoch observed when this command was created.
        gamepad_gate_epoch: Option<u64>,
        command: Command,
        reply: Option<oneshot::Sender<std::result::Result<(), CommandError>>>,
    },
    /// Stop jog only if `caller_id` currently owns the active jog session (used on WS/gamepad disconnect).
    StopJogIfOwner { caller_id: u64 },
    /// Fast unverified roll-trim step for continuous analog-stick input (gated by `gate_epoch`).
    GamepadRollStep {
        gate_epoch: u64,
        delta: f64,
        reply: oneshot::Sender<std::result::Result<(), CommandError>>,
    },
    /// Configure and connect (or reconnect) the active camera to an IP address.
    ConnectCamera { ip: IpAddr },
    /// Disconnect from the active camera without changing saved IP (disables auto-reconnect until Connect/Wake).
    DisconnectCamera,
    /// Switch the currently selected active camera profile.
    SelectCamera { id: Uuid },
    /// Add a new camera profile, select it, and optionally connect immediately.
    AddCamera { name: String, ip: Option<IpAddr> },
    /// Update a camera profile's name and/or IP address.
    UpdateCamera {
        id: Uuid,
        name: String,
        ip: Option<IpAddr>,
    },
    /// Remove a camera profile (never removes the final remaining camera).
    RemoveCamera { id: Uuid },
    /// Save a shot for the active camera, optionally linking all other currently connected cameras.
    SaveLinkedShot {
        name: String,
        include_image_settings: bool,
        link_all_connected: bool,
    },
    /// Capture the active camera's current pose and link/update it on an existing shot.
    LinkActiveCameraToShot {
        shot_id: Uuid,
        include_image_settings: bool,
    },
    /// Remove a linked camera pose from an existing shot.
    UnlinkCameraFromShot { shot_id: Uuid, camera_id: Uuid },
    /// Set or clear the per-shot motor-encoder roll trim override (`None` = inherit camera default).
    SetShotRollEncoderTrim {
        shot_id: Uuid,
        camera_id: Uuid,
        roll_encoder_trim: Option<bool>,
    },
    /// Refresh full camera status & image settings immediately.
    RefreshNow,
    /// Update motion/config flags for the active camera and persist to `config.toml`.
    UpdateMotionConfig {
        default_speed: u8,
        inverted_mount: bool,
        singularity_arc_enabled: bool,
        roll_encoder_trim_enabled: bool,
    },
    /// Persist desktop color theme preference (`dark` or `light`).
    SetTheme { theme: AppTheme },
    /// Persist preferred live capture & preview settings for a camera profile.
    SetCapturePrefs {
        camera_id: Uuid,
        device: Option<String>,
        preview_resolution: Option<(u32, u32)>,
        capture_resolution: Option<(u32, u32)>,
        capture_fps: Option<u32>,
        lock_capture_config: bool,
    },
    /// Add a new dynamic virtual camera to `config.virtual_cameras`.
    AddVirtualCamera { name: String },
    /// Update a dynamic virtual camera's name, enable state, output resolution, or CFR pacing.
    UpdateVirtualCamera {
        id: Uuid,
        name: String,
        enabled: bool,
        output_resolution: Option<(u32, u32)>,
        constant_fps: bool,
    },
    /// Remove a dynamic virtual camera (primary bootstrap device cannot be removed).
    RemoveVirtualCamera { id: Uuid },
    /// Clear the UI feedback banner.
    ClearBanner,
    /// Gracefully stop any active jog session and shut down the backend.
    Shutdown { reply: oneshot::Sender<()> },
}

/// Shared atomic gate coordinating gamepad enablement, window focus, and status between
/// GPUI, the dedicated gamepad OS thread, and `BackendEngine`.
struct GamepadGate {
    status: std::sync::Mutex<GamepadStatus>,
    enabled: AtomicBool,
    window_focused: AtomicBool,
    background_input: AtomicBool,
    gate_epoch: AtomicU64,
}

impl GamepadGate {
    fn new() -> Self {
        Self {
            status: std::sync::Mutex::new(GamepadStatus::default()),
            enabled: AtomicBool::new(true),
            window_focused: AtomicBool::new(true),
            background_input: AtomicBool::new(false),
            gate_epoch: AtomicU64::new(0),
        }
    }

    fn is_input_active(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
            && (self.window_focused.load(Ordering::Acquire)
                || self.background_input.load(Ordering::Acquire))
    }

    fn gate_epoch(&self) -> u64 {
        self.gate_epoch.load(Ordering::Acquire)
    }

    fn allows_command(&self, expected_epoch: Option<u64>, command: &Command) -> bool {
        // Explicit emergency stop and zero-delta zoom brakes are always permitted so a user
        // (or focus-loss / disconnect cleanup) can always halt motion.
        if matches!(command, Command::Stop)
            || matches!(
                command,
                Command::Nudge {
                    axis: NudgeAxis::Zoom,
                    delta,
                    ..
                } if *delta == 0.0
            )
        {
            return true;
        }
        if !self.is_input_active() {
            return false;
        }
        expected_epoch.is_none_or(|expected| self.gate_epoch() == expected)
    }
}

/// Cloneable handle used by GPUI, the gamepad thread, and the WebSocket server to talk to the Tokio backend.
#[derive(Clone)]
pub struct BackendHandle {
    tx: mpsc::UnboundedSender<BackendRequest>,
    snapshot_rx: watch::Receiver<AppSnapshot>,
    events_tx: broadcast::Sender<ServerMessage>,
    ws_clients: Arc<AtomicUsize>,
    next_ws_client_id: Arc<AtomicU64>,
    api_addr: SocketAddr,
    gamepad_gate: Arc<GamepadGate>,
}

impl BackendHandle {
    /// Actual bound loopback address of the local WebSocket server (`127.0.0.1:<port>`).
    pub fn api_addr(&self) -> SocketAddr {
        self.api_addr
    }

    /// Allocate a unique caller ID (`>= 2`) for a newly connected WebSocket client.
    pub fn allocate_ws_client_id(&self) -> u64 {
        self.next_ws_client_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Cheap zero-clone accessor for the current latched [`AxisLock`] (used by the 50 Hz gamepad loop).
    pub fn axis_lock(&self) -> AxisLock {
        self.snapshot_rx.borrow().status.axis_lock
    }

    /// Cheap zero-clone accessor for the active camera's current [`PowerState`].
    pub fn power_state(&self) -> PowerState {
        self.snapshot_rx.borrow().status.power_state
    }

    /// Borrow a clone of the latest [`AppSnapshot`].
    pub fn snapshot(&self) -> AppSnapshot {
        let mut snap = self.snapshot_rx.borrow().clone();
        snap.ws_clients = self.ws_clients.load(Ordering::Relaxed);
        if let Ok(gp) = self.gamepad_gate.status.lock() {
            snap.gamepad = gp.clone();
        }
        snap.gamepad.enabled = self.gamepad_gate.enabled.load(Ordering::Acquire);
        snap.gamepad.background_input = self.gamepad_gate.background_input.load(Ordering::Acquire);
        snap.gamepad.window_focused = self.gamepad_gate.window_focused.load(Ordering::Acquire);
        snap
    }

    /// Subscribe to broadcast [`ServerMessage`] frames for WebSocket clients.
    pub fn subscribe_events(&self) -> broadcast::Receiver<ServerMessage> {
        self.events_tx.subscribe()
    }

    /// Shared counter of connected local WebSocket clients.
    pub fn ws_client_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.ws_clients)
    }

    /// Fire-and-forget a v1 protocol command from the GPUI thread.
    pub fn send_command(&self, command: Command) {
        self.send_command_as(UI_CALLER_ID, command);
    }

    /// Fire-and-forget a v1 protocol command under an explicit `caller_id`.
    pub fn send_command_as(&self, caller_id: u64, command: Command) {
        let _ = self.tx.send(BackendRequest::Protocol {
            caller_id,
            gamepad_gate_epoch: None,
            command,
            reply: None,
        });
    }

    /// Fire-and-forget a gamepad protocol command gated by `gate_epoch`.
    pub fn send_gamepad_command(&self, gate_epoch: u64, command: Command) {
        if !self.gamepad_gate.allows_command(Some(gate_epoch), &command) {
            return;
        }
        let _ = self.tx.send(BackendRequest::Protocol {
            caller_id: GAMEPAD_CALLER_ID,
            gamepad_gate_epoch: Some(gate_epoch),
            command,
            reply: None,
        });
    }

    /// Enqueue a gamepad protocol command gated by `gate_epoch` and return a receiver that
    /// resolves when it finishes. Safe to call and poll via `try_recv()` from non-Tokio threads.
    pub fn dispatch_gamepad_command(
        &self,
        gate_epoch: u64,
        command: Command,
    ) -> oneshot::Receiver<std::result::Result<(), CommandError>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if !self.gamepad_gate.allows_command(Some(gate_epoch), &command) {
            let _ = reply_tx.send(Ok(()));
            return reply_rx;
        }
        let _ = self.tx.send(BackendRequest::Protocol {
            caller_id: GAMEPAD_CALLER_ID,
            gamepad_gate_epoch: Some(gate_epoch),
            command,
            reply: Some(reply_tx),
        });
        reply_rx
    }

    /// Execute a v1 protocol command asynchronously and await its result (used by WS server & UI sequential actions).
    pub async fn execute_command_as(
        &self,
        caller_id: u64,
        command: Command,
    ) -> std::result::Result<(), CommandError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(BackendRequest::Protocol {
                caller_id,
                gamepad_gate_epoch: None,
                command,
                reply: Some(reply_tx),
            })
            .map_err(|_| CommandError::new(ErrorCode::Internal, "backend is shutting down"))?;
        reply_rx
            .await
            .map_err(|_| CommandError::new(ErrorCode::Internal, "backend dropped command reply"))?
    }

    /// Enable or disable local game controller processing. Disabling immediately stops any
    /// active jog owned by the gamepad without interrupting UI or WebSocket jogs.
    pub fn set_gamepad_enabled(&self, enabled: bool) {
        let prev = self.gamepad_gate.enabled.swap(enabled, Ordering::AcqRel);
        if prev && !enabled {
            self.gamepad_gate.gate_epoch.fetch_add(1, Ordering::AcqRel);
            self.stop_jog_if_owner(GAMEPAD_CALLER_ID);
        }
    }

    /// Allow or block game controller input while the desktop window is unfocused.
    pub fn set_gamepad_background_input(&self, allow: bool) {
        let prev = self
            .gamepad_gate
            .background_input
            .swap(allow, Ordering::AcqRel);
        if prev && !allow && !self.gamepad_gate.window_focused.load(Ordering::Acquire) {
            self.gamepad_gate.gate_epoch.fetch_add(1, Ordering::AcqRel);
            self.stop_jog_if_owner(GAMEPAD_CALLER_ID);
        }
    }

    /// Returns whether local game controller processing is currently enabled.
    pub fn is_gamepad_enabled(&self) -> bool {
        self.gamepad_gate.enabled.load(Ordering::Acquire)
    }

    /// Returns `(input_active, gate_epoch)` for the dedicated gamepad polling loop.
    pub fn gamepad_gate_state(&self) -> (bool, u64) {
        let epoch = self.gamepad_gate.gate_epoch();
        let active = self.gamepad_gate.is_input_active();
        (active, epoch)
    }

    /// Notify the backend/gamepad bridge of desktop window focus transitions.
    /// Losing focus when background input is off immediately bumps the gate epoch and stops
    /// any active gamepad-owned jog.
    pub fn notify_window_focus(&self, focused: bool) {
        let prev = self
            .gamepad_gate
            .window_focused
            .swap(focused, Ordering::AcqRel);
        if prev && !focused && !self.gamepad_gate.background_input.load(Ordering::Acquire) {
            self.gamepad_gate.gate_epoch.fetch_add(1, Ordering::AcqRel);
            self.stop_jog_if_owner(GAMEPAD_CALLER_ID);
        }
    }

    /// Update the live gamepad connection/status metadata shown in the desktop UI.
    pub fn set_gamepad_status(&self, status: GamepadStatus) {
        if let Ok(mut guard) = self.gamepad_gate.status.lock() {
            *guard = status;
        }
    }

    /// Enqueue a fast continuous right-stick roll trim step gated by `gate_epoch`.
    pub fn dispatch_gamepad_roll_step(
        &self,
        gate_epoch: u64,
        delta: f64,
    ) -> oneshot::Receiver<std::result::Result<(), CommandError>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if !self.gamepad_gate.is_input_active() || self.gamepad_gate.gate_epoch() != gate_epoch {
            let _ = reply_tx.send(Ok(()));
            return reply_rx;
        }
        let _ = self.tx.send(BackendRequest::GamepadRollStep {
            gate_epoch,
            delta,
            reply: reply_tx,
        });
        reply_rx
    }

    /// Stop active jog only if `caller_id` currently owns it (prevents one WS client disconnect from stopping another).
    pub fn stop_jog_if_owner(&self, caller_id: u64) {
        let _ = self.tx.send(BackendRequest::StopJogIfOwner { caller_id });
    }

    /// Connect the active camera to `ip` and persist it in `config.toml`.
    pub fn connect_camera(&self, ip: IpAddr) {
        let _ = self.tx.send(BackendRequest::ConnectCamera { ip });
    }

    /// Disconnect the active camera transports and disable auto-reconnect until reconnected.
    pub fn disconnect_camera(&self) {
        let _ = self.tx.send(BackendRequest::DisconnectCamera);
    }

    /// Switch the selected active camera profile.
    pub fn select_camera(&self, id: Uuid) {
        let _ = self.tx.send(BackendRequest::SelectCamera { id });
    }

    /// Add a new camera profile and switch to it.
    pub fn add_camera(&self, name: impl Into<String>, ip: Option<IpAddr>) {
        let _ = self.tx.send(BackendRequest::AddCamera {
            name: name.into(),
            ip,
        });
    }

    /// Update a camera profile's name and/or IP address.
    pub fn update_camera(&self, id: Uuid, name: impl Into<String>, ip: Option<IpAddr>) {
        let _ = self.tx.send(BackendRequest::UpdateCamera {
            id,
            name: name.into(),
            ip,
        });
    }

    /// Remove a camera profile (when more than one exists).
    pub fn remove_camera(&self, id: Uuid) {
        let _ = self.tx.send(BackendRequest::RemoveCamera { id });
    }

    /// Save a shot for the active camera, optionally linking all other connected cameras.
    pub fn save_linked_shot(
        &self,
        name: impl Into<String>,
        include_image_settings: bool,
        link_all_connected: bool,
    ) {
        let _ = self.tx.send(BackendRequest::SaveLinkedShot {
            name: name.into(),
            include_image_settings,
            link_all_connected,
        });
    }

    /// Capture the active camera's current pose and link it to an existing shot.
    pub fn link_active_camera_to_shot(&self, shot_id: Uuid, include_image_settings: bool) {
        let _ = self.tx.send(BackendRequest::LinkActiveCameraToShot {
            shot_id,
            include_image_settings,
        });
    }

    /// Remove a linked camera pose from an existing shot.
    pub fn unlink_camera_from_shot(&self, shot_id: Uuid, camera_id: Uuid) {
        let _ = self
            .tx
            .send(BackendRequest::UnlinkCameraFromShot { shot_id, camera_id });
    }

    /// Set or clear the per-shot motor-encoder roll trim override (`None` = Auto, `Some(false)` = Exact roll, `Some(true)` = Trim).
    pub fn set_shot_roll_encoder_trim(
        &self,
        shot_id: Uuid,
        camera_id: Uuid,
        roll_encoder_trim: Option<bool>,
    ) {
        let _ = self.tx.send(BackendRequest::SetShotRollEncoderTrim {
            shot_id,
            camera_id,
            roll_encoder_trim,
        });
    }

    /// Persist preferred desktop theme (`dark` or `light`).
    pub fn set_theme(&self, theme: AppTheme) {
        let _ = self.tx.send(BackendRequest::SetTheme { theme });
    }

    /// Persist preferred live capture & preview settings for `camera_id`.
    pub fn set_capture_prefs(
        &self,
        camera_id: Uuid,
        device: Option<String>,
        preview_resolution: Option<(u32, u32)>,
        capture_resolution: Option<(u32, u32)>,
        capture_fps: Option<u32>,
        lock_capture_config: bool,
    ) {
        let _ = self.tx.send(BackendRequest::SetCapturePrefs {
            camera_id,
            device,
            preview_resolution,
            capture_resolution,
            capture_fps,
            lock_capture_config,
        });
    }

    /// Add a new dynamic virtual camera and persist `config.toml`.
    pub fn add_virtual_camera(&self, name: String) {
        let _ = self.tx.send(BackendRequest::AddVirtualCamera { name });
    }

    /// Update an existing virtual camera's name, enabled state, output resolution, or CFR pacing.
    pub fn update_virtual_camera(
        &self,
        id: Uuid,
        name: String,
        enabled: bool,
        output_resolution: Option<(u32, u32)>,
        constant_fps: bool,
    ) {
        let _ = self.tx.send(BackendRequest::UpdateVirtualCamera {
            id,
            name,
            enabled,
            output_resolution,
            constant_fps,
        });
    }

    /// Remove a dynamic virtual camera (primary camera cannot be removed).
    pub fn remove_virtual_camera(&self, id: Uuid) {
        let _ = self.tx.send(BackendRequest::RemoveVirtualCamera { id });
    }

    /// Trigger an immediate status + image settings refresh.
    pub fn refresh_now(&self) {
        let _ = self.tx.send(BackendRequest::RefreshNow);
    }

    /// Update motion preferences and save `config.toml`.
    pub fn update_motion_config(
        &self,
        default_speed: u8,
        inverted_mount: bool,
        singularity_arc_enabled: bool,
        roll_encoder_trim_enabled: bool,
    ) {
        let _ = self.tx.send(BackendRequest::UpdateMotionConfig {
            default_speed,
            inverted_mount,
            singularity_arc_enabled,
            roll_encoder_trim_enabled,
        });
    }

    /// Dismiss the current UI banner.
    pub fn clear_banner(&self) {
        let _ = self.tx.send(BackendRequest::ClearBanner);
    }

    /// Request graceful shutdown (stopping any active gimbal jog first).
    pub fn request_shutdown(&self) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        let _ = self.tx.send(BackendRequest::Shutdown { reply: tx });
        rx
    }
}

/// Owning guard for the dedicated Tokio OS thread.
pub struct BackendRuntime {
    handle: BackendHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl BackendRuntime {
    /// Spawn the Tokio backend thread, bind the loopback `127.0.0.1` WebSocket server,
    /// and start polling/serving immediately.
    pub fn start(mut config: Config, config_path: PathBuf, store: ShotStore) -> Result<Self> {
        let active_camera_id = config.ensure_cameras();
        config.ensure_virtual_cameras();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<BackendHandle>>(1);

        let thread = std::thread::Builder::new()
            .name("nadir-backend".to_owned())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "failed to create Tokio backend runtime: {err}"
                        )));
                        return;
                    }
                };

                rt.block_on(async move {
                    let bound = match server::bind_loopback(config.api_port).await {
                        Ok(b) => b,
                        Err(err) => {
                            let _ = ready_tx.send(Err(err));
                            return;
                        }
                    };
                    let api_addr = bound.local_addr();
                    let (req_tx, req_rx) = mpsc::unbounded_channel();
                    let (events_tx, _) = broadcast::channel(256);
                    let ws_clients = Arc::new(AtomicUsize::new(0));

                    let initial_shots: Vec<Shot> = store.shots().iter().map(shot_to_wire).collect();
                    let initial_statuses: HashMap<Uuid, CameraStatusPayload> = config
                        .cameras
                        .iter()
                        .map(|c| {
                            (
                                c.id,
                                CameraStatusPayload {
                                    connected: false,
                                    power_state: PowerState::Unreachable,
                                    axis_lock: AxisLock::Free,
                                    ..CameraStatusPayload::default()
                                },
                            )
                        })
                        .collect();
                    let initial_summaries = build_camera_summaries(&config, &initial_statuses);
                    let initial_snapshot = AppSnapshot {
                        active_camera_id,
                        cameras: initial_summaries,
                        camera_ip: config.camera_ip,
                        api_addr,
                        ws_clients: 0,
                        shots: initial_shots,
                        boot_shot_id: config.boot_shot_id,
                        active_shot_id: None,
                        last_recall: None,
                        status: CameraStatusPayload {
                            connected: false,
                            power_state: PowerState::Unreachable,
                            axis_lock: AxisLock::Free,
                            ..CameraStatusPayload::default()
                        },
                        moving: false,
                        moving_reason: None,
                        config: config.clone(),
                        banner: None,
                        gamepad: GamepadStatus::default(),
                    };
                    let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot);

                    let gamepad_gate = Arc::new(GamepadGate::new());

                    let handle = BackendHandle {
                        tx: req_tx,
                        snapshot_rx,
                        events_tx: events_tx.clone(),
                        ws_clients: Arc::clone(&ws_clients),
                        next_ws_client_id: Arc::new(AtomicU64::new(2)),
                        api_addr,
                        gamepad_gate: Arc::clone(&gamepad_gate),
                    };

                    if ready_tx.send(Ok(handle.clone())).is_err() {
                        return;
                    }

                    let engine = Arc::new(BackendEngine::new(
                        config,
                        config_path,
                        store,
                        initial_statuses,
                        snapshot_tx,
                        events_tx,
                        Arc::clone(&ws_clients),
                        gamepad_gate,
                    ));

                    run_backend_loop(engine, handle, bound, req_rx).await;
                });
            })
            .context("spawning nadir-backend OS thread")?;

        let handle = ready_rx
            .recv()
            .context("nadir-backend thread exited before startup completed")??;

        Ok(Self {
            handle,
            thread: Some(thread),
        })
    }

    /// Borrow the cloneable [`BackendHandle`].
    pub fn handle(&self) -> BackendHandle {
        self.handle.clone()
    }

    /// Shut down the backend cleanly (ensuring any active jog sends `gimbal_stop`) and join the OS thread.
    pub fn shutdown(mut self) {
        let rx = self.handle.request_shutdown();
        let _ = rx.blocking_recv();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for BackendRuntime {
    fn drop(&mut self) {
        if self.thread.is_some() {
            drop(self.handle.request_shutdown());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

struct ActiveCamera {
    controller: Arc<CameraController>,
    jog: Arc<JogSession>,
    watcher: StatusWatcher,
}

#[derive(Debug, Default)]
struct CallerJogState {
    stop_epoch: u64,
    pending_jogs: usize,
}

/// RAII guard that releases reserved camera IDs from `busy_cameras` when blocking motion ends.
struct BusyCameraGuard<'a> {
    busy_cameras: &'a std::sync::Mutex<HashSet<Uuid>>,
    reserved: Vec<Uuid>,
}

impl Drop for BusyCameraGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.busy_cameras.lock() {
            for id in &self.reserved {
                guard.remove(id);
            }
        }
    }
}

/// Decrements a caller's `pending_jogs` count when a queued jog task finishes (even on panic/cancel).
struct PendingJogGuard {
    engine: Arc<BackendEngine>,
    caller_id: u64,
}

impl Drop for PendingJogGuard {
    fn drop(&mut self) {
        self.engine.finish_pending_jog(self.caller_id);
    }
}

/// FIFO intake snapshot captured synchronously in `run_backend_loop` before spawning a task.
#[derive(Debug, Clone, Copy)]
struct ProtocolIntake {
    caller_id: u64,
    expected_jog_epoch: u64,
    expected_caller_epoch: u64,
    expected_gamepad_gate: Option<u64>,
}

fn build_camera_summaries(
    cfg: &Config,
    statuses: &HashMap<Uuid, CameraStatusPayload>,
) -> Vec<CameraSummary> {
    cfg.cameras
        .iter()
        .map(|cam| {
            let st = statuses.get(&cam.id);
            CameraSummary {
                id: cam.id,
                name: cam.name.clone(),
                ip: cam.ip,
                connected: st.is_some_and(|s| s.connected),
                power_state: st.map(|s| s.power_state).unwrap_or(PowerState::Unreachable),
                camera_name: st.and_then(|s| s.camera_name.clone()),
                preview_device: cam.preview_device.clone(),
                preview_resolution: cam.preview_resolution,
                capture_resolution: cam.capture_resolution,
                capture_fps: cam.capture_fps,
                lock_capture_config: cam.lock_capture_config,
            }
        })
        .collect()
}

struct BackendEngine {
    config: Mutex<Config>,
    config_path: PathBuf,
    store: Mutex<ShotStore>,
    /// Serializes connect / disconnect transitions so handles can never split across two connections.
    connect_lock: Mutex<()>,
    /// Per-camera connect generation counters so concurrent reconnects on different cameras don't collide.
    connect_gens: std::sync::Mutex<HashMap<Uuid, u64>>,
    /// Active live connections keyed by `CameraProfile.id`.
    cameras: Mutex<HashMap<Uuid, ActiveCamera>>,
    /// Latest live camera status keyed by `CameraProfile.id`.
    camera_statuses: std::sync::Mutex<HashMap<Uuid, CameraStatusPayload>>,
    /// Serializes ordered Jog / Stop operations so a stale jog can never execute after Stop or release.
    jog_serial_lock: Mutex<()>,
    /// Incremented synchronously on Stop, zero-jog, Disconnect, or Shutdown to invalidate queued jogs.
    jog_epoch: AtomicU64,
    /// Per-caller FIFO stop epochs and pending jog counts so stale queued jogs cannot slip past
    /// `StopJogIfOwner` and idle entries can be pruned safely.
    caller_jog_states: std::sync::Mutex<HashMap<u64, CallerJogState>>,
    /// Tracks which caller (`0` = UI, `1` = Gamepad, `>= 2` = WS client ID, `u64::MAX` = none) currently owns active jog motion.
    jog_owner: AtomicU64,
    /// Caller epoch of the jog that currently owns `jog_owner` (prevents a stale stop task from
    /// halting a newer jog started by the same caller after the stop was enqueued).
    jog_owner_epoch: AtomicU64,
    /// Camera profile UUID currently owned by the active jog session (prevents background camera
    /// reconnects from clearing the active camera's jog ownership).
    jog_owner_camera: std::sync::Mutex<Option<Uuid>>,
    /// Cameras reserved by an in-flight blocking motion (`RecallShot`, `SetPanTilt`, etc.) so
    /// continuous jog heartbeats cannot restart motion between stop, AI preflight, and VISCA move.
    busy_cameras: std::sync::Mutex<HashSet<Uuid>>,
    /// Shared gamepad enablement/focus gate validated at dispatch and under `jog_serial_lock`.
    gamepad_gate: Arc<GamepadGate>,
    /// Cameras explicitly disconnected by the user (auto-reconnect polling stays paused until Connect/Wake).
    user_disconnected: std::sync::Mutex<HashSet<Uuid>>,
    /// Rejects new jogs and commits during teardown.
    shutting_down: AtomicBool,
    /// Prevents 1 s poll ticks from stacking up when cameras are slow or unreachable.
    poll_in_flight: AtomicBool,
    snapshot_tx: watch::Sender<AppSnapshot>,
    events_tx: broadcast::Sender<ServerMessage>,
    ws_clients: Arc<AtomicUsize>,
    banner_seq: AtomicU64,
}

const NO_JOG_OWNER: u64 = u64::MAX;

impl BackendEngine {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: Config,
        config_path: PathBuf,
        store: ShotStore,
        initial_statuses: HashMap<Uuid, CameraStatusPayload>,
        snapshot_tx: watch::Sender<AppSnapshot>,
        events_tx: broadcast::Sender<ServerMessage>,
        ws_clients: Arc<AtomicUsize>,
        gamepad_gate: Arc<GamepadGate>,
    ) -> Self {
        Self {
            config: Mutex::new(config),
            config_path,
            store: Mutex::new(store),
            connect_lock: Mutex::new(()),
            connect_gens: std::sync::Mutex::new(HashMap::new()),
            cameras: Mutex::new(HashMap::new()),
            camera_statuses: std::sync::Mutex::new(initial_statuses),
            jog_serial_lock: Mutex::new(()),
            jog_epoch: AtomicU64::new(0),
            caller_jog_states: std::sync::Mutex::new(HashMap::new()),
            jog_owner: AtomicU64::new(NO_JOG_OWNER),
            jog_owner_epoch: AtomicU64::new(0),
            jog_owner_camera: std::sync::Mutex::new(None),
            busy_cameras: std::sync::Mutex::new(HashSet::new()),
            gamepad_gate,
            user_disconnected: std::sync::Mutex::new(HashSet::new()),
            shutting_down: AtomicBool::new(false),
            poll_in_flight: AtomicBool::new(false),
            snapshot_tx,
            events_tx,
            ws_clients,
            banner_seq: AtomicU64::new(1),
        }
    }

    fn active_camera_id(&self) -> Uuid {
        self.snapshot_tx.borrow().active_camera_id
    }

    fn set_jog_owner_camera(&self, camera_id: Option<Uuid>) {
        if let Ok(mut guard) = self.jog_owner_camera.lock() {
            *guard = camera_id;
        }
    }

    fn jog_owner_camera(&self) -> Option<Uuid> {
        self.jog_owner_camera.lock().ok().and_then(|g| *g)
    }

    fn is_camera_busy(&self, camera_id: Uuid) -> bool {
        self.busy_cameras
            .lock()
            .ok()
            .is_some_and(|set| set.contains(&camera_id))
    }

    /// Reserve `camera_ids` against concurrent blocking motion and jog restarts until dropped.
    fn reserve_busy_cameras(
        &self,
        camera_ids: &[Uuid],
    ) -> std::result::Result<BusyCameraGuard<'_>, CommandError> {
        let mut guard = self
            .busy_cameras
            .lock()
            .map_err(|_| CommandError::new(ErrorCode::Internal, "busy camera lock poisoned"))?;
        for &id in camera_ids {
            if guard.contains(&id) {
                return Err(CommandError::new(
                    ErrorCode::Busy,
                    "another blocking motion is already in progress on this camera",
                ));
            }
        }
        let mut reserved = Vec::with_capacity(camera_ids.len());
        for &id in camera_ids {
            if guard.insert(id) {
                reserved.push(id);
            }
        }
        Ok(BusyCameraGuard {
            busy_cameras: &self.busy_cameras,
            reserved,
        })
    }

    fn next_connect_gen(&self, camera_id: Uuid) -> u64 {
        if let Ok(mut map) = self.connect_gens.lock() {
            let entry = map.entry(camera_id).or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        } else {
            0
        }
    }

    fn current_connect_gen(&self, camera_id: Uuid) -> u64 {
        self.connect_gens
            .lock()
            .ok()
            .and_then(|map| map.get(&camera_id).copied())
            .unwrap_or(0)
    }

    fn set_user_disconnected(&self, camera_id: Uuid, disconnected: bool) {
        if let Ok(mut set) = self.user_disconnected.lock() {
            if disconnected {
                set.insert(camera_id);
            } else {
                set.remove(&camera_id);
            }
        }
    }

    fn is_user_disconnected(&self, camera_id: Uuid) -> bool {
        self.user_disconnected
            .lock()
            .ok()
            .is_some_and(|set| set.contains(&camera_id))
    }

    fn sync_config_to_snapshot(&self, cfg: &Config) {
        let active_id = cfg
            .active_camera_id
            .unwrap_or_else(|| self.active_camera_id());
        let (summaries, active_status) = if let Ok(statuses) = self.camera_statuses.lock() {
            (
                build_camera_summaries(cfg, &statuses),
                statuses.get(&active_id).cloned().unwrap_or_default(),
            )
        } else {
            (
                build_camera_summaries(cfg, &HashMap::new()),
                CameraStatusPayload::default(),
            )
        };
        self.snapshot_tx.send_modify(|s| {
            s.active_camera_id = active_id;
            s.cameras = summaries;
            s.camera_ip = cfg.camera_ip;
            s.boot_shot_id = cfg.boot_shot_id;
            s.config = cfg.clone();
            s.status = active_status;
        });
    }

    fn set_banner(&self, is_error: bool, text: impl Into<String>) {
        let seq = self.banner_seq.fetch_add(1, Ordering::Relaxed);
        let msg = BannerMessage {
            seq,
            is_error,
            text: text.into(),
        };
        self.snapshot_tx.send_modify(|s| s.banner = Some(msg));
    }

    fn broadcast(&self, event: Event) {
        let msg = ServerMessage::new(event);
        let _ = self.events_tx.send(msg);
    }

    fn set_moving(&self, moving: bool, reason: Option<MotionReason>) {
        let changed = {
            let cur = self.snapshot_tx.borrow();
            cur.moving != moving || cur.moving_reason != reason
        };
        if changed {
            self.snapshot_tx.send_modify(|s| {
                s.moving = moving;
                s.moving_reason = reason;
            });
            self.broadcast(Event::Moving { moving, reason });
        }
    }

    fn publish_shots(&self, shots: Vec<Shot>, boot_shot_id: Option<Uuid>) {
        self.snapshot_tx.send_modify(|s| {
            s.shots = shots.clone();
            s.boot_shot_id = boot_shot_id;
        });
        self.broadcast(Event::Shots {
            shots,
            boot_shot_id,
        });
    }

    fn publish_active_shot(&self, id: Option<Uuid>, recall: Option<RecallSummary>) {
        self.snapshot_tx.send_modify(|s| {
            s.active_shot_id = id;
            if recall.is_some() {
                s.last_recall = recall.clone();
            }
        });
        self.broadcast(Event::ActiveShot { id, recall });
    }

    fn publish_status_for(&self, camera_id: Uuid, mutator: impl FnOnce(&mut CameraStatusPayload)) {
        let updated_status = if let Ok(mut map) = self.camera_statuses.lock() {
            let entry = map.entry(camera_id).or_default();
            let before = entry.clone();
            mutator(entry);
            if *entry != before {
                Some(entry.clone())
            } else {
                None
            }
        } else {
            None
        };

        let Some(new_status) = updated_status else {
            return;
        };

        let is_active = self.active_camera_id() == camera_id;
        let summaries = if let Ok(statuses) = self.camera_statuses.lock() {
            let cfg = self.snapshot_tx.borrow().config.clone();
            Some(build_camera_summaries(&cfg, &statuses))
        } else {
            None
        };

        self.snapshot_tx.send_modify(|s| {
            s.ws_clients = self.ws_clients.load(Ordering::Relaxed);
            if let Some(sums) = summaries {
                s.cameras = sums;
            }
            if is_active {
                s.status = new_status.clone();
            }
        });
        if is_active {
            self.broadcast(Event::CameraStatus(Box::new(new_status)));
        }
    }

    fn publish_status(&self, mutator: impl FnOnce(&mut CameraStatusPayload)) {
        let active_id = self.active_camera_id();
        self.publish_status_for(active_id, mutator);
    }

    /// Reconcile `moving` when the `JogSession` deadman watchdog auto-stopped the gimbal.
    async fn reconcile_jog_moving(&self) {
        let is_jog_moving = {
            let guard = self.cameras.lock().await;
            guard.values().any(|c| c.jog.is_moving())
        };
        if !is_jog_moving && self.snapshot_tx.borrow().moving_reason == Some(MotionReason::Jog) {
            self.jog_owner.store(NO_JOG_OWNER, Ordering::Release);
            self.set_jog_owner_camera(None);
            self.set_moving(false, None);
        }
    }

    async fn disconnect_camera_inner(&self, camera_id: Uuid, clear_banner: bool) {
        // Only invalidate global jog ownership when disconnecting the camera that is actually
        // being jogged; background reconnects on other cameras must not swallow active jog stops.
        let affects_active_jog = self.jog_owner_camera() == Some(camera_id);
        if affects_active_jog {
            self.jog_epoch.fetch_add(1, Ordering::AcqRel);
            self.jog_owner.store(NO_JOG_OWNER, Ordering::Release);
            self.set_jog_owner_camera(None);
        }
        let _jog_guard = if affects_active_jog {
            Some(self.jog_serial_lock.lock().await)
        } else {
            None
        };

        let old = self.cameras.lock().await.remove(&camera_id);
        if let Some(active) = old {
            // Stop via the jog worker first, then always issue direct fallback stop if needed.
            let stop_err = active.jog.stop().await.err();
            if let Ok(jog) = Arc::try_unwrap(active.jog) {
                let _ = jog.shutdown().await;
            }
            if stop_err.is_some() {
                let _ = active.controller.stop_motion().await;
            }
        }
        if affects_active_jog && self.active_camera_id() == camera_id {
            self.set_moving(false, None);
        }
        self.publish_status_for(camera_id, |st| {
            st.connected = false;
            st.power_state = PowerState::Unreachable;
            st.camera_name = None;
            st.pan_deg = None;
            st.tilt_deg = None;
            st.zoom = None;
            st.roll_bias = None;
            st.telemetry = None;
            st.image = None;
            st.focus_mode = None;
            st.ai_mode = None;
            st.orientation = None;
        });
        if clear_banner {
            self.set_banner(false, "Disconnected from camera");
        }
    }

    async fn disconnect_camera(
        &self,
        camera_id: Uuid,
        mark_user_disconnected: bool,
        clear_banner: bool,
    ) {
        if mark_user_disconnected {
            self.set_user_disconnected(camera_id, true);
        }
        let _ = self.next_connect_gen(camera_id);
        let _connect_guard = self.connect_lock.lock().await;
        self.disconnect_camera_inner(camera_id, clear_banner).await;
    }

    async fn disconnect_all_cameras(&self) {
        // Hold `connect_lock` after `shutting_down` is set so no in-flight `try_connect`
        // can commit a new camera after we drain the map.
        let _connect_guard = self.connect_lock.lock().await;
        let ids: Vec<Uuid> = self.cameras.lock().await.keys().copied().collect();
        for id in ids {
            let _ = self.next_connect_gen(id);
            self.disconnect_camera_inner(id, false).await;
        }
    }

    async fn try_connect(&self, camera_id: Uuid, ip: IpAddr, announce: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let my_gen = self.next_connect_gen(camera_id);
        let _connect_guard = self.connect_lock.lock().await;

        // Abort if superseded by a newer connect/disconnect or shutdown while waiting for lock.
        if self.shutting_down.load(Ordering::Acquire)
            || self.current_connect_gen(camera_id) != my_gen
        {
            return;
        }

        self.disconnect_camera_inner(camera_id, false).await;

        let http = match HttpClient::new(ip) {
            Ok(h) => h,
            Err(err) => {
                if announce {
                    self.set_banner(true, format!("Camera HTTP init failed: {err}"));
                }
                return;
            }
        };

        let power = http.probe_power_state().await;
        if self.shutting_down.load(Ordering::Acquire)
            || self.current_connect_gen(camera_id) != my_gen
        {
            return;
        }
        match power {
            CorePower::Hibernating => {
                self.publish_status_for(camera_id, |st| {
                    st.connected = false;
                    st.power_state = PowerState::Hibernating;
                });
                if announce {
                    self.set_banner(false, "Camera is hibernating (press Wake to resume)");
                }
                return;
            }
            CorePower::Unreachable => {
                self.publish_status_for(camera_id, |st| {
                    st.connected = false;
                    st.power_state = PowerState::Unreachable;
                });
                if announce {
                    self.set_banner(true, format_unreachable_hint(ip));
                }
                return;
            }
            CorePower::Awake => {}
        }

        let controller = match CameraController::connect(ip).await {
            Ok(c) => Arc::new(c),
            Err(err) => {
                self.publish_status_for(camera_id, |st| {
                    st.connected = false;
                    st.power_state = PowerState::Unreachable;
                });
                if announce {
                    self.set_banner(true, format!("Failed to connect to {ip}: {err}"));
                }
                return;
            }
        };

        let device_name = controller
            .http()
            .device_info()
            .await
            .ok()
            .map(|d| d.device_name);

        if self.shutting_down.load(Ordering::Acquire)
            || self.current_connect_gen(camera_id) != my_gen
        {
            return;
        }

        let mapping = {
            let cfg = self.config.lock().await;
            cfg.camera_by_id(camera_id)
                .map(JogMapping::from_camera_profile)
                .unwrap_or_else(|| JogMapping::from_config(&cfg))
        };
        let jog = Arc::new(controller.jog_session(mapping));
        let watcher = StatusWatcher::spawn(ip);

        // Commit controller + jog + watcher atomically under connect_lock.
        self.cameras.lock().await.insert(
            camera_id,
            ActiveCamera {
                controller,
                jog,
                watcher,
            },
        );

        self.publish_status_for(camera_id, |st| {
            st.connected = true;
            st.power_state = PowerState::Awake;
            st.camera_name = device_name.clone();
        });

        drop(_connect_guard);
        Box::pin(self.poll_camera_by_id(camera_id, true)).await;
        if announce {
            let label = device_name.unwrap_or_else(|| ip.to_string());
            self.set_banner(false, format!("Connected to {label}"));
        }
    }

    async fn poll_camera_once(&self, fetch_image: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if self
            .poll_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        struct PollGuard<'a>(&'a AtomicBool);
        impl Drop for PollGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = PollGuard(&self.poll_in_flight);

        let camera_ids: Vec<Uuid> = self
            .snapshot_tx
            .borrow()
            .config
            .cameras
            .iter()
            .map(|c| c.id)
            .collect();
        let active_id = self.active_camera_id();
        // Poll all configured cameras concurrently so one unreachable camera cannot stall the active one.
        let polls = camera_ids.into_iter().map(|cam_id| {
            let want_image = fetch_image && cam_id == active_id;
            async move {
                Box::pin(self.poll_camera_by_id(cam_id, want_image)).await;
            }
        });
        let _ = join_all(polls).await;
    }

    async fn poll_camera_by_id(&self, camera_id: Uuid, fetch_image: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let gen_before = self.current_connect_gen(camera_id);
        let is_active = self.active_camera_id() == camera_id;
        let configured_ip = self
            .snapshot_tx
            .borrow()
            .config
            .camera_by_id(camera_id)
            .and_then(|c| c.ip);
        let active_parts = {
            let guard = self.cameras.lock().await;
            guard
                .get(&camera_id)
                .map(|c| (Arc::clone(&c.controller), c.watcher.latest()))
        };

        let Some((controller, ws_snap)) = active_parts else {
            if self.is_user_disconnected(camera_id) {
                return;
            }
            if let Some(ip) = configured_ip
                && let Ok(http) = HttpClient::new(ip)
            {
                let power = http.probe_power_state().await;
                // Re-validate generation, profile IP, and manual disconnect flag after the async probe
                // so a stale poll can never reconnect a disconnected, edited, or removed camera.
                let still_valid = !self.shutting_down.load(Ordering::Acquire)
                    && !self.is_user_disconnected(camera_id)
                    && self.current_connect_gen(camera_id) == gen_before
                    && self
                        .snapshot_tx
                        .borrow()
                        .config
                        .camera_by_id(camera_id)
                        .and_then(|c| c.ip)
                        == Some(ip);
                if !still_valid {
                    return;
                }
                if power == CorePower::Awake {
                    self.try_connect(camera_id, ip, false).await;
                } else {
                    let wire_power = power_state_to_wire(power);
                    self.publish_status_for(camera_id, |st| {
                        st.connected = false;
                        st.power_state = wire_power;
                    });
                }
            }
            return;
        };

        let moving_reason = if is_active {
            self.snapshot_tx.borrow().moving_reason
        } else {
            None
        };
        let is_jogging = moving_reason == Some(MotionReason::Jog);
        // Skip full polling during blocking recalls/nudges/wake/sleep, but keep telemetry live during jogs.
        if (moving_reason.is_some() && !is_jogging) || self.is_camera_busy(camera_id) {
            return;
        }

        if !is_jogging {
            let power = controller.http().probe_power_state().await;
            if self.current_connect_gen(camera_id) != gen_before {
                return;
            }
            if power != CorePower::Awake {
                self.disconnect_camera(camera_id, false, false).await;
                self.publish_status_for(camera_id, |st| {
                    st.connected = false;
                    st.power_state = power_state_to_wire(power);
                });
                return;
            }
        }

        let pan_tilt = controller.pan_tilt().await.ok();
        let zoom = controller.zoom().await.ok();
        let roll_bias = if is_jogging {
            None
        } else {
            controller.http().get_roll_bias().await.ok()
        };
        let telemetry = controller
            .http()
            .get_gimbal_telemetry()
            .await
            .ok()
            .map(|t| telemetry_to_wire(&t));
        let needs_image = self
            .camera_statuses
            .lock()
            .ok()
            .and_then(|m| m.get(&camera_id).map(|s| s.image.is_none()))
            .unwrap_or(true);
        let image = if is_active && !is_jogging && (fetch_image || needs_image) {
            controller
                .http()
                .get_image()
                .await
                .ok()
                .map(|img| image_to_wire(&img))
        } else {
            None
        };

        // Guard against publishing stale poll telemetry after a disconnect or camera removal.
        if self.shutting_down.load(Ordering::Acquire)
            || self.current_connect_gen(camera_id) != gen_before
        {
            return;
        }

        self.publish_status_for(camera_id, |st| {
            st.connected = true;
            st.power_state = PowerState::Awake;
            if let Some(pt) = pan_tilt {
                st.pan_deg = Some((pt.pan_deg() * 1000.0).round() / 1000.0);
                st.tilt_deg = Some((pt.tilt_deg() * 1000.0).round() / 1000.0);
            }
            if let Some(z) = zoom {
                st.zoom = Some((z * 1000.0).round() / 1000.0);
            }
            if let Some(rb) = roll_bias {
                st.roll_bias = Some(rb);
            }
            if let Some(t) = telemetry {
                st.telemetry = Some(t);
            }
            if let Some(img) = image {
                st.image = Some(img);
            }
            if let Some(ws) = ws_snap {
                if let Some(fm) = ws.focus_mode {
                    st.focus_mode = Some(fm);
                }
                if let Some(ai) = ws.ai_mode {
                    st.ai_mode = Some(ai);
                }
                if let Some(portrait) = ws.switch_portrait {
                    st.orientation = Some(if portrait {
                        Orientation::Portrait
                    } else {
                        Orientation::Landscape
                    });
                }
                if st.roll_bias.is_none()
                    && let Some(rb) = ws.roll_bias
                {
                    st.roll_bias = Some(rb);
                }
                if st.zoom.is_none()
                    && let Some(z) = ws.zoom_ratio
                {
                    st.zoom = Some(z);
                }
            }
        });
    }

    async fn parts_for_camera(
        &self,
        camera_id: Uuid,
    ) -> std::result::Result<(Arc<CameraController>, Arc<JogSession>), CommandError> {
        let guard = self.cameras.lock().await;
        if let Some(active) = guard.get(&camera_id) {
            return Ok((Arc::clone(&active.controller), Arc::clone(&active.jog)));
        }
        let power = self
            .camera_statuses
            .lock()
            .ok()
            .and_then(|m| m.get(&camera_id).map(|s| s.power_state))
            .unwrap_or(PowerState::Unreachable);
        if power == PowerState::Hibernating {
            Err(CommandError::new(
                ErrorCode::CameraHibernating,
                "camera is hibernating; send wake first",
            ))
        } else {
            Err(CommandError::new(
                ErrorCode::CameraDisconnected,
                "camera is not connected",
            ))
        }
    }

    async fn active_parts(
        &self,
    ) -> std::result::Result<(Arc<CameraController>, Arc<JogSession>), CommandError> {
        self.parts_for_camera(self.active_camera_id()).await
    }

    async fn active_controller(&self) -> std::result::Result<Arc<CameraController>, CommandError> {
        self.active_parts().await.map(|(ctrl, _)| ctrl)
    }

    /// Ensure firmware AI tracking is off on `camera_id` before manual motion; fails closed if
    /// tracking is active or unknown and disabling it fails.
    async fn ensure_ai_tracking_disabled_for(
        &self,
        camera_id: Uuid,
        controller: &CameraController,
    ) -> std::result::Result<(), CommandError> {
        let already_none = self
            .camera_statuses
            .lock()
            .ok()
            .and_then(|m| m.get(&camera_id).and_then(|s| s.ai_mode.clone()))
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("none"));
        if already_none {
            return Ok(());
        }
        controller.set_ai_mode("none").await.map_err(|err| {
            CommandError::new(
                core_error_to_code(&err),
                format!("failed to disable AI tracking before manual motion: {err}"),
            )
        })?;
        self.publish_status_for(camera_id, |st| st.ai_mode = Some("none".to_owned()));
        Ok(())
    }

    async fn ensure_ai_tracking_disabled(
        &self,
        controller: &CameraController,
    ) -> std::result::Result<(), CommandError> {
        self.ensure_ai_tracking_disabled_for(self.active_camera_id(), controller)
            .await
    }

    fn caller_stop_epoch(&self, caller_id: u64) -> u64 {
        self.caller_jog_states
            .lock()
            .ok()
            .and_then(|map| map.get(&caller_id).map(|st| st.stop_epoch))
            .unwrap_or(0)
    }

    /// Capture a caller's current stop epoch and mark one pending jog in flight so pruning
    /// can never evict an entry referenced by a queued task.
    fn begin_pending_jog(&self, caller_id: u64) -> u64 {
        if let Ok(mut map) = self.caller_jog_states.lock() {
            let st = map.entry(caller_id).or_default();
            st.pending_jogs += 1;
            st.stop_epoch
        } else {
            0
        }
    }

    fn finish_pending_jog(&self, caller_id: u64) {
        if let Ok(mut map) = self.caller_jog_states.lock()
            && let Some(st) = map.get_mut(&caller_id)
        {
            st.pending_jogs = st.pending_jogs.saturating_sub(1);
        }
    }

    fn bump_caller_stop_epoch(&self, caller_id: u64) -> u64 {
        if let Ok(mut map) = self.caller_jog_states.lock() {
            let st = map.entry(caller_id).or_default();
            st.stop_epoch = st.stop_epoch.wrapping_add(1);
            let next = st.stop_epoch;
            // Only prune idle transient WS callers with zero pending jogs (WS IDs are never reused).
            if map.len() > 256 {
                map.retain(|&id, entry| {
                    id == UI_CALLER_ID || id == GAMEPAD_CALLER_ID || entry.pending_jogs > 0
                });
            }
            next
        } else {
            0
        }
    }

    /// Stop both the jog worker and the underlying HTTP gimbal control (always trying both).
    async fn stop_all_motion(&self) -> std::result::Result<(), CommandError> {
        // Invalidate any stale jogs immediately before acquiring the jog lock.
        self.jog_epoch.fetch_add(1, Ordering::AcqRel);
        self.jog_owner.store(NO_JOG_OWNER, Ordering::Release);
        let priority_cam = self
            .jog_owner_camera()
            .unwrap_or_else(|| self.active_camera_id());
        self.set_jog_owner_camera(None);
        let _jog_guard = self.jog_serial_lock.lock().await;
        self.stop_active_camera_locked(Some(priority_cam)).await
    }

    /// Stop active jog only if `caller_id` owns a jog started before `stop_epoch`, serialized
    /// under `jog_serial_lock` so neither another caller's jog nor a newer jog from the same
    /// caller can be interrupted.
    async fn stop_jog_if_owner_locked(&self, caller_id: u64, stop_epoch: u64) {
        let _jog_guard = self.jog_serial_lock.lock().await;
        if self.jog_owner.load(Ordering::Acquire) != caller_id {
            return;
        }
        if self.jog_owner_epoch.load(Ordering::Acquire) >= stop_epoch {
            return;
        }
        let priority_cam = self
            .jog_owner_camera()
            .unwrap_or_else(|| self.active_camera_id());
        self.jog_owner.store(NO_JOG_OWNER, Ordering::Release);
        self.set_jog_owner_camera(None);
        let _ = self.stop_active_camera_locked(Some(priority_cam)).await;
    }

    async fn stop_active_camera_locked(
        &self,
        priority_camera: Option<Uuid>,
    ) -> std::result::Result<(), CommandError> {
        let (priority_parts, other_parts) = {
            let guard = self.cameras.lock().await;
            let prio = priority_camera.and_then(|id| {
                guard
                    .get(&id)
                    .map(|c| (Arc::clone(&c.controller), Arc::clone(&c.jog)))
            });
            let others: Vec<(Arc<CameraController>, Arc<JogSession>)> = guard
                .iter()
                .filter(|(id, _)| Some(**id) != priority_camera)
                .map(|(_, c)| (Arc::clone(&c.controller), Arc::clone(&c.jog)))
                .collect();
            (prio, others)
        };

        let stop_one = |(controller, jog): (Arc<CameraController>, Arc<JogSession>)| async move {
            let mut err_out: Option<CommandError> = None;
            if let Err(err) = jog.stop().await {
                err_out = Some(CommandError::new(core_error_to_code(&err), err.to_string()));
            }
            if let Err(err) = controller.stop_motion().await
                && err_out.is_none()
            {
                err_out = Some(CommandError::new(core_error_to_code(&err), err.to_string()));
            }
            err_out
        };

        let mut first_err: Option<CommandError> = None;
        // Stop the active / jogging camera first so an unreachable background camera never delays it.
        if let Some(parts) = priority_parts {
            first_err = stop_one(parts).await;
        }
        if !other_parts.is_empty() {
            for err in join_all(other_parts.into_iter().map(stop_one)).await {
                if first_err.is_none() && err.is_some() {
                    first_err = err;
                }
            }
        }
        if self.snapshot_tx.borrow().moving_reason == Some(MotionReason::Jog) {
            self.set_moving(false, None);
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    async fn execute_protocol(
        &self,
        intake: ProtocolIntake,
        command: Command,
    ) -> std::result::Result<Option<String>, CommandError> {
        command
            .validate()
            .map_err(|e| CommandError::new(e.error_code(), e.to_string()))?;

        if intake.caller_id == GAMEPAD_CALLER_ID
            && !self
                .gamepad_gate
                .allows_command(intake.expected_gamepad_gate, &command)
        {
            return Ok(None);
        }

        match command {
            Command::ListShots => {
                let snap = self.snapshot_tx.borrow().clone();
                self.broadcast(Event::Shots {
                    shots: snap.shots,
                    boot_shot_id: snap.boot_shot_id,
                });
                Ok(None)
            }
            Command::GetStatus => {
                self.poll_camera_once(true).await;
                let snap = self.snapshot_tx.borrow().clone();
                self.broadcast(Event::CameraStatus(Box::new(snap.status)));
                self.broadcast(Event::ActiveShot {
                    id: snap.active_shot_id,
                    recall: None,
                });
                self.broadcast(Event::Moving {
                    moving: snap.moving,
                    reason: snap.moving_reason,
                });
                Ok(None)
            }
            Command::Stop => {
                self.stop_all_motion().await?;
                Ok(Some("Motion stopped".to_owned()))
            }
            Command::SetAxisLock { axis_lock } => {
                self.publish_status(|st| st.axis_lock = axis_lock);
                Ok(None)
            }
            Command::Jog {
                pan,
                tilt,
                axis_lock,
            } => {
                if self.shutting_down.load(Ordering::Acquire) {
                    return Err(CommandError::new(
                        ErrorCode::Busy,
                        "backend is shutting down",
                    ));
                }

                // Zero vector is a stop — always invalidate stale jogs and stop cleanly.
                if pan == 0.0 && tilt == 0.0 {
                    self.stop_all_motion().await?;
                    return Ok(None);
                }

                // Reject continuous jog while a blocking recall/pan-tilt nudge/orientation/wake/sleep
                // is in flight, but allow simultaneous lens zoom and roll-bias adjustments.
                if let Some(reason) = self.snapshot_tx.borrow().moving_reason
                    && !matches!(
                        reason,
                        MotionReason::Jog | MotionReason::Zoom | MotionReason::Roll
                    )
                {
                    return Err(CommandError::new(
                        ErrorCode::Busy,
                        format!("cannot jog while {reason:?} is in progress"),
                    ));
                }

                let jog_is_stale = || {
                    self.shutting_down.load(Ordering::Acquire)
                        || self.jog_epoch.load(Ordering::Acquire) != intake.expected_jog_epoch
                        || self.caller_stop_epoch(intake.caller_id) != intake.expected_caller_epoch
                        || (intake.caller_id == GAMEPAD_CALLER_ID
                            && !self.gamepad_gate.allows_command(
                                intake.expected_gamepad_gate,
                                &Command::Jog {
                                    pan,
                                    tilt,
                                    axis_lock,
                                },
                            ))
                };

                let _jog_guard = self.jog_serial_lock.lock().await;
                if jog_is_stale() {
                    // Superseded by Stop, caller-scoped StopJogIfOwner, focus/disable, Disconnect, or Shutdown.
                    return Ok(None);
                }

                let jog_cam_id = self.active_camera_id();
                if self.is_camera_busy(jog_cam_id) {
                    return Err(CommandError::new(
                        ErrorCode::Busy,
                        "cannot jog while blocking motion is reserved on this camera",
                    ));
                }

                let lock = axis_lock.unwrap_or_else(|| self.snapshot_tx.borrow().status.axis_lock);

                // Defense-in-depth: if this vector maps to zero speed in core's JogMapping and a
                // *different* caller owns the active jog, ignore it rather than stopping their motion.
                let cfg_snapshot = self.config.lock().await.clone();
                let mapped_speeds = cfg_snapshot
                    .camera_by_id(jog_cam_id)
                    .map(JogMapping::from_camera_profile)
                    .unwrap_or_else(|| JogMapping::from_config(&cfg_snapshot))
                    .map_speeds(JogInput { pan, tilt }, axis_lock_from_wire(lock))
                    .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                let current_owner = self.jog_owner.load(Ordering::Acquire);
                if mapped_speeds == (0, 0)
                    && current_owner != NO_JOG_OWNER
                    && current_owner != intake.caller_id
                {
                    return Ok(None);
                }

                let (controller, jog) = self.parts_for_camera(jog_cam_id).await?;
                self.ensure_ai_tracking_disabled_for(jog_cam_id, &controller)
                    .await?;

                // Re-check epochs, busy reservation, and gamepad gate after AI-disable HTTP call so any Stop/blur/recall wins!
                if jog_is_stale() || self.is_camera_busy(jog_cam_id) {
                    return Ok(None);
                }

                jog.update(JogInput { pan, tilt }, axis_lock_from_wire(lock))
                    .await
                    .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;

                if jog.is_moving() {
                    self.jog_owner.store(intake.caller_id, Ordering::Release);
                    self.jog_owner_epoch
                        .store(intake.expected_caller_epoch, Ordering::Release);
                    self.set_jog_owner_camera(Some(jog_cam_id));
                    if self.snapshot_tx.borrow().active_shot_id.is_some() {
                        self.publish_active_shot(None, None);
                    }
                    self.set_moving(true, Some(MotionReason::Jog));
                } else if self.snapshot_tx.borrow().moving_reason == Some(MotionReason::Jog) {
                    self.jog_owner.store(NO_JOG_OWNER, Ordering::Release);
                    self.set_jog_owner_camera(None);
                    self.set_moving(false, None);
                }
                Ok(None)
            }
            Command::RecallShot {
                id,
                speed,
                apply_image_settings,
            } => {
                let shot = {
                    let store = self.store.lock().await;
                    store.get_by_id(id).cloned().ok_or_else(|| {
                        CommandError::new(ErrorCode::ShotNotFound, format!("shot not found: {id}"))
                    })?
                };

                let active_id = self.active_camera_id();
                let cfg_snap = self.config.lock().await.clone();

                // Build list of `(camera_id, single_camera_shot)` targets; treat orphaned/unassigned
                // primary camera IDs as targeting the active camera so migrated shots always recall.
                let mut targets: Vec<(Uuid, nadir_core::Shot)> = Vec::new();
                let primary_cam = shot
                    .camera_id
                    .filter(|cid| cfg_snap.camera_by_id(*cid).is_some())
                    .unwrap_or(active_id);
                targets.push((
                    primary_cam,
                    nadir_core::Shot {
                        linked_poses: Vec::new(),
                        ..shot.clone()
                    },
                ));
                for linked in &shot.linked_poses {
                    if linked.camera_id != primary_cam {
                        targets
                            .push((linked.camera_id, linked.as_shot(shot.id, shot.name.clone())));
                    }
                }

                // Resolve connected controllers + RecallOptions per target camera, guarding against
                // duplicate physical IPs and tracking skipped offline cameras for clear feedback.
                let mut ready: Vec<(Uuid, Arc<CameraController>, nadir_core::Shot, RecallOptions)> =
                    Vec::new();
                let mut seen_ips: HashSet<IpAddr> = HashSet::new();
                let mut skipped_names: Vec<String> = Vec::new();
                for (cam_id, cam_shot) in targets {
                    let maybe_ctrl = self
                        .cameras
                        .lock()
                        .await
                        .get(&cam_id)
                        .map(|c| Arc::clone(&c.controller));
                    if let Some(ctrl) = maybe_ctrl {
                        if !seen_ips.insert(ctrl.ip()) {
                            let label = cfg_snap
                                .camera_by_id(cam_id)
                                .map(|c| c.name.clone())
                                .unwrap_or_else(|| cam_id.to_string());
                            skipped_names.push(format!("{label} (duplicate IP)"));
                            continue;
                        }
                        let mut opts = cfg_snap
                            .camera_by_id(cam_id)
                            .map(RecallOptions::from)
                            .unwrap_or_else(|| RecallOptions::from(&cfg_snap));
                        if let Some(s) = speed {
                            opts.speed = s;
                        }
                        if let Some(apply) = apply_image_settings {
                            opts.apply_image_settings = apply;
                        }
                        ready.push((cam_id, ctrl, cam_shot, opts));
                    } else {
                        let label = cfg_snap
                            .camera_by_id(cam_id)
                            .map(|c| c.name.clone())
                            .unwrap_or_else(|| cam_id.to_string());
                        skipped_names.push(label);
                    }
                }

                if ready.is_empty() {
                    // Preserve exact Hibernating vs Disconnected error for primary camera.
                    let _ = self.parts_for_camera(primary_cam).await?;
                    return Err(CommandError::new(
                        ErrorCode::CameraDisconnected,
                        "no camera targeted by this shot is currently connected",
                    ));
                }

                // Reserve target cameras BEFORE stopping so no jog heartbeat can restart motion
                // between stop, AI preflight, and VISCA move.
                let reserved_ids: Vec<Uuid> = ready.iter().map(|(id, _, _, _)| *id).collect();
                let _busy_guard = self.reserve_busy_cameras(&reserved_ids)?;
                self.stop_all_motion().await?;

                for (cam_id, ctrl, _, _) in &ready {
                    self.ensure_ai_tracking_disabled_for(*cam_id, ctrl).await?;
                }

                self.set_moving(true, Some(MotionReason::Recall));
                let futures = ready
                    .into_iter()
                    .map(|(cam_id, ctrl, cam_shot, opts)| async move {
                        let res = ctrl.recall_shot(&cam_shot, &opts).await;
                        (cam_id, opts.apply_image_settings, res)
                    });
                let results = join_all(futures).await;
                self.set_moving(false, None);
                drop(_busy_guard);

                let mut primary_report = None;
                let mut first_err = None;
                let mut recalled_count = 0usize;
                let mut any_apply_img = false;

                for (cam_id, apply_img, res) in results {
                    any_apply_img |= apply_img;
                    match res {
                        Ok(rep) => {
                            recalled_count += 1;
                            if cam_id == active_id || primary_report.is_none() {
                                primary_report = Some(rep);
                            }
                        }
                        Err(err) => {
                            if first_err.is_none() {
                                first_err = Some(CommandError::new(
                                    core_error_to_code(&err),
                                    err.to_string(),
                                ));
                            }
                        }
                    }
                }

                let Some(report) = primary_report else {
                    return Err(first_err.unwrap_or_else(|| {
                        CommandError::new(ErrorCode::CameraError, "shot recall failed")
                    }));
                };
                let summary = recall_report_to_wire(&report);
                self.publish_active_shot(Some(shot.id), Some(summary.clone()));
                self.poll_camera_once(any_apply_img).await;

                if let Some(err) = first_err {
                    return Err(CommandError::new(
                        err.code,
                        format!(
                            "Recalled {:?} on {recalled_count} camera(s), but another camera failed: {}",
                            shot.name, err.message
                        ),
                    ));
                }

                let arc_note = if summary.arced { ", arced" } else { "" };
                let cam_note = if recalled_count > 1 {
                    format!(" across {recalled_count} cameras")
                } else {
                    String::new()
                };
                let skipped_note = if skipped_names.is_empty() {
                    String::new()
                } else {
                    format!(" [skipped offline: {}]", skipped_names.join(", "))
                };
                Ok(Some(format!(
                    "Recalled {:?}{cam_note} in {:.2}s (pan {:+.1}°, tilt {:+.1}°, {:.2}x, roll {:+.1}°{arc_note}){skipped_note}",
                    shot.name,
                    summary.elapsed_ms as f64 / 1000.0,
                    summary.pan_deg,
                    summary.tilt_deg,
                    summary.zoom,
                    summary.roll_bias
                )))
            }
            Command::SaveShot {
                name,
                include_image_settings,
            } => {
                self.save_shot_impl(name, include_image_settings, false)
                    .await
            }
            Command::UpdateShot {
                id,
                include_image_settings,
            } => {
                let existing = {
                    let store = self.store.lock().await;
                    store.get_by_id(id).cloned().ok_or_else(|| {
                        CommandError::new(ErrorCode::ShotNotFound, format!("shot not found: {id}"))
                    })?
                };
                let active_id = self.active_camera_id();
                let controller = self.active_controller().await?;
                let _ = self.stop_all_motion().await;
                let had_image = existing.exposure.is_some()
                    || existing.white_balance.is_some()
                    || existing.focus.is_some();
                let capture_img = include_image_settings.unwrap_or(had_image);

                let mut captured = controller
                    .capture_shot(existing.name.clone(), capture_img)
                    .await
                    .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;

                let (saved, all_shots) = {
                    let mut store = self.store.lock().await;
                    let latest = store.get_by_id(id).cloned().ok_or_else(|| {
                        CommandError::new(ErrorCode::ShotNotFound, format!("shot not found: {id}"))
                    })?;
                    let updated_shot =
                        if latest.camera_id.is_none() || latest.camera_id == Some(active_id) {
                            captured.id = latest.id;
                            captured.name = latest.name;
                            captured.camera_id = latest.camera_id.or(Some(active_id));
                            captured.roll_encoder_trim = latest.roll_encoder_trim;
                            captured.linked_poses = latest.linked_poses;
                            captured
                        } else {
                            let mut next = latest;
                            let existing_trim = next
                                .linked_poses
                                .iter()
                                .find(|p| p.camera_id == active_id)
                                .and_then(|p| p.roll_encoder_trim);
                            let pose = LinkedCameraPose {
                                camera_id: active_id,
                                pan_deg: captured.pan_deg,
                                tilt_deg: captured.tilt_deg,
                                zoom: captured.zoom,
                                roll_bias: captured.roll_bias,
                                roll_joint_deg: captured.roll_joint_deg,
                                roll_encoder_trim: existing_trim,
                                exposure: captured.exposure,
                                white_balance: captured.white_balance,
                                focus: captured.focus,
                            };
                            if let Some(slot) = next
                                .linked_poses
                                .iter_mut()
                                .find(|p| p.camera_id == active_id)
                            {
                                *slot = pose;
                            } else {
                                next.linked_poses.push(pose);
                            }
                            next
                        };
                    let saved = store
                        .upsert(updated_shot)
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                    let all: Vec<Shot> = store.shots().iter().map(shot_to_wire).collect();
                    (saved, all)
                };
                let boot_id = self.config.lock().await.boot_shot_id;
                self.publish_shots(all_shots, boot_id);
                self.publish_active_shot(Some(saved.id), None);
                Ok(Some(format!(
                    "Updated shot {:?} to current pose",
                    saved.name
                )))
            }
            Command::RenameShot { id, name } => {
                let (renamed, all_shots) = {
                    let mut store = self.store.lock().await;
                    let renamed = store
                        .rename(id, name)
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                    let all: Vec<Shot> = store.shots().iter().map(shot_to_wire).collect();
                    (renamed, all)
                };
                let boot_id = self.config.lock().await.boot_shot_id;
                self.publish_shots(all_shots, boot_id);
                Ok(Some(format!("Renamed shot to {:?}", renamed.name)))
            }
            Command::DeleteShot { id } => {
                let (removed, all_shots) = {
                    let mut store = self.store.lock().await;
                    let removed = store
                        .delete(id)
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                    let all: Vec<Shot> = store.shots().iter().map(shot_to_wire).collect();
                    (removed, all)
                };
                let boot_id = {
                    let mut cfg = self.config.lock().await;
                    let mut changed = false;
                    for cam in &mut cfg.cameras {
                        if cam.boot_shot_id == Some(id) {
                            cam.boot_shot_id = None;
                            changed = true;
                        }
                    }
                    if cfg.boot_shot_id == Some(id) {
                        cfg.boot_shot_id = None;
                        changed = true;
                    }
                    if changed {
                        cfg.sync_legacy_fields_from_active();
                        if let Err(err) = cfg.save(&self.config_path) {
                            tracing::warn!(
                                "failed to persist cleared boot_shot_id after delete: {err}"
                            );
                            self.set_banner(
                                true,
                                format!("Deleted shot, but failed to update config: {err}"),
                            );
                        }
                        self.sync_config_to_snapshot(&cfg);
                    }
                    cfg.boot_shot_id
                };
                self.publish_shots(all_shots, boot_id);
                if self.snapshot_tx.borrow().active_shot_id == Some(id) {
                    self.publish_active_shot(None, None);
                }
                Ok(Some(format!("Deleted shot {:?}", removed.name)))
            }
            Command::ReorderShots { ids } => {
                let all_shots = {
                    let mut store = self.store.lock().await;
                    store
                        .reorder(&ids)
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                    store.shots().iter().map(shot_to_wire).collect()
                };
                let boot_id = self.config.lock().await.boot_shot_id;
                self.publish_shots(all_shots, boot_id);
                Ok(None)
            }
            Command::SetBootShot { id } => {
                if let Some(shot_id) = id {
                    let store = self.store.lock().await;
                    if store.get_by_id(shot_id).is_none() {
                        return Err(CommandError::new(
                            ErrorCode::ShotNotFound,
                            format!("shot not found: {shot_id}"),
                        ));
                    }
                }
                let shots = {
                    let store = self.store.lock().await;
                    store.shots().iter().map(shot_to_wire).collect()
                };
                {
                    let mut cfg = self.config.lock().await;
                    if let Some(cam) = cfg.active_camera_mut() {
                        cam.boot_shot_id = id;
                    }
                    cfg.sync_legacy_fields_from_active();
                    cfg.save(&self.config_path)
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                    self.sync_config_to_snapshot(&cfg);
                }
                self.publish_shots(shots, id);
                Ok(Some(if id.is_some() {
                    "Updated post-wake boot shot".to_owned()
                } else {
                    "Cleared post-wake boot shot".to_owned()
                }))
            }
            Command::SetBootHome { slot, name } => {
                let controller = self.active_controller().await?;
                let _ = self.stop_all_motion().await;
                controller
                    .set_current_as_boot_home(slot, name.trim())
                    .await
                    .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                Ok(Some(format!(
                    "Saved current pose as Boot Initial State (hardware slot {slot})"
                )))
            }
            Command::Nudge { axis, delta, speed } => {
                let controller = self.active_controller().await?;
                let is_pan_tilt = matches!(axis, NudgeAxis::Pan | NudgeAxis::Tilt);
                if is_pan_tilt {
                    let _ = self.stop_all_motion().await;
                    self.ensure_ai_tracking_disabled(&controller).await?;
                }
                let default_speed = self.config.lock().await.default_speed;

                // Zoom and roll adjustments can run alongside an active pan/tilt jog without
                // clobbering `MotionReason::Jog` (which would reject jog heartbeats as Busy).
                let nudge_reason = match axis {
                    NudgeAxis::Pan | NudgeAxis::Tilt => MotionReason::Nudge,
                    NudgeAxis::Zoom => MotionReason::Zoom,
                    NudgeAxis::Roll => MotionReason::Roll,
                };
                let set_nudge_reason = is_pan_tilt
                    || self.snapshot_tx.borrow().moving_reason != Some(MotionReason::Jog);
                if set_nudge_reason {
                    self.set_moving(true, Some(nudge_reason));
                }
                let res: nadir_core::Result<()> =
                    match axis {
                        NudgeAxis::Pan => controller
                            .nudge_pan(delta, speed.unwrap_or(default_speed))
                            .await
                            .map(|_| ()),
                        NudgeAxis::Tilt => controller
                            .nudge_tilt(delta, speed.unwrap_or(default_speed))
                            .await
                            .map(|_| ()),
                        NudgeAxis::Roll => controller.nudge_roll_bias(delta).await.map(|r| {
                            self.publish_status(|st| st.roll_bias = Some(r));
                        }),
                        NudgeAxis::Zoom => controller
                            .nudge_zoom(delta, speed.unwrap_or(5))
                            .await
                            .map(|z| {
                                self.publish_status(|st| st.zoom = Some(z));
                            }),
                    };
                if set_nudge_reason && self.snapshot_tx.borrow().moving_reason == Some(nudge_reason)
                {
                    self.set_moving(false, None);
                }
                res.map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;

                if self.snapshot_tx.borrow().active_shot_id.is_some() {
                    self.publish_active_shot(None, None);
                }
                if axis != NudgeAxis::Zoom {
                    self.poll_camera_once(false).await;
                }
                Ok(None)
            }
            Command::SetPanTilt {
                pan_deg,
                tilt_deg,
                speed,
            } => {
                // Pin target camera ID once so a concurrent camera switch never mixes AI state,
                // singularity-arc config, or readback status across two different cameras.
                let target_cam_id = self.active_camera_id();
                let (controller, _) = self.parts_for_camera(target_cam_id).await?;
                let _busy_guard = self.reserve_busy_cameras(&[target_cam_id])?;
                self.stop_all_motion().await?;
                self.ensure_ai_tracking_disabled_for(target_cam_id, &controller)
                    .await?;
                let (default_speed, singularity_arc) = {
                    let cfg = self.config.lock().await;
                    cfg.camera_by_id(target_cam_id)
                        .map(|c| (c.default_speed, c.singularity_arc_enabled))
                        .unwrap_or((cfg.default_speed, cfg.singularity_arc_enabled))
                };
                self.set_moving(true, Some(MotionReason::Nudge));
                let res = controller
                    .set_pan_tilt(
                        pan_deg,
                        tilt_deg,
                        speed.unwrap_or(default_speed),
                        singularity_arc,
                    )
                    .await;
                if self.snapshot_tx.borrow().moving_reason == Some(MotionReason::Nudge) {
                    self.set_moving(false, None);
                }
                let settled =
                    res.map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                if self.snapshot_tx.borrow().active_shot_id.is_some() {
                    self.publish_active_shot(None, None);
                }
                self.publish_status_for(target_cam_id, |st| {
                    st.pan_deg = Some((settled.pan_deg() * 1000.0).round() / 1000.0);
                    st.tilt_deg = Some((settled.tilt_deg() * 1000.0).round() / 1000.0);
                });
                Ok(None)
            }
            Command::SetZoom { ratio, speed } => {
                let controller = self.active_controller().await?;
                let set_zoom_reason =
                    self.snapshot_tx.borrow().moving_reason != Some(MotionReason::Jog);
                if set_zoom_reason {
                    self.set_moving(true, Some(MotionReason::Zoom));
                }
                let res = match speed {
                    Some(spd) => controller.set_zoom_with_speed(ratio, spd).await,
                    None => controller.set_zoom(ratio).await,
                };
                if set_zoom_reason
                    && self.snapshot_tx.borrow().moving_reason == Some(MotionReason::Zoom)
                {
                    self.set_moving(false, None);
                }
                let final_zoom =
                    res.map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                self.publish_status(|st| st.zoom = Some(final_zoom));
                Ok(None)
            }
            Command::SetRoll { angle } => {
                let controller = self.active_controller().await?;
                let set_roll_reason =
                    self.snapshot_tx.borrow().moving_reason != Some(MotionReason::Jog);
                if set_roll_reason {
                    self.set_moving(true, Some(MotionReason::Roll));
                }
                let res = controller.set_roll_bias(angle).await;
                if set_roll_reason
                    && self.snapshot_tx.borrow().moving_reason == Some(MotionReason::Roll)
                {
                    self.set_moving(false, None);
                }
                let final_roll =
                    res.map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                self.publish_status(|st| st.roll_bias = Some(final_roll));
                Ok(None)
            }
            Command::SetImage {
                exposure,
                white_balance,
                focus,
                picture,
                mirror,
                anti_flicker,
                hdr,
            } => {
                let controller = self.active_controller().await?;
                let http = controller.http();
                if let Some(exp) = exposure {
                    http.set_exposure(&exposure_from_wire(&exp))
                        .await
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                }
                if let Some(wb) = white_balance {
                    http.set_white_balance(&white_balance_from_wire(&wb))
                        .await
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                }
                if let Some(f) = focus {
                    http.set_focus(&focus_from_wire(&f))
                        .await
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                }
                if let Some(pic) = picture {
                    http.set_screen(&picture_from_wire(&pic))
                        .await
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                }
                if let Some(m) = mirror {
                    http.set_mirror(m)
                        .await
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                }
                if let Some(af) = anti_flicker {
                    http.set_anti_flicker(anti_flicker_to_firmware_str(af))
                        .await
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                }
                if let Some(enable) = hdr {
                    http.set_hdr(enable)
                        .await
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                }
                self.poll_camera_once(true).await;
                Ok(Some("Applied image settings".to_owned()))
            }
            Command::SetOrientation { orientation } => {
                let controller = self.active_controller().await?;
                let _ = self.stop_all_motion().await;
                let portrait = orientation == Orientation::Portrait;
                self.set_moving(true, Some(MotionReason::Orientation));
                let res = controller.set_portrait(portrait).await;
                self.set_moving(false, None);
                res.map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                self.publish_status(|st| st.orientation = Some(orientation));
                Ok(Some(format!(
                    "Switched orientation to {}",
                    if portrait { "portrait" } else { "landscape" }
                )))
            }
            Command::SetAiMode { mode } => {
                let controller = self.active_controller().await?;
                let trimmed = mode.trim().to_owned();
                controller
                    .set_ai_mode(&trimmed)
                    .await
                    .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                self.publish_status(|st| st.ai_mode = Some(trimmed.clone()));
                Ok(Some(format!("Set AI tracking mode to {trimmed:?}")))
            }
            Command::Sleep => {
                let active_id = self.active_camera_id();
                let controller = self.active_controller().await?;
                let _ = self.stop_all_motion().await;
                self.set_moving(true, Some(MotionReason::Sleep));
                let res = controller.sleep().await;
                self.set_moving(false, None);
                res.map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                self.disconnect_camera(active_id, false, false).await;
                self.publish_status_for(active_id, |st| {
                    st.connected = false;
                    st.power_state = PowerState::Hibernating;
                });
                Ok(Some("Camera entered Ethernet soft-hibernate".to_owned()))
            }
            Command::Wake {
                wait_for_unstow,
                recall_boot_shot,
            } => {
                let active_id = self.active_camera_id();
                self.set_user_disconnected(active_id, false);
                let ip = self
                    .config
                    .lock()
                    .await
                    .camera_by_id(active_id)
                    .and_then(|c| c.ip)
                    .ok_or_else(|| {
                        CommandError::new(
                            ErrorCode::CameraDisconnected,
                            "no camera IP configured; enter camera IP first",
                        )
                    })?;
                let http = HttpClient::new(ip)
                    .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;

                self.set_moving(true, Some(MotionReason::Wake));
                let wake_res = wake_camera(&http, wait_for_unstow).await;
                self.set_moving(false, None);
                wake_res.map_err(|e| {
                    CommandError::new(core_error_to_code(&e), format_wake_error(ip, &e))
                })?;

                self.try_connect(active_id, ip, false).await;

                // Copy boot_shot_id and drop config lock *before* awaiting RecallShot (avoids deadlock).
                let boot_id = self
                    .config
                    .lock()
                    .await
                    .camera_by_id(active_id)
                    .and_then(|c| c.boot_shot_id);
                if recall_boot_shot && let Some(shot_id) = boot_id {
                    let recall_intake = ProtocolIntake {
                        caller_id: intake.caller_id,
                        expected_jog_epoch: self.jog_epoch.load(Ordering::Acquire),
                        expected_caller_epoch: self.caller_stop_epoch(intake.caller_id),
                        expected_gamepad_gate: intake.expected_gamepad_gate,
                    };
                    let _ = Box::pin(self.execute_protocol(
                        recall_intake,
                        Command::RecallShot {
                            id: shot_id,
                            speed: None,
                            apply_image_settings: None,
                        },
                    ))
                    .await?;
                    return Ok(Some("Camera awake and boot shot recalled".to_owned()));
                }
                Ok(Some("Camera is awake and ready".to_owned()))
            }
        }
    }

    async fn save_shot_impl(
        &self,
        name: String,
        include_image_settings: bool,
        link_all_connected: bool,
    ) -> std::result::Result<Option<String>, CommandError> {
        let active_id = self.active_camera_id();
        let controller = self.active_controller().await?;
        let _ = self.stop_all_motion().await;
        let mut captured = controller
            .capture_shot(name.trim(), include_image_settings)
            .await
            .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
        captured.camera_id = Some(active_id);

        let mut failed_captures: Vec<String> = Vec::new();
        if link_all_connected {
            let cfg_snap = self.config.lock().await.clone();
            let other_cameras: Vec<(Uuid, Arc<CameraController>)> = {
                let guard = self.cameras.lock().await;
                guard
                    .iter()
                    .filter(|(id, _)| **id != active_id)
                    .map(|(id, cam)| (*id, Arc::clone(&cam.controller)))
                    .collect()
            };
            let captures = join_all(other_cameras.into_iter().map(|(cam_id, ctrl)| async move {
                (
                    cam_id,
                    ctrl.capture_shot("linked", include_image_settings).await,
                )
            }))
            .await;
            for (cam_id, res) in captures {
                match res {
                    Ok(other_shot) => {
                        captured.linked_poses.push(LinkedCameraPose {
                            camera_id: cam_id,
                            pan_deg: other_shot.pan_deg,
                            tilt_deg: other_shot.tilt_deg,
                            zoom: other_shot.zoom,
                            roll_bias: other_shot.roll_bias,
                            roll_joint_deg: other_shot.roll_joint_deg,
                            roll_encoder_trim: None,
                            exposure: other_shot.exposure,
                            white_balance: other_shot.white_balance,
                            focus: other_shot.focus,
                        });
                    }
                    Err(_) => {
                        let label = cfg_snap
                            .camera_by_id(cam_id)
                            .map(|c| c.name.clone())
                            .unwrap_or_else(|| cam_id.to_string());
                        failed_captures.push(label);
                    }
                }
            }
        }

        let linked_total = captured.linked_poses.len() + 1;
        let (saved, all_shots) = {
            let mut store = self.store.lock().await;
            // Preserve per-shot and per-linked-pose roll_encoder_trim overrides when saving over
            // an existing shot with the same name and camera ownership.
            if let Some(prev) = store.shots().iter().find(|s| {
                s.name.eq_ignore_ascii_case(&captured.name)
                    && (s.camera_id == captured.camera_id || s.camera_id.is_none())
            }) {
                captured.roll_encoder_trim = prev.roll_encoder_trim;
                for pose in &mut captured.linked_poses {
                    if let Some(prev_pose) = prev
                        .linked_poses
                        .iter()
                        .find(|p| p.camera_id == pose.camera_id)
                    {
                        pose.roll_encoder_trim = prev_pose.roll_encoder_trim;
                    }
                }
            }
            let saved = store
                .upsert(captured)
                .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
            let all: Vec<Shot> = store.shots().iter().map(shot_to_wire).collect();
            (saved, all)
        };
        let boot_id = self.config.lock().await.boot_shot_id;
        self.publish_shots(all_shots, boot_id);
        self.publish_active_shot(Some(saved.id), None);
        let warn_note = if failed_captures.is_empty() {
            String::new()
        } else {
            format!(" [failed to capture: {}]", failed_captures.join(", "))
        };
        if linked_total > 1 {
            Ok(Some(format!(
                "Saved linked shot {:?} ({linked_total} cameras){warn_note}",
                saved.name
            )))
        } else {
            Ok(Some(format!("Saved shot {:?}{warn_note}", saved.name)))
        }
    }

    async fn link_active_camera_to_shot(
        &self,
        shot_id: Uuid,
        include_image_settings: bool,
    ) -> std::result::Result<String, CommandError> {
        let existing = {
            let store = self.store.lock().await;
            store.get_by_id(shot_id).cloned().ok_or_else(|| {
                CommandError::new(
                    ErrorCode::ShotNotFound,
                    format!("shot not found: {shot_id}"),
                )
            })?
        };
        let active_id = self.active_camera_id();
        let controller = self.active_controller().await?;
        let _ = self.stop_all_motion().await;
        let captured = controller
            .capture_shot(existing.name.clone(), include_image_settings)
            .await
            .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;

        let first_cam = self
            .config
            .lock()
            .await
            .cameras
            .first()
            .map(|c| c.id)
            .unwrap_or(active_id);

        let (saved, all_shots) = {
            let mut store = self.store.lock().await;
            let mut latest = store.get_by_id(shot_id).cloned().ok_or_else(|| {
                CommandError::new(
                    ErrorCode::ShotNotFound,
                    format!("shot not found: {shot_id}"),
                )
            })?;

            // If linking another camera to a legacy unassigned shot (`camera_id: None`), preserve the
            // original pose under the first configured camera rather than overwriting it.
            if latest.camera_id.is_none() {
                latest.camera_id = Some(first_cam);
            }

            if latest.camera_id == Some(active_id) {
                latest.pan_deg = captured.pan_deg;
                latest.tilt_deg = captured.tilt_deg;
                latest.zoom = captured.zoom;
                latest.roll_bias = captured.roll_bias;
                latest.roll_joint_deg = captured.roll_joint_deg;
                if include_image_settings {
                    latest.exposure = captured.exposure;
                    latest.white_balance = captured.white_balance;
                    latest.focus = captured.focus;
                }
            } else {
                let existing_trim = latest
                    .linked_poses
                    .iter()
                    .find(|p| p.camera_id == active_id)
                    .and_then(|p| p.roll_encoder_trim);
                let pose = LinkedCameraPose {
                    camera_id: active_id,
                    pan_deg: captured.pan_deg,
                    tilt_deg: captured.tilt_deg,
                    zoom: captured.zoom,
                    roll_bias: captured.roll_bias,
                    roll_joint_deg: captured.roll_joint_deg,
                    roll_encoder_trim: existing_trim,
                    exposure: captured.exposure,
                    white_balance: captured.white_balance,
                    focus: captured.focus,
                };
                if let Some(slot) = latest
                    .linked_poses
                    .iter_mut()
                    .find(|p| p.camera_id == active_id)
                {
                    *slot = pose;
                } else {
                    latest.linked_poses.push(pose);
                }
            }

            let saved = store
                .upsert(latest)
                .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
            let all: Vec<Shot> = store.shots().iter().map(shot_to_wire).collect();
            (saved, all)
        };
        let boot_id = self.config.lock().await.boot_shot_id;
        self.publish_shots(all_shots, boot_id);
        Ok(format!(
            "Linked current camera to shot {:?} ({} camera(s))",
            saved.name,
            saved.linked_poses.len() + 1
        ))
    }

    async fn set_shot_roll_encoder_trim(
        &self,
        shot_id: Uuid,
        camera_id: Uuid,
        roll_encoder_trim: Option<bool>,
    ) -> std::result::Result<String, CommandError> {
        let (saved, all_shots) = {
            let mut store = self.store.lock().await;
            let mut latest = store.get_by_id(shot_id).cloned().ok_or_else(|| {
                CommandError::new(
                    ErrorCode::ShotNotFound,
                    format!("shot not found: {shot_id}"),
                )
            })?;

            if latest.camera_id.is_none() || latest.camera_id == Some(camera_id) {
                latest.roll_encoder_trim = roll_encoder_trim;
            } else if let Some(pose) = latest
                .linked_poses
                .iter_mut()
                .find(|p| p.camera_id == camera_id)
            {
                pose.roll_encoder_trim = roll_encoder_trim;
            } else {
                return Err(CommandError::new(
                    ErrorCode::InvalidParameter,
                    format!("shot {:?} does not target the active camera", latest.name),
                ));
            }

            let saved = store
                .upsert(latest)
                .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
            let all: Vec<Shot> = store.shots().iter().map(shot_to_wire).collect();
            (saved, all)
        };
        let boot_id = self.config.lock().await.boot_shot_id;
        self.publish_shots(all_shots, boot_id);

        let mode_label = match roll_encoder_trim {
            None => "Auto (camera default)",
            Some(false) => "Exact roll (no encoder trim)",
            Some(true) => "Encoder trim (lock motor angle)",
        };
        Ok(format!("Shot {:?} roll mode: {mode_label}", saved.name))
    }

    async fn unlink_camera_from_shot(
        &self,
        shot_id: Uuid,
        camera_id: Uuid,
    ) -> std::result::Result<String, CommandError> {
        let mut existing = {
            let store = self.store.lock().await;
            store.get_by_id(shot_id).cloned().ok_or_else(|| {
                CommandError::new(
                    ErrorCode::ShotNotFound,
                    format!("shot not found: {shot_id}"),
                )
            })?
        };
        let before = existing.linked_poses.len();
        existing.linked_poses.retain(|p| p.camera_id != camera_id);
        if existing.linked_poses.len() == before {
            return Err(CommandError::new(
                ErrorCode::InvalidParameter,
                "camera is not linked as a secondary pose on this shot",
            ));
        }
        let (saved, all_shots) = {
            let mut store = self.store.lock().await;
            let saved = store
                .upsert(existing)
                .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
            let all: Vec<Shot> = store.shots().iter().map(shot_to_wire).collect();
            (saved, all)
        };
        let boot_id = self.config.lock().await.boot_shot_id;
        self.publish_shots(all_shots, boot_id);
        Ok(format!("Unlinked camera from shot {:?}", saved.name))
    }

    async fn select_camera(&self, id: Uuid) {
        let _ = self.stop_all_motion().await;
        let updated_status = {
            let mut cfg = self.config.lock().await;
            if cfg.camera_by_id(id).is_none() {
                self.set_banner(true, format!("Camera {id} not found"));
                return;
            }
            cfg.active_camera_id = Some(id);
            cfg.sync_legacy_fields_from_active();
            if let Err(err) = cfg.save(&self.config_path) {
                tracing::warn!("failed to persist active_camera_id: {err}");
            }
            self.sync_config_to_snapshot(&cfg);
            self.camera_statuses
                .lock()
                .ok()
                .and_then(|m| m.get(&id).cloned())
                .unwrap_or_default()
        };
        self.broadcast(Event::CameraStatus(Box::new(updated_status)));
        let shots = self.snapshot_tx.borrow().shots.clone();
        let boot_id = self.snapshot_tx.borrow().boot_shot_id;
        self.broadcast(Event::Shots {
            shots,
            boot_shot_id: boot_id,
        });
    }

    async fn add_camera(&self, name: String, ip: Option<IpAddr>) {
        // Stop any active jog on the previous camera before switching selection.
        let _ = self.stop_all_motion().await;
        let trimmed = name.trim();
        let (id, label) = {
            let mut cfg = self.config.lock().await;
            if let Some(target_ip) = ip
                && let Some(dup) = cfg.cameras.iter().find(|c| c.ip == Some(target_ip))
            {
                self.set_banner(
                    true,
                    format!(
                        "IP {target_ip} is already assigned to camera {:?}",
                        dup.name
                    ),
                );
                return;
            }
            let label = if trimmed.is_empty() {
                format!("Camera {}", cfg.cameras.len() + 1)
            } else {
                trimmed.to_owned()
            };
            let profile = CameraProfile::new(label.clone(), ip);
            let id = profile.id;
            cfg.cameras.push(profile);
            cfg.active_camera_id = Some(id);
            cfg.sync_legacy_fields_from_active();
            if let Err(err) = cfg.save(&self.config_path) {
                self.set_banner(true, format!("Failed to save config: {err}"));
            }
            if let Ok(mut statuses) = self.camera_statuses.lock() {
                statuses.insert(id, CameraStatusPayload::default());
            }
            self.sync_config_to_snapshot(&cfg);
            (id, label)
        };
        self.set_banner(false, format!("Added camera {label:?}"));
        if let Some(ip) = ip {
            self.try_connect(id, ip, true).await;
        }
    }

    async fn update_camera(&self, id: Uuid, name: String, ip: Option<IpAddr>) {
        let (ip_changed, next_ip) = {
            let mut cfg = self.config.lock().await;
            if let Some(target_ip) = ip
                && let Some(dup) = cfg
                    .cameras
                    .iter()
                    .find(|c| c.id != id && c.ip == Some(target_ip))
            {
                self.set_banner(
                    true,
                    format!(
                        "IP {target_ip} is already assigned to camera {:?}",
                        dup.name
                    ),
                );
                return;
            }
            let Some(cam) = cfg.camera_by_id_mut(id) else {
                self.set_banner(true, format!("Camera {id} not found"));
                return;
            };
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                cam.name = trimmed.to_owned();
            }
            let ip_changed = cam.ip != ip;
            cam.ip = ip;
            cfg.sync_legacy_fields_from_active();
            if let Err(err) = cfg.save(&self.config_path) {
                self.set_banner(true, format!("Failed to save config: {err}"));
            }
            self.sync_config_to_snapshot(&cfg);
            (ip_changed, ip)
        };
        if ip_changed {
            self.set_user_disconnected(id, false);
            if let Some(ip) = next_ip {
                self.try_connect(id, ip, true).await;
            } else {
                self.disconnect_camera(id, false, false).await;
            }
        }
    }

    async fn remove_camera(&self, id: Uuid) {
        let can_remove = {
            let cfg = self.config.lock().await;
            cfg.cameras.len() > 1 && cfg.camera_by_id(id).is_some()
        };
        if !can_remove {
            self.set_banner(true, "Cannot remove the only configured camera");
            return;
        }
        self.disconnect_camera(id, false, false).await;
        self.set_user_disconnected(id, false);
        let removed_name = {
            let mut cfg = self.config.lock().await;
            let name = cfg
                .camera_by_id(id)
                .map(|c| c.name.clone())
                .unwrap_or_default();
            cfg.cameras.retain(|c| c.id != id);
            if cfg.active_camera_id == Some(id) {
                cfg.active_camera_id = cfg.cameras.first().map(|c| c.id);
            }
            cfg.sync_legacy_fields_from_active();
            if let Ok(mut statuses) = self.camera_statuses.lock() {
                statuses.remove(&id);
            }
            if let Err(err) = cfg.save(&self.config_path) {
                self.set_banner(true, format!("Failed to save config: {err}"));
            }
            self.sync_config_to_snapshot(&cfg);
            name
        };
        self.set_banner(false, format!("Removed camera {removed_name:?}"));
    }
}

fn format_unreachable_hint(ip: IpAddr) -> String {
    #[cfg(target_os = "macos")]
    {
        format!(
            "Camera at {ip} is unreachable — check camera power and macOS System Settings > Privacy & Security > Local Network"
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        format!("Camera at {ip} is unreachable")
    }
}

fn format_wake_error(ip: IpAddr, err: &nadir_core::Error) -> String {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    let looks_like_network_block = lower.contains("no route to host")
        || lower.contains("permission denied")
        || lower.contains("operation not permitted")
        || lower.contains("error sending request")
        || lower.contains("connection refused")
        || lower.contains("timed out");
    if looks_like_network_block {
        #[cfg(target_os = "macos")]
        {
            return format!(
                "Cannot reach camera at {ip} to wake it — if Local Network access hasn't been granted, enable Nadir in macOS System Settings > Privacy & Security > Local Network (and verify the camera is powered/connected)"
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            return format!(
                "Cannot reach camera at {ip} to wake it — check network connectivity and camera power ({msg})"
            );
        }
    }
    msg
}

async fn run_backend_loop(
    engine: Arc<BackendEngine>,
    handle: BackendHandle,
    bound: BoundWsServer,
    mut req_rx: mpsc::UnboundedReceiver<BackendRequest>,
) {
    let (ws_shutdown_tx, ws_shutdown_rx) = watch::channel(false);
    let ws_task = tokio::spawn(server::serve(bound, handle, ws_shutdown_rx));

    // Kick off initial connections for all configured cameras that have an IP.
    let initial_connects: Vec<(Uuid, IpAddr)> = {
        let cfg = engine.config.lock().await;
        cfg.cameras
            .iter()
            .filter_map(|c| c.ip.map(|ip| (c.id, ip)))
            .collect()
    };
    let active_on_start = engine.active_camera_id();
    for (cam_id, ip) in initial_connects {
        let eng = Arc::clone(&engine);
        let announce = cam_id == active_on_start;
        tokio::spawn(async move {
            eng.try_connect(cam_id, ip, announce).await;
        });
    }

    let mut poll_interval = tokio::time::interval(Duration::from_secs(1));
    poll_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Independent fast tick to reconcile JogSession deadman expiration even while moving == true.
    let mut jog_reconcile_interval = tokio::time::interval(Duration::from_millis(250));
    jog_reconcile_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            maybe_req = req_rx.recv() => {
                let Some(req) = maybe_req else {
                    break;
                };
                match req {
                    BackendRequest::Shutdown { reply } => {
                        engine.shutting_down.store(true, Ordering::Release);
                        engine.jog_epoch.fetch_add(1, Ordering::AcqRel);
                        let _ = ws_shutdown_tx.send(true);
                        engine.disconnect_all_cameras().await;
                        let _ = ws_task.await;
                        let _ = reply.send(());
                        return;
                    }
                    BackendRequest::ClearBanner => {
                        engine.snapshot_tx.send_modify(|s| s.banner = None);
                    }
                    BackendRequest::StopJogIfOwner { caller_id } => {
                        let stop_epoch = engine.bump_caller_stop_epoch(caller_id);
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            eng.stop_jog_if_owner_locked(caller_id, stop_epoch).await;
                        });
                    }
                    BackendRequest::GamepadRollStep {
                        gate_epoch,
                        delta,
                        reply,
                    } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            if !eng.gamepad_gate.is_input_active()
                                || eng.gamepad_gate.gate_epoch() != gate_epoch
                            {
                                let _ = reply.send(Ok(()));
                                return;
                            }
                            let res = match eng.active_controller().await {
                                Ok(controller) => controller
                                    .nudge_roll_bias_fast(delta)
                                    .await
                                    .map(|r| {
                                        eng.publish_status(|st| st.roll_bias = Some(r));
                                    })
                                    .map_err(|e| {
                                        CommandError::new(core_error_to_code(&e), e.to_string())
                                    }),
                                Err(err) => Err(err),
                            };
                            let _ = reply.send(res);
                        });
                    }
                    BackendRequest::ConnectCamera { ip } => {
                        let active_id = engine.active_camera_id();
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            {
                                let mut cfg = eng.config.lock().await;
                                if let Some(dup) = cfg
                                    .cameras
                                    .iter()
                                    .find(|c| c.id != active_id && c.ip == Some(ip))
                                {
                                    eng.set_banner(
                                        true,
                                        format!(
                                            "IP {ip} is already assigned to camera {:?}",
                                            dup.name
                                        ),
                                    );
                                    return;
                                }
                                if let Some(cam) = cfg.camera_by_id_mut(active_id) {
                                    cam.ip = Some(ip);
                                }
                                cfg.sync_legacy_fields_from_active();
                                if let Err(err) = cfg.save(&eng.config_path) {
                                    tracing::warn!("failed to save camera_ip to config: {err}");
                                }
                                eng.sync_config_to_snapshot(&cfg);
                            }
                            eng.set_user_disconnected(active_id, false);
                            eng.try_connect(active_id, ip, true).await;
                        });
                    }
                    BackendRequest::DisconnectCamera => {
                        let active_id = engine.active_camera_id();
                        engine.jog_epoch.fetch_add(1, Ordering::AcqRel);
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            eng.disconnect_camera(active_id, true, true).await;
                        });
                    }
                    BackendRequest::SelectCamera { id } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            eng.select_camera(id).await;
                        });
                    }
                    BackendRequest::AddCamera { name, ip } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            eng.add_camera(name, ip).await;
                        });
                    }
                    BackendRequest::UpdateCamera { id, name, ip } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            eng.update_camera(id, name, ip).await;
                        });
                    }
                    BackendRequest::RemoveCamera { id } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            eng.remove_camera(id).await;
                        });
                    }
                    BackendRequest::SaveLinkedShot {
                        name,
                        include_image_settings,
                        link_all_connected,
                    } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            match eng
                                .save_shot_impl(name, include_image_settings, link_all_connected)
                                .await
                            {
                                Ok(Some(msg)) => eng.set_banner(false, msg),
                                Ok(None) => {}
                                Err(err) => eng.set_banner(true, err.message),
                            }
                        });
                    }
                    BackendRequest::LinkActiveCameraToShot {
                        shot_id,
                        include_image_settings,
                    } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            match eng
                                .link_active_camera_to_shot(shot_id, include_image_settings)
                                .await
                            {
                                Ok(msg) => eng.set_banner(false, msg),
                                Err(err) => eng.set_banner(true, err.message),
                            }
                        });
                    }
                    BackendRequest::UnlinkCameraFromShot { shot_id, camera_id } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            match eng.unlink_camera_from_shot(shot_id, camera_id).await {
                                Ok(msg) => eng.set_banner(false, msg),
                                Err(err) => eng.set_banner(true, err.message),
                            }
                        });
                    }
                    BackendRequest::SetShotRollEncoderTrim {
                        shot_id,
                        camera_id,
                        roll_encoder_trim,
                    } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            match eng
                                .set_shot_roll_encoder_trim(shot_id, camera_id, roll_encoder_trim)
                                .await
                            {
                                Ok(msg) => eng.set_banner(false, msg),
                                Err(err) => eng.set_banner(true, err.message),
                            }
                        });
                    }
                    BackendRequest::RefreshNow => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            eng.poll_camera_once(true).await;
                        });
                    }
                    BackendRequest::UpdateMotionConfig {
                        default_speed,
                        inverted_mount,
                        singularity_arc_enabled,
                        roll_encoder_trim_enabled,
                    } => {
                        let active_id = engine.active_camera_id();
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            let updated_mapping = {
                                let mut cfg = eng.config.lock().await;
                                let clamped_speed = default_speed.clamp(1, 24);
                                if let Some(cam) = cfg.camera_by_id_mut(active_id) {
                                    cam.default_speed = clamped_speed;
                                    cam.inverted_mount = inverted_mount;
                                    cam.singularity_arc_enabled = singularity_arc_enabled;
                                    cam.roll_encoder_trim_enabled = roll_encoder_trim_enabled;
                                }
                                cfg.sync_legacy_fields_from_active();
                                if let Err(err) = cfg.save(&eng.config_path) {
                                    eng.set_banner(true, format!("Failed to save config: {err}"));
                                }
                                eng.sync_config_to_snapshot(&cfg);
                                cfg.camera_by_id(active_id)
                                    .map(JogMapping::from_camera_profile)
                                    .unwrap_or_else(|| JogMapping::from_config(&cfg))
                            };
                            if let Some(active) = eng.cameras.lock().await.get(&active_id) {
                                active.jog.set_mapping(updated_mapping);
                            }
                        });
                    }
                    BackendRequest::SetTheme { theme } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            let mut cfg = eng.config.lock().await;
                            cfg.theme = theme;
                            if let Err(err) = cfg.save(&eng.config_path) {
                                eng.set_banner(true, format!("Failed to save theme: {err}"));
                            }
                            eng.sync_config_to_snapshot(&cfg);
                        });
                    }
                    BackendRequest::SetCapturePrefs {
                        camera_id,
                        device,
                        preview_resolution,
                        capture_resolution,
                        capture_fps,
                        lock_capture_config,
                    } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            let mut cfg = eng.config.lock().await;
                            if let Some(cam) = cfg.camera_by_id_mut(camera_id) {
                                cam.preview_device = device;
                                cam.preview_resolution = preview_resolution;
                                cam.capture_resolution = capture_resolution;
                                cam.capture_fps = capture_fps;
                                cam.lock_capture_config = lock_capture_config;
                            }
                            if let Err(err) = cfg.save(&eng.config_path) {
                                tracing::warn!("failed to save capture preferences: {err}");
                            }
                            eng.sync_config_to_snapshot(&cfg);
                        });
                    }
                    BackendRequest::AddVirtualCamera { name } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            let mut cfg = eng.config.lock().await;
                            cfg.ensure_virtual_cameras();
                            if cfg.virtual_cameras.len() >= MAX_VIRTUAL_CAMERAS {
                                eng.set_banner(
                                    true,
                                    format!("Maximum of {MAX_VIRTUAL_CAMERAS} virtual cameras reached"),
                                );
                                return;
                            }
                            let trimmed = name.trim();
                            let label = if trimmed.is_empty() {
                                format!("Nadir Camera {}", cfg.virtual_cameras.len() + 1)
                            } else {
                                trimmed.to_owned()
                            };
                            cfg.virtual_cameras.push(VirtualCameraConfig::new(label.clone()));
                            if let Err(err) = cfg.save(&eng.config_path) {
                                eng.set_banner(true, format!("Failed to save virtual camera: {err}"));
                            } else {
                                eng.set_banner(false, format!("Added virtual camera \"{label}\""));
                            }
                            eng.sync_config_to_snapshot(&cfg);
                        });
                    }
                    BackendRequest::UpdateVirtualCamera {
                        id,
                        name,
                        enabled,
                        output_resolution,
                        constant_fps,
                    } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            let mut cfg = eng.config.lock().await;
                            cfg.ensure_virtual_cameras();
                            if let Some(vc) = cfg.virtual_cameras.iter_mut().find(|v| v.id == id) {
                                let trimmed = name.trim();
                                if !trimmed.is_empty() {
                                    vc.name = trimmed.to_owned();
                                }
                                vc.enabled = enabled;
                                vc.output_resolution = output_resolution;
                                vc.constant_fps = constant_fps;
                            }
                            if let Err(err) = cfg.save(&eng.config_path) {
                                tracing::warn!("failed to save virtual camera config: {err}");
                            }
                            eng.sync_config_to_snapshot(&cfg);
                        });
                    }
                    BackendRequest::RemoveVirtualCamera { id } => {
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            if id == DEFAULT_VIRTUAL_CAMERA_ID {
                                eng.set_banner(
                                    true,
                                    "Primary virtual camera cannot be removed (you can disable or rename it)".to_owned(),
                                );
                                return;
                            }
                            let mut cfg = eng.config.lock().await;
                            cfg.ensure_virtual_cameras();
                            let before = cfg.virtual_cameras.len();
                            cfg.virtual_cameras.retain(|v| v.id != id);
                            if cfg.virtual_cameras.len() != before {
                                if let Err(err) = cfg.save(&eng.config_path) {
                                    eng.set_banner(true, format!("Failed to save virtual camera removal: {err}"));
                                } else {
                                    eng.set_banner(false, "Removed virtual camera".to_owned());
                                }
                                eng.sync_config_to_snapshot(&cfg);
                            }
                        });
                    }
                    BackendRequest::Protocol {
                        caller_id,
                        gamepad_gate_epoch,
                        command,
                        reply,
                    } => {
                        // Synchronously invalidate queued jogs at FIFO intake on Stop or zero-jog.
                        let is_global_stop = matches!(command, Command::Stop)
                            || matches!(
                                command,
                                Command::Jog { pan, tilt, .. } if pan == 0.0 && tilt == 0.0
                            );
                        if is_global_stop {
                            engine.jog_epoch.fetch_add(1, Ordering::AcqRel);
                        }
                        let is_nonzero_jog = matches!(
                            command,
                            Command::Jog { pan, tilt, .. } if pan != 0.0 || tilt != 0.0
                        );
                        let expected_jog_epoch = engine.jog_epoch.load(Ordering::Acquire);
                        let (expected_caller_epoch, pending_guard) = if is_nonzero_jog {
                            let epoch = engine.begin_pending_jog(caller_id);
                            (
                                epoch,
                                Some(PendingJogGuard {
                                    engine: Arc::clone(&engine),
                                    caller_id,
                                }),
                            )
                        } else {
                            (engine.caller_stop_epoch(caller_id), None)
                        };
                        let intake = ProtocolIntake {
                            caller_id,
                            expected_jog_epoch,
                            expected_caller_epoch,
                            expected_gamepad_gate: gamepad_gate_epoch,
                        };
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            let _pending = pending_guard;
                            let res = eng.execute_protocol(intake, command).await;
                            match &res {
                                Ok(Some(msg)) => eng.set_banner(false, msg.clone()),
                                Ok(None) => {}
                                Err(err) => {
                                    if reply.is_none() {
                                        eng.set_banner(true, err.message.clone());
                                    }
                                }
                            }
                            if let Some(tx) = reply {
                                let _ = tx.send(res.map(|_| ()));
                            }
                        });
                    }
                }
            }
            _ = jog_reconcile_interval.tick() => {
                engine.reconcile_jog_moving().await;
            }
            _ = poll_interval.tick() => {
                let eng = Arc::clone(&engine);
                tokio::spawn(async move {
                    eng.poll_camera_once(false).await;
                });
            }
        }
    }

    engine.shutting_down.store(true, Ordering::Release);
    let _ = ws_shutdown_tx.send(true);
    engine.disconnect_all_cameras().await;
    let _ = ws_task.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr};

    fn dummy_engine() -> BackendEngine {
        let base = std::env::temp_dir().join(format!("nadir-backend-test-{}", Uuid::new_v4()));
        let cfg_path = base.with_extension("toml");
        let shots_path = base.with_extension("json");
        let store = ShotStore::open(&shots_path).unwrap();
        let mut cfg = Config::default();
        let active_camera_id = cfg.ensure_cameras();
        let mut initial_statuses = HashMap::new();
        initial_statuses.insert(active_camera_id, CameraStatusPayload::default());
        let cameras = build_camera_summaries(&cfg, &initial_statuses);
        let (snapshot_tx, _) = watch::channel(AppSnapshot {
            active_camera_id,
            cameras,
            camera_ip: None,
            api_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            ws_clients: 0,
            shots: Vec::new(),
            boot_shot_id: None,
            active_shot_id: None,
            last_recall: None,
            status: CameraStatusPayload::default(),
            moving: false,
            moving_reason: None,
            config: cfg.clone(),
            banner: None,
            gamepad: GamepadStatus::default(),
        });
        let (events_tx, _) = broadcast::channel(16);
        let engine = BackendEngine::new(
            cfg,
            cfg_path,
            store,
            initial_statuses,
            snapshot_tx,
            events_tx,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(GamepadGate::new()),
        );
        let _ = std::fs::remove_file(&shots_path);
        engine
    }

    #[tokio::test]
    async fn multi_camera_add_select_update_remove_and_theme_persist() {
        let engine = dummy_engine();
        let first_id = engine.active_camera_id();
        assert_eq!(engine.snapshot_tx.borrow().cameras.len(), 1);

        // Cannot remove the only camera.
        engine.remove_camera(first_id).await;
        assert_eq!(engine.snapshot_tx.borrow().cameras.len(), 1);

        // Adding a second camera selects it and updates summaries.
        engine.add_camera("Side Angle".to_owned(), None).await;
        let second_id = engine.active_camera_id();
        assert_ne!(second_id, first_id);
        assert_eq!(engine.snapshot_tx.borrow().cameras.len(), 2);
        assert_eq!(engine.snapshot_tx.borrow().cameras[1].name, "Side Angle");

        // Renaming and switching back to first camera works cleanly.
        engine
            .update_camera(second_id, "Side Cam".to_owned(), None)
            .await;
        assert_eq!(engine.snapshot_tx.borrow().cameras[1].name, "Side Cam");

        engine.select_camera(first_id).await;
        assert_eq!(engine.active_camera_id(), first_id);

        // Removing the second camera leaves only the first.
        engine.remove_camera(second_id).await;
        assert_eq!(engine.snapshot_tx.borrow().cameras.len(), 1);
        assert_eq!(engine.active_camera_id(), first_id);

        // Duplicate IP assignment must be rejected.
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
        engine
            .update_camera(first_id, "Camera 1".to_owned(), Some(ip))
            .await;
        engine.add_camera("Duplicate IP".to_owned(), Some(ip)).await;
        assert_eq!(engine.snapshot_tx.borrow().cameras.len(), 1);

        let _ = std::fs::remove_file(&engine.config_path);
    }

    #[tokio::test]
    async fn unrelated_camera_disconnect_preserves_active_jog_owner_and_busy_blocks_jog() {
        let engine = dummy_engine();
        let cam_a = engine.active_camera_id();
        engine.add_camera("Cam B".to_owned(), None).await;
        let cam_b = engine.active_camera_id();
        engine.select_camera(cam_a).await;

        // Simulate active gamepad jog on cam_a.
        engine.jog_owner.store(GAMEPAD_CALLER_ID, Ordering::Release);
        engine.set_jog_owner_camera(Some(cam_a));
        engine.set_moving(true, Some(MotionReason::Jog));

        // Disconnecting unrelated cam_b must NOT wipe cam_a's jog ownership.
        engine.disconnect_camera_inner(cam_b, false).await;
        assert_eq!(engine.jog_owner.load(Ordering::Acquire), GAMEPAD_CALLER_ID);
        assert_eq!(engine.jog_owner_camera(), Some(cam_a));
        assert!(engine.snapshot_tx.borrow().moving);

        // Reserving cam_a as busy rejects Command::Jog with Busy.
        let _guard = engine.reserve_busy_cameras(&[cam_a]).unwrap();
        let err = engine
            .execute_protocol(
                ProtocolIntake {
                    caller_id: UI_CALLER_ID,
                    expected_jog_epoch: engine.jog_epoch.load(Ordering::Acquire),
                    expected_caller_epoch: engine.caller_stop_epoch(UI_CALLER_ID),
                    expected_gamepad_gate: None,
                },
                Command::Jog {
                    pan: 0.5,
                    tilt: 0.0,
                    axis_lock: Some(AxisLock::Free),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);

        let _ = std::fs::remove_file(&engine.config_path);
    }

    #[tokio::test]
    async fn stop_jog_if_owner_only_stops_matching_caller_and_older_generation() {
        let engine = dummy_engine();
        engine.jog_owner.store(UI_CALLER_ID, Ordering::Release);
        engine.jog_owner_epoch.store(0, Ordering::Release);
        engine.set_moving(true, Some(MotionReason::Jog));

        // Gamepad disconnect must NOT clear UI-owned jog.
        let stop1 = engine.bump_caller_stop_epoch(GAMEPAD_CALLER_ID);
        engine
            .stop_jog_if_owner_locked(GAMEPAD_CALLER_ID, stop1)
            .await;
        assert_eq!(engine.jog_owner.load(Ordering::Acquire), UI_CALLER_ID);
        assert!(engine.snapshot_tx.borrow().moving);
        assert_eq!(engine.caller_stop_epoch(UI_CALLER_ID), 0);
        assert_eq!(stop1, 1);

        // If gamepad starts a newer jog at epoch 1, a delayed stop for epoch 1 must NOT stop it.
        engine.jog_owner.store(GAMEPAD_CALLER_ID, Ordering::Release);
        engine.jog_owner_epoch.store(1, Ordering::Release);
        engine
            .stop_jog_if_owner_locked(GAMEPAD_CALLER_ID, stop1)
            .await;
        assert_eq!(engine.jog_owner.load(Ordering::Acquire), GAMEPAD_CALLER_ID);
        assert!(engine.snapshot_tx.borrow().moving);

        // A subsequent stop bumping to epoch 2 clears the epoch-1 gamepad jog cleanly.
        let stop2 = engine.bump_caller_stop_epoch(GAMEPAD_CALLER_ID);
        assert_eq!(stop2, 2);
        engine
            .stop_jog_if_owner_locked(GAMEPAD_CALLER_ID, stop2)
            .await;
        assert_eq!(engine.jog_owner.load(Ordering::Acquire), NO_JOG_OWNER);
        assert!(!engine.snapshot_tx.borrow().moving);
    }

    #[tokio::test]
    async fn stale_queued_jog_aborts_on_global_stop_caller_stop_or_gamepad_gate() {
        let engine = dummy_engine();

        // 1. Caller-scoped stop invalidates queued jog from that caller.
        let stale_caller = engine.caller_stop_epoch(GAMEPAD_CALLER_ID);
        let _ = engine.bump_caller_stop_epoch(GAMEPAD_CALLER_ID);
        let res = engine
            .execute_protocol(
                ProtocolIntake {
                    caller_id: GAMEPAD_CALLER_ID,
                    expected_jog_epoch: engine.jog_epoch.load(Ordering::Acquire),
                    expected_caller_epoch: stale_caller,
                    expected_gamepad_gate: Some(engine.gamepad_gate.gate_epoch()),
                },
                Command::Jog {
                    pan: 0.8,
                    tilt: 0.0,
                    axis_lock: Some(AxisLock::Free),
                },
            )
            .await;
        assert!(res.is_ok());

        // 2. Global Stop epoch bump invalidates earlier queued jogs (e.g. before B / STOP).
        let stale_global = engine.jog_epoch.fetch_add(1, Ordering::AcqRel);
        let res = engine
            .execute_protocol(
                ProtocolIntake {
                    caller_id: GAMEPAD_CALLER_ID,
                    expected_jog_epoch: stale_global,
                    expected_caller_epoch: engine.caller_stop_epoch(GAMEPAD_CALLER_ID),
                    expected_gamepad_gate: Some(engine.gamepad_gate.gate_epoch()),
                },
                Command::Jog {
                    pan: 0.8,
                    tilt: 0.0,
                    axis_lock: Some(AxisLock::Free),
                },
            )
            .await;
        assert!(res.is_ok());

        // 3. Gamepad gate epoch mismatch (focus loss / disable race) aborts queued gamepad jog.
        let stale_gate = engine
            .gamepad_gate
            .gate_epoch
            .fetch_add(1, Ordering::AcqRel);
        let res = engine
            .execute_protocol(
                ProtocolIntake {
                    caller_id: GAMEPAD_CALLER_ID,
                    expected_jog_epoch: engine.jog_epoch.load(Ordering::Acquire),
                    expected_caller_epoch: engine.caller_stop_epoch(GAMEPAD_CALLER_ID),
                    expected_gamepad_gate: Some(stale_gate),
                },
                Command::Jog {
                    pan: 0.8,
                    tilt: 0.0,
                    axis_lock: Some(AxisLock::Free),
                },
            )
            .await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn zero_speed_jog_from_non_owner_never_stops_other_caller() {
        let engine = dummy_engine();
        engine.jog_owner.store(UI_CALLER_ID, Ordering::Release);
        engine.set_moving(true, Some(MotionReason::Jog));

        // (0.05, 0.05) is non-zero on the wire but rounds to (0, 0) in core JogMapping.
        // Because UI owns the active jog, gamepad's effective-zero jog returns Ok(None)
        // without touching the active camera or stopping the UI jog.
        let res = engine
            .execute_protocol(
                ProtocolIntake {
                    caller_id: GAMEPAD_CALLER_ID,
                    expected_jog_epoch: engine.jog_epoch.load(Ordering::Acquire),
                    expected_caller_epoch: engine.caller_stop_epoch(GAMEPAD_CALLER_ID),
                    expected_gamepad_gate: Some(engine.gamepad_gate.gate_epoch()),
                },
                Command::Jog {
                    pan: 0.05,
                    tilt: 0.05,
                    axis_lock: Some(AxisLock::Free),
                },
            )
            .await;
        assert!(res.is_ok());
        assert_eq!(engine.jog_owner.load(Ordering::Acquire), UI_CALLER_ID);
        assert!(engine.snapshot_tx.borrow().moving);
    }

    #[tokio::test]
    async fn jog_is_allowed_while_zoom_or_roll_is_moving_but_blocked_during_recall() {
        let engine = dummy_engine();
        let make_intake = || ProtocolIntake {
            caller_id: GAMEPAD_CALLER_ID,
            expected_jog_epoch: engine.jog_epoch.load(Ordering::Acquire),
            expected_caller_epoch: engine.caller_stop_epoch(GAMEPAD_CALLER_ID),
            expected_gamepad_gate: Some(engine.gamepad_gate.gate_epoch()),
        };

        // During Zoom or Roll, Jog must NOT be rejected with Busy (reaches CameraDisconnected here).
        for reason in [MotionReason::Zoom, MotionReason::Roll] {
            engine.set_moving(true, Some(reason));
            let err = engine
                .execute_protocol(
                    make_intake(),
                    Command::Jog {
                        pan: 0.6,
                        tilt: 0.0,
                        axis_lock: Some(AxisLock::Free),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::CameraDisconnected);
        }

        // During blocking Recall, Jog IS rejected with Busy.
        engine.set_moving(true, Some(MotionReason::Recall));
        let err = engine
            .execute_protocol(
                make_intake(),
                Command::Jog {
                    pan: 0.6,
                    tilt: 0.0,
                    axis_lock: Some(AxisLock::Free),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
    }

    #[tokio::test]
    async fn handle_separates_caller_ids_and_tracks_gamepad_controls() {
        let base = std::env::temp_dir().join(format!("nadir-handle-test-{}", Uuid::new_v4()));
        let cfg_path = base.with_extension("toml");
        let shots_path = base.with_extension("json");
        let store = ShotStore::open(&shots_path).unwrap();
        let cfg = Config {
            api_port: 0,
            ..Config::default()
        };
        let runtime = BackendRuntime::start(cfg, cfg_path.clone(), store).unwrap();
        let handle = runtime.handle();

        assert_ne!(UI_CALLER_ID, GAMEPAD_CALLER_ID);
        let ws1 = handle.allocate_ws_client_id();
        let ws2 = handle.allocate_ws_client_id();
        assert!(ws1 >= 2);
        assert_eq!(ws2, ws1 + 1);
        assert_eq!(handle.axis_lock(), AxisLock::Free);

        // Disabling bumps gate epoch and marks input inactive.
        let (active0, epoch0) = handle.gamepad_gate_state();
        assert!(active0);
        handle.set_gamepad_enabled(false);
        let (active1, epoch1) = handle.gamepad_gate_state();
        assert!(!active1);
        assert_eq!(epoch1, epoch0 + 1);
        assert!(!handle.snapshot().gamepad.enabled);

        handle.set_gamepad_enabled(true);
        assert!(handle.gamepad_gate_state().0);

        // Losing focus with background_input=false bumps gate epoch and pauses input.
        handle.notify_window_focus(false);
        let (active2, epoch2) = handle.gamepad_gate_state();
        assert!(!active2);
        assert_eq!(epoch2, epoch1 + 1);

        // Enabling background_input allows input even while unfocused.
        handle.set_gamepad_background_input(true);
        assert!(handle.gamepad_gate_state().0);
        assert!(handle.snapshot().gamepad.background_input);

        // Disabling background_input while still unfocused bumps gate epoch and pauses input again.
        handle.set_gamepad_background_input(false);
        let (active3, epoch3) = handle.gamepad_gate_state();
        assert!(!active3);
        assert_eq!(epoch3, epoch2 + 1);

        // Regaining focus restores input.
        handle.notify_window_focus(true);
        assert!(handle.gamepad_gate_state().0);

        tokio::task::spawn_blocking(move || runtime.shutdown())
            .await
            .unwrap();
        let _ = std::fs::remove_file(&cfg_path);
        let _ = std::fs::remove_file(&shots_path);
    }

    #[tokio::test]
    async fn set_shot_roll_encoder_trim_targets_primary_and_linked_and_rejects_unrelated_camera() {
        let base = std::env::temp_dir().join(format!("nadir-roll-trim-test-{}", Uuid::new_v4()));
        let cfg_path = base.with_extension("toml");
        let shots_path = base.with_extension("json");
        let cam_a = Uuid::new_v4();
        let cam_b = Uuid::new_v4();
        let cam_c = Uuid::new_v4();

        let mut store = ShotStore::open(&shots_path).unwrap();
        let shot = store
            .upsert(nadir_core::Shot {
                id: Uuid::new_v4(),
                name: "Seaboard".to_owned(),
                camera_id: Some(cam_a),
                pan_deg: -27.375,
                tilt_deg: -43.05,
                zoom: 2.6,
                roll_bias: 10.0,
                roll_joint_deg: Some(-81.68),
                roll_encoder_trim: None,
                exposure: None,
                white_balance: None,
                focus: None,
                linked_poses: vec![LinkedCameraPose {
                    camera_id: cam_b,
                    pan_deg: 10.0,
                    tilt_deg: -20.0,
                    zoom: 1.5,
                    roll_bias: -10.0,
                    roll_joint_deg: Some(71.0),
                    roll_encoder_trim: None,
                    exposure: None,
                    white_balance: None,
                    focus: None,
                }],
            })
            .unwrap();

        let mut cfg = Config {
            api_port: 0,
            ..Config::default()
        };
        let mut prof_a = CameraProfile::new("Cam A", None);
        prof_a.id = cam_a;
        let mut prof_b = CameraProfile::new("Cam B", None);
        prof_b.id = cam_b;
        cfg.cameras = vec![prof_a, prof_b];
        cfg.active_camera_id = Some(cam_a);

        let runtime = BackendRuntime::start(cfg, cfg_path.clone(), store).unwrap();
        let handle = runtime.handle();

        // Set primary camera A to Exact (`Some(false)`).
        handle.set_shot_roll_encoder_trim(shot.id, cam_a, Some(false));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let snap = handle.snapshot();
        assert_eq!(snap.shots[0].roll_encoder_trim, Some(false));
        assert_eq!(snap.shots[0].linked_poses[0].roll_encoder_trim, None);

        // Set linked camera B to Trim (`Some(true)`), leaving camera A untouched.
        handle.set_shot_roll_encoder_trim(shot.id, cam_b, Some(true));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let snap = handle.snapshot();
        assert_eq!(snap.shots[0].roll_encoder_trim, Some(false));
        assert_eq!(snap.shots[0].linked_poses[0].roll_encoder_trim, Some(true));

        // Unrelated camera C must be rejected with an error banner without mutating A or B.
        handle.set_shot_roll_encoder_trim(shot.id, cam_c, Some(true));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let snap = handle.snapshot();
        assert!(snap.banner.as_ref().is_some_and(|b| b.is_error));
        assert_eq!(snap.shots[0].roll_encoder_trim, Some(false));
        assert_eq!(snap.shots[0].linked_poses[0].roll_encoder_trim, Some(true));

        tokio::task::spawn_blocking(move || runtime.shutdown())
            .await
            .unwrap();
        let _ = std::fs::remove_file(&cfg_path);
        let _ = std::fs::remove_file(&shots_path);
    }
}
