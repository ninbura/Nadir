//! Dedicated Tokio backend runtime bridging `nadir-core`, GPUI, and the local WebSocket server.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use nadir_core::{
    CameraController, Config, HttpClient, JogInput, JogMapping, JogSession,
    PowerState as CorePower, RecallOptions, ShotStore, StatusWatcher, wake_camera,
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

/// Complete live state snapshot observed by GPUI and used to hydrate newly connected WS clients.
#[derive(Debug, Clone, PartialEq)]
pub struct AppSnapshot {
    /// Configured camera IP address, if any.
    pub camera_ip: Option<IpAddr>,
    /// Actual bound loopback WebSocket address (`127.0.0.1:<port>`).
    pub api_addr: SocketAddr,
    /// Number of currently connected local WebSocket clients.
    pub ws_clients: usize,
    /// Ordered list of saved shots.
    pub shots: Vec<Shot>,
    /// Configured post-wake boot shot UUID, if any.
    pub boot_shot_id: Option<Uuid>,
    /// Currently active/recalled shot UUID, if any.
    pub active_shot_id: Option<Uuid>,
    /// Most recent shot recall summary, if any.
    pub last_recall: Option<RecallSummary>,
    /// Latest live camera status and telemetry.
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
    /// Configure and connect (or reconnect) to a camera IP address.
    ConnectCamera { ip: IpAddr },
    /// Disconnect from the current camera without changing saved IP (disables auto-reconnect until Connect/Wake).
    DisconnectCamera,
    /// Refresh full camera status & image settings immediately.
    RefreshNow,
    /// Update motion/config flags and persist to `config.toml`.
    UpdateMotionConfig {
        default_speed: u8,
        inverted_mount: bool,
        singularity_arc_enabled: bool,
        roll_encoder_trim_enabled: bool,
    },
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
        // Explicit emergency stop is always permitted so a user can always halt motion.
        if matches!(command, Command::Stop) {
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

    /// Stop active jog only if `caller_id` currently owns it (prevents one WS client disconnect from stopping another).
    pub fn stop_jog_if_owner(&self, caller_id: u64) {
        let _ = self.tx.send(BackendRequest::StopJogIfOwner { caller_id });
    }

    /// Connect to `ip` and persist it in `config.toml`.
    pub fn connect_camera(&self, ip: IpAddr) {
        let _ = self.tx.send(BackendRequest::ConnectCamera { ip });
    }

    /// Disconnect the active camera transports and disable auto-reconnect until reconnected.
    pub fn disconnect_camera(&self) {
        let _ = self.tx.send(BackendRequest::DisconnectCamera);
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
    pub fn start(config: Config, config_path: PathBuf, store: ShotStore) -> Result<Self> {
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
                    let initial_snapshot = AppSnapshot {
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

struct BackendEngine {
    config: Mutex<Config>,
    config_path: PathBuf,
    store: Mutex<ShotStore>,
    /// Serializes connect / disconnect transitions so handles can never split across two cameras.
    connect_lock: Mutex<()>,
    connect_gen: AtomicU64,
    camera: Mutex<Option<ActiveCamera>>,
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
    /// Shared gamepad enablement/focus gate validated at dispatch and under `jog_serial_lock`.
    gamepad_gate: Arc<GamepadGate>,
    /// Prevents auto-reconnect polling after an explicit user `DisconnectCamera`.
    user_disconnected: AtomicBool,
    /// Rejects new jogs and commits during teardown.
    shutting_down: AtomicBool,
    /// Prevents 1 s poll ticks from stacking up when the camera is slow or unreachable.
    poll_in_flight: AtomicBool,
    snapshot_tx: watch::Sender<AppSnapshot>,
    events_tx: broadcast::Sender<ServerMessage>,
    ws_clients: Arc<AtomicUsize>,
    banner_seq: AtomicU64,
}

const NO_JOG_OWNER: u64 = u64::MAX;

impl BackendEngine {
    fn new(
        config: Config,
        config_path: PathBuf,
        store: ShotStore,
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
            connect_gen: AtomicU64::new(0),
            camera: Mutex::new(None),
            jog_serial_lock: Mutex::new(()),
            jog_epoch: AtomicU64::new(0),
            caller_jog_states: std::sync::Mutex::new(HashMap::new()),
            jog_owner: AtomicU64::new(NO_JOG_OWNER),
            jog_owner_epoch: AtomicU64::new(0),
            gamepad_gate,
            user_disconnected: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            poll_in_flight: AtomicBool::new(false),
            snapshot_tx,
            events_tx,
            ws_clients,
            banner_seq: AtomicU64::new(1),
        }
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

    fn publish_status(&self, mutator: impl FnOnce(&mut CameraStatusPayload)) {
        let mut updated = None;
        self.snapshot_tx.send_modify(|s| {
            let before = s.status.clone();
            mutator(&mut s.status);
            s.ws_clients = self.ws_clients.load(Ordering::Relaxed);
            if s.status != before {
                updated = Some(s.status.clone());
            }
        });
        if let Some(status) = updated {
            self.broadcast(Event::CameraStatus(Box::new(status)));
        }
    }

    /// Reconcile `moving` when the `JogSession` deadman watchdog auto-stopped the gimbal.
    async fn reconcile_jog_moving(&self) {
        let is_jog_moving = {
            let guard = self.camera.lock().await;
            guard.as_ref().is_some_and(|c| c.jog.is_moving())
        };
        if !is_jog_moving && self.snapshot_tx.borrow().moving_reason == Some(MotionReason::Jog) {
            self.jog_owner.store(NO_JOG_OWNER, Ordering::Release);
            self.set_moving(false, None);
        }
    }

    async fn disconnect_camera_inner(&self, clear_banner: bool) {
        // Invalidate any pending jogs first and wait for in-flight jog serialization to finish.
        self.jog_epoch.fetch_add(1, Ordering::AcqRel);
        self.jog_owner.store(NO_JOG_OWNER, Ordering::Release);
        let _jog_guard = self.jog_serial_lock.lock().await;

        let old = self.camera.lock().await.take();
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
        self.set_moving(false, None);
        self.publish_status(|st| {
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

    async fn disconnect_camera(&self, mark_user_disconnected: bool, clear_banner: bool) {
        if mark_user_disconnected {
            self.user_disconnected.store(true, Ordering::Release);
        }
        self.connect_gen.fetch_add(1, Ordering::AcqRel);
        let _connect_guard = self.connect_lock.lock().await;
        self.disconnect_camera_inner(clear_banner).await;
    }

    async fn try_connect(&self, ip: IpAddr, announce: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let my_gen = self.connect_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let _connect_guard = self.connect_lock.lock().await;

        // Abort if superseded by a newer connect/disconnect or shutdown while waiting for lock.
        if self.shutting_down.load(Ordering::Acquire)
            || self.connect_gen.load(Ordering::Acquire) != my_gen
        {
            return;
        }

        self.disconnect_camera_inner(false).await;

        let http = match HttpClient::new(ip) {
            Ok(h) => h,
            Err(err) => {
                self.set_banner(true, format!("Camera HTTP init failed: {err}"));
                return;
            }
        };

        let power = http.probe_power_state().await;
        if self.shutting_down.load(Ordering::Acquire)
            || self.connect_gen.load(Ordering::Acquire) != my_gen
        {
            return;
        }
        match power {
            CorePower::Hibernating => {
                self.publish_status(|st| {
                    st.connected = false;
                    st.power_state = PowerState::Hibernating;
                });
                if announce {
                    self.set_banner(false, "Camera is hibernating (press Wake to resume)");
                }
                return;
            }
            CorePower::Unreachable => {
                self.publish_status(|st| {
                    st.connected = false;
                    st.power_state = PowerState::Unreachable;
                });
                if announce {
                    self.set_banner(true, format!("Camera at {ip} is unreachable"));
                }
                return;
            }
            CorePower::Awake => {}
        }

        let controller = match CameraController::connect(ip).await {
            Ok(c) => Arc::new(c),
            Err(err) => {
                self.publish_status(|st| {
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
            || self.connect_gen.load(Ordering::Acquire) != my_gen
        {
            return;
        }

        let cfg = self.config.lock().await.clone();
        let mapping = JogMapping::from_config(&cfg);
        let jog = Arc::new(controller.jog_session(mapping));
        let watcher = StatusWatcher::spawn(ip);

        // Commit controller + jog + watcher atomically under connect_lock.
        *self.camera.lock().await = Some(ActiveCamera {
            controller,
            jog,
            watcher,
        });

        self.publish_status(|st| {
            st.connected = true;
            st.power_state = PowerState::Awake;
            st.camera_name = device_name.clone();
        });

        drop(_connect_guard);
        Box::pin(self.poll_camera_once(true)).await;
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

        let snapshot_ip = self.snapshot_tx.borrow().camera_ip;
        let active_parts = {
            let guard = self.camera.lock().await;
            guard
                .as_ref()
                .map(|c| (Arc::clone(&c.controller), c.watcher.latest()))
        };

        let Some((controller, ws_snap)) = active_parts else {
            // Do not silently reconnect after an explicit user disconnect.
            if self.user_disconnected.load(Ordering::Acquire) {
                return;
            }
            if let Some(ip) = snapshot_ip
                && let Ok(http) = HttpClient::new(ip)
            {
                let power = http.probe_power_state().await;
                if power == CorePower::Awake {
                    drop(_guard);
                    self.try_connect(ip, false).await;
                } else {
                    let wire_power = power_state_to_wire(power);
                    self.publish_status(|st| {
                        st.connected = false;
                        st.power_state = wire_power;
                    });
                }
            }
            return;
        };

        let moving_reason = self.snapshot_tx.borrow().moving_reason;
        let is_jogging = moving_reason == Some(MotionReason::Jog);
        // Skip full polling during blocking recalls/nudges/wake/sleep, but keep telemetry live during jogs.
        if moving_reason.is_some() && !is_jogging {
            return;
        }

        if !is_jogging {
            let power = controller.http().probe_power_state().await;
            if power != CorePower::Awake {
                self.disconnect_camera(false, false).await;
                self.publish_status(|st| {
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
        let image =
            if !is_jogging && (fetch_image || self.snapshot_tx.borrow().status.image.is_none()) {
                controller
                    .http()
                    .get_image()
                    .await
                    .ok()
                    .map(|img| image_to_wire(&img))
            } else {
                None
            };

        self.publish_status(|st| {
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

    async fn active_parts(
        &self,
    ) -> std::result::Result<(Arc<CameraController>, Arc<JogSession>), CommandError> {
        let guard = self.camera.lock().await;
        if let Some(active) = guard.as_ref() {
            return Ok((Arc::clone(&active.controller), Arc::clone(&active.jog)));
        }
        let power = self.snapshot_tx.borrow().status.power_state;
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

    async fn active_controller(&self) -> std::result::Result<Arc<CameraController>, CommandError> {
        self.active_parts().await.map(|(ctrl, _)| ctrl)
    }

    /// Ensure firmware AI tracking is off before manual motion; fails closed if tracking is
    /// active or unknown and disabling it fails.
    async fn ensure_ai_tracking_disabled(
        &self,
        controller: &CameraController,
    ) -> std::result::Result<(), CommandError> {
        let already_none = self
            .snapshot_tx
            .borrow()
            .status
            .ai_mode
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
        self.publish_status(|st| st.ai_mode = Some("none".to_owned()));
        Ok(())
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
        let _jog_guard = self.jog_serial_lock.lock().await;
        self.stop_active_camera_locked().await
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
        self.jog_owner.store(NO_JOG_OWNER, Ordering::Release);
        let _ = self.stop_active_camera_locked().await;
    }

    async fn stop_active_camera_locked(&self) -> std::result::Result<(), CommandError> {
        let parts = {
            let guard = self.camera.lock().await;
            guard
                .as_ref()
                .map(|c| (Arc::clone(&c.controller), Arc::clone(&c.jog)))
        };
        let mut first_err: Option<CommandError> = None;
        if let Some((controller, jog)) = parts {
            if let Err(err) = jog.stop().await {
                first_err = Some(CommandError::new(core_error_to_code(&err), err.to_string()));
            }
            if let Err(err) = controller.stop_motion().await
                && first_err.is_none()
            {
                first_err = Some(CommandError::new(core_error_to_code(&err), err.to_string()));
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

                let lock = axis_lock.unwrap_or_else(|| self.snapshot_tx.borrow().status.axis_lock);

                // Defense-in-depth: if this vector maps to zero speed in core's JogMapping and a
                // *different* caller owns the active jog, ignore it rather than stopping their motion.
                let cfg_snapshot = self.config.lock().await.clone();
                let mapped_speeds = JogMapping::from_config(&cfg_snapshot)
                    .map_speeds(JogInput { pan, tilt }, axis_lock_from_wire(lock))
                    .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                let current_owner = self.jog_owner.load(Ordering::Acquire);
                if mapped_speeds == (0, 0)
                    && current_owner != NO_JOG_OWNER
                    && current_owner != intake.caller_id
                {
                    return Ok(None);
                }

                let (controller, jog) = self.active_parts().await?;
                self.ensure_ai_tracking_disabled(&controller).await?;

                // Re-check epochs and gamepad gate after AI-disable HTTP call so any Stop/blur wins!
                if jog_is_stale() {
                    return Ok(None);
                }

                jog.update(JogInput { pan, tilt }, axis_lock_from_wire(lock))
                    .await
                    .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;

                if jog.is_moving() {
                    self.jog_owner.store(intake.caller_id, Ordering::Release);
                    self.jog_owner_epoch
                        .store(intake.expected_caller_epoch, Ordering::Release);
                    if self.snapshot_tx.borrow().active_shot_id.is_some() {
                        self.publish_active_shot(None, None);
                    }
                    self.set_moving(true, Some(MotionReason::Jog));
                } else if self.snapshot_tx.borrow().moving_reason == Some(MotionReason::Jog) {
                    self.jog_owner.store(NO_JOG_OWNER, Ordering::Release);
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
                let controller = self.active_controller().await?;
                let _ = self.stop_all_motion().await;
                self.ensure_ai_tracking_disabled(&controller).await?;

                let mut opts = {
                    let cfg = self.config.lock().await;
                    RecallOptions::from(&*cfg)
                };
                if let Some(s) = speed {
                    opts.speed = s;
                }
                if let Some(apply) = apply_image_settings {
                    opts.apply_image_settings = apply;
                }

                self.set_moving(true, Some(MotionReason::Recall));
                let result = controller.recall_shot(&shot, &opts).await;
                self.set_moving(false, None);

                let report =
                    result.map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                let summary = recall_report_to_wire(&report);
                self.publish_active_shot(Some(shot.id), Some(summary.clone()));
                self.poll_camera_once(opts.apply_image_settings).await;

                let arc_note = if summary.arced { ", arced" } else { "" };
                Ok(Some(format!(
                    "Recalled {:?} in {:.2}s (pan {:+.1}°, tilt {:+.1}°, {:.2}x, roll {:+.1}°{arc_note})",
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
                let controller = self.active_controller().await?;
                let _ = self.stop_all_motion().await;
                let captured = controller
                    .capture_shot(name.trim(), include_image_settings)
                    .await
                    .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;

                let (saved, all_shots) = {
                    let mut store = self.store.lock().await;
                    let saved = store
                        .upsert(captured)
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                    let all: Vec<Shot> = store.shots().iter().map(shot_to_wire).collect();
                    (saved, all)
                };
                let boot_id = self.config.lock().await.boot_shot_id;
                self.publish_shots(all_shots, boot_id);
                self.publish_active_shot(Some(saved.id), None);
                Ok(Some(format!("Saved shot {:?}", saved.name)))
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
                captured.id = existing.id;

                let (saved, all_shots) = {
                    let mut store = self.store.lock().await;
                    let saved = store
                        .upsert(captured)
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
                    if cfg.boot_shot_id == Some(id) {
                        cfg.boot_shot_id = None;
                        if let Err(err) = cfg.save(&self.config_path) {
                            tracing::warn!(
                                "failed to persist cleared boot_shot_id after delete: {err}"
                            );
                            self.set_banner(
                                true,
                                format!("Deleted shot, but failed to update config: {err}"),
                            );
                        }
                        let cfg_clone = cfg.clone();
                        self.snapshot_tx.send_modify(|s| s.config = cfg_clone);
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
                    cfg.boot_shot_id = id;
                    cfg.save(&self.config_path)
                        .map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                    let cfg_clone = cfg.clone();
                    self.snapshot_tx.send_modify(|s| s.config = cfg_clone);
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
                        NudgeAxis::Roll => controller.nudge_roll_bias(delta).await.map(|_| ()),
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
                let controller = self.active_controller().await?;
                let _ = self.stop_all_motion().await;
                self.set_moving(true, Some(MotionReason::Sleep));
                let res = controller.sleep().await;
                self.set_moving(false, None);
                res.map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;
                self.disconnect_camera(false, false).await;
                self.publish_status(|st| {
                    st.connected = false;
                    st.power_state = PowerState::Hibernating;
                });
                Ok(Some("Camera entered Ethernet soft-hibernate".to_owned()))
            }
            Command::Wake {
                wait_for_unstow,
                recall_boot_shot,
            } => {
                self.user_disconnected.store(false, Ordering::Release);
                let ip = self.config.lock().await.camera_ip.ok_or_else(|| {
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
                wake_res.map_err(|e| CommandError::new(core_error_to_code(&e), e.to_string()))?;

                self.try_connect(ip, false).await;

                // Copy boot_shot_id and drop config lock *before* awaiting RecallShot (avoids deadlock).
                let boot_id = self.config.lock().await.boot_shot_id;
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
}

async fn run_backend_loop(
    engine: Arc<BackendEngine>,
    handle: BackendHandle,
    bound: BoundWsServer,
    mut req_rx: mpsc::UnboundedReceiver<BackendRequest>,
) {
    let (ws_shutdown_tx, ws_shutdown_rx) = watch::channel(false);
    let ws_task = tokio::spawn(server::serve(bound, handle, ws_shutdown_rx));

    // Kick off initial connection if a camera IP is configured.
    if let Some(ip) = engine.config.lock().await.camera_ip {
        let eng = Arc::clone(&engine);
        tokio::spawn(async move {
            eng.try_connect(ip, true).await;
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
                        engine.disconnect_camera(false, false).await;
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
                    BackendRequest::ConnectCamera { ip } => {
                        engine.user_disconnected.store(false, Ordering::Release);
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            {
                                let mut cfg = eng.config.lock().await;
                                cfg.camera_ip = Some(ip);
                                if let Err(err) = cfg.save(&eng.config_path) {
                                    tracing::warn!("failed to save camera_ip to config: {err}");
                                }
                                let cfg_clone = cfg.clone();
                                eng.snapshot_tx.send_modify(|s| {
                                    s.camera_ip = Some(ip);
                                    s.config = cfg_clone;
                                });
                            }
                            eng.try_connect(ip, true).await;
                        });
                    }
                    BackendRequest::DisconnectCamera => {
                        engine.jog_epoch.fetch_add(1, Ordering::AcqRel);
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            eng.disconnect_camera(true, true).await;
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
                        let eng = Arc::clone(&engine);
                        tokio::spawn(async move {
                            let updated_cfg = {
                                let mut cfg = eng.config.lock().await;
                                cfg.default_speed = default_speed.clamp(1, 24);
                                cfg.inverted_mount = inverted_mount;
                                cfg.singularity_arc_enabled = singularity_arc_enabled;
                                cfg.roll_encoder_trim_enabled = roll_encoder_trim_enabled;
                                if let Err(err) = cfg.save(&eng.config_path) {
                                    eng.set_banner(true, format!("Failed to save config: {err}"));
                                }
                                cfg.clone()
                            };
                            eng.snapshot_tx.send_modify(|s| s.config = updated_cfg.clone());
                            if let Some(active) = eng.camera.lock().await.as_ref() {
                                active.jog.set_mapping(JogMapping::from_config(&updated_cfg));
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
    engine.disconnect_camera(false, false).await;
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
        let cfg = Config::default();
        let (snapshot_tx, _) = watch::channel(AppSnapshot {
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
            snapshot_tx,
            events_tx,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(GamepadGate::new()),
        );
        let _ = std::fs::remove_file(&shots_path);
        engine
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
}
