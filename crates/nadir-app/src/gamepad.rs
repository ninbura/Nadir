//! Cross-platform game controller support (`gilrs`) running on a dedicated OS thread.
//!
//! Architecture:
//! - [`GamepadProcessor`] is a pure, hardware-free state machine that maps controller
//!   events into high-level [`GamepadAction`]s so all deadzone, curve, axis-lock, trigger
//!   zoom, disconnect, focus-loss, and button logic can be unit-tested without hardware.
//! - [`GamepadRuntime`] owns a dedicated `"nadir-gamepad"` OS thread (never blocking GPUI
//!   or Tokio) that polls `gilrs`, drives [`GamepadProcessor`], and dispatches commands
//!   through [`BackendHandle`] under [`GAMEPAD_CALLER_ID`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gilrs::ev::filter::{Filter as _, axis_dpad_to_button};
use gilrs::{Axis, Button, EventType, GilrsBuilder};
use nadir_protocol::{AxisLock, Command, NudgeAxis, Shot};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::backend::{BackendHandle, CommandError, GAMEPAD_CALLER_ID};
use crate::steam_controller::{SteamControllerManager, is_triton_product};

/// Polling wait budget per iteration of the dedicated gamepad OS thread when idle.
const POLL_TIMEOUT: Duration = Duration::from_millis(20);
/// Shorter polling interval while a direct HID Steam Controller is open so input feels responsive.
const HID_ACTIVE_POLL_TIMEOUT: Duration = Duration::from_millis(8);
/// Upper bound on queued `gilrs` events drained per tick so sustained input cannot starve shutdown.
const MAX_EVENTS_PER_TICK: usize = 64;
/// Minimum spacing between intermediate continuous jog updates (~25 Hz) so high-rate
/// controllers do not flood the camera HTTP gimbal endpoint.
const MIN_JOG_INTERVAL: Duration = Duration::from_millis(40);
/// Minimum pan/tilt delta before emitting an intermediate jog update ahead of heartbeat.
const JOG_CHANGE_EPS: f64 = 0.02;
/// Analog trigger deadzone (`L2` / `R2`), kept low so light presses start smoothly.
const TRIGGER_DEADZONE: f64 = 0.06;
/// Pause after a zoom nudge finishes before dispatching the next sequential nudge.
const ZOOM_STEP_PAUSE: Duration = Duration::from_millis(40);
/// Minimum per-step zoom delta (matches Tail 2 `0.01x` HTTP zoom resolution).
const ZOOM_MIN_DELTA: f64 = 0.01;
/// Full-depression per-step zoom lookahead (`0.60x` at ~20 Hz keeps the lens at max motor speed).
const ZOOM_MAX_DELTA: f64 = 0.60;
/// Maximum HTTP zoom speed supported by Tail 2 firmware (`PUT /camera/sdk/ptz/zoom`).
const MAX_HTTP_ZOOM_SPEED: u8 = 10;
/// Backoff after a failed zoom/roll command (e.g. camera disconnected) so holding a
/// trigger or stick does not churn backend tasks.
const ERROR_RETRY_BACKOFF: Duration = Duration::from_millis(400);
/// Right-stick X deadzone for proportional roll-trim motion.
const ROLL_STICK_DEADZONE: f64 = 0.20;
/// Pause after a right-stick roll nudge finishes before dispatching the next step.
const ROLL_STEP_PAUSE: Duration = Duration::from_millis(50);
/// Discrete roll trim step size for `Start + D-Pad Left/Right` (degrees).
const ROLL_NUDGE_DEG: f64 = 0.5;

/// Live gamepad connection and control status exposed to the desktop UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GamepadStatus {
    /// Whether gamepad input processing is currently enabled.
    pub enabled: bool,
    /// Whether gamepad input is permitted while the desktop window is unfocused.
    pub background_input: bool,
    /// Whether the desktop window currently has focus (always `true` in `--headless` mode).
    pub window_focused: bool,
    /// Display name of the currently active connected controller, if any.
    pub active_name: Option<String>,
    /// Total number of connected gamepads currently seen by `gilrs`.
    pub connected_count: usize,
    /// Active temporary single-axis lock held via `L1` / `R1` bumpers, if any.
    pub bumper_lock: Option<AxisLock>,
    /// Initialization error message if `gilrs` could not start on this host.
    pub init_error: Option<String>,
}

impl Default for GamepadStatus {
    fn default() -> Self {
        Self {
            enabled: true,
            background_input: false,
            window_focused: true,
            active_name: None,
            connected_count: 0,
            bumper_lock: None,
            init_error: None,
        }
    }
}

/// Deadzone, response curve, and deadman configuration for analog stick pan/tilt jogs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StickConfig {
    /// Radial deadzone threshold (`0.0..0.95`, default `0.15`).
    pub deadzone: f64,
    /// Optional additional response curve exponent (`>= 1.0`, default `1.0` so `nadir-core`'s
    /// `JogMapping` `1.6` exponent remains the single response curve without double-shaping).
    pub curve_exponent: f64,
    /// Minimum dominant-axis output (`0.0..0.5`, default `0.16`) so any deflection past the
    /// radial deadzone — including 45° diagonals — clears `nadir-core`'s `0.10` per-axis
    /// deadzone and immediately produces non-zero speed (`>= 1`).
    pub min_output: f64,
    /// Deadman heartbeat interval while the stick is held off-center (`150ms` << core `600ms`).
    pub heartbeat_interval: Duration,
}

impl Default for StickConfig {
    fn default() -> Self {
        Self {
            deadzone: 0.15,
            curve_exponent: 1.0,
            min_output: 0.16,
            heartbeat_interval: Duration::from_millis(150),
        }
    }
}

impl StickConfig {
    /// Map raw analog stick coordinates (`-1.0..=1.0`, `+pan` = right, `+tilt` = up) under
    /// `axis_lock` into a deadzone-filtered, normalized jog vector.
    ///
    /// Applying `axis_lock` before the radial deadzone gives pure 1D response while locked
    /// so slight off-axis thumb drift never drags or offsets the unlocked axis. Scaling the
    /// output floor against the dominant unit component (`max(|dx|, |dy|)`) ensures even
    /// small diagonal deflections produce non-zero speed in `nadir-core::JogMapping`.
    pub fn map_stick(&self, raw_pan: f64, raw_tilt: f64, axis_lock: AxisLock) -> (f64, f64) {
        if !raw_pan.is_finite() || !raw_tilt.is_finite() {
            return (0.0, 0.0);
        }
        let clamped_pan = raw_pan.clamp(-1.0, 1.0);
        let clamped_tilt = raw_tilt.clamp(-1.0, 1.0);

        let (x, y) = match axis_lock {
            AxisLock::Free => (clamped_pan, clamped_tilt),
            AxisLock::PanOnly => (clamped_pan, 0.0),
            AxisLock::TiltOnly => (0.0, clamped_tilt),
        };

        let mag = (x * x + y * y).sqrt();
        let dz = self.deadzone.clamp(0.0, 0.95);
        if mag <= dz || mag == 0.0 {
            return (0.0, 0.0);
        }

        let dx = x / mag;
        let dy = y / mag;
        let dominant = dx.abs().max(dy.abs());
        let clamped_mag = mag.min(1.0);
        let t = ((clamped_mag - dz) / (1.0 - dz)).clamp(0.0, 1.0);
        let curved = t.powf(self.curve_exponent.max(1.0));
        let min_axis = self.min_output.clamp(0.0, 0.5);
        let effective_floor = if dominant > 0.0 {
            (min_axis / dominant).min(1.0)
        } else {
            min_axis
        };
        let out_mag = (effective_floor + curved * (1.0 - effective_floor)).clamp(0.0, 1.0);

        (dx * out_mag, dy * out_mag)
    }
}

/// Hardware-independent subset of gamepad buttons handled by Nadir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GamepadButton {
    South,
    East,
    West,
    North,
    LeftBumper,
    RightBumper,
    LeftTrigger,
    RightTrigger,
    Select,
    Start,
    LeftThumb,
    RightThumb,
    DPadUp,
    DPadDown,
    DPadLeft,
    DPadRight,
}

/// Hardware-independent subset of analog axes handled by Nadir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GamepadAxis {
    LeftStickX,
    LeftStickY,
    RightStickX,
}

/// Hardware-independent gamepad events consumed by [`GamepadProcessor`].
#[derive(Debug, Clone, PartialEq)]
pub enum GamepadInputEvent {
    Connected {
        id: usize,
        name: String,
    },
    Disconnected {
        id: usize,
    },
    AxisChanged {
        id: usize,
        axis: GamepadAxis,
        value: f64,
    },
    ButtonPressed {
        id: usize,
        button: GamepadButton,
    },
    ButtonReleased {
        id: usize,
        button: GamepadButton,
    },
    ButtonChanged {
        id: usize,
        button: GamepadButton,
        value: f64,
    },
}

/// High-level commands emitted by [`GamepadProcessor`] for the runtime to dispatch.
#[derive(Debug, Clone, PartialEq)]
pub enum GamepadAction {
    /// Send a continuous pan/tilt jog update under `GAMEPAD_CALLER_ID`.
    Jog {
        pan: f64,
        tilt: f64,
        axis_lock: AxisLock,
    },
    /// Stop active gimbal jog only if `GAMEPAD_CALLER_ID` owns it.
    StopJogIfOwner,
    /// Unconditional emergency stop (`Command::Stop`) triggered by the user (`B` / East).
    EmergencyStop,
    /// Update the latched single-axis lock mode (`Command::SetAxisLock`).
    SetAxisLock(AxisLock),
    /// Sequential proportional zoom nudge (`L2` / `R2`).
    ZoomNudge { delta: f64, speed: u8 },
    /// Halt an in-flight trigger zoom at the current ratio (always permitted past focus gates).
    BrakeZoom,
    /// Continuous proportional right-stick roll step (fast interactive HTTP update).
    RollStep { delta: f64 },
    /// Discrete verified roll trim nudge (`Start + D-Pad Left/Right`).
    RollNudge { delta: f64 },
    /// Set absolute roll trim angle (e.g. `0.0°` on `R3` / `Start + D-Pad Down`).
    SetRoll(f64),
    /// Cycle forward to the next saved shot (`A` / South).
    RecallNextShot,
    /// Cycle backward to the previous saved shot (`X` / West).
    RecallPrevShot,
    /// Directly recall the shot at 0-based `index` (`Select + D-Pad`).
    RecallShotByIndex(usize),
    /// Save the current camera pose as a new uniquely named shot (`Y` / North).
    SaveCurrentShot,
}

/// Cycle through `AxisLock` modes for the `L3` toggle button.
pub fn next_axis_lock(current: AxisLock) -> AxisLock {
    match current {
        AxisLock::Free => AxisLock::PanOnly,
        AxisLock::PanOnly => AxisLock::TiltOnly,
        AxisLock::TiltOnly => AxisLock::Free,
    }
}

/// Pick the next (or previous) shot ID in `shots` relative to `active_shot_id`, wrapping around.
pub fn select_cycle_shot(
    shots: &[Shot],
    active_shot_id: Option<Uuid>,
    forward: bool,
) -> Option<Uuid> {
    if shots.is_empty() {
        return None;
    }
    let next_idx = match active_shot_id.and_then(|id| shots.iter().position(|s| s.id == id)) {
        Some(idx) if forward => (idx + 1) % shots.len(),
        Some(idx) => (idx + shots.len() - 1) % shots.len(),
        None if forward => 0,
        None => shots.len() - 1,
    };
    Some(shots[next_idx].id)
}

/// Pick the shot ID at 0-based `index`, if one exists.
pub fn select_shot_by_index(shots: &[Shot], index: usize) -> Option<Uuid> {
    shots.get(index).map(|s| s.id)
}

/// Generate a collision-free shot name (`"Gamepad 1"`, `"Gamepad 2"`, ...) against existing shots.
pub fn next_gamepad_shot_name(shots: &[Shot]) -> String {
    let mut n: usize = 1;
    loop {
        let candidate = format!("Gamepad {n}");
        let taken = shots
            .iter()
            .any(|s| s.name.trim().eq_ignore_ascii_case(&candidate));
        if !taken {
            return candidate;
        }
        n += 1;
    }
}

/// Convert a raw `gilrs` trigger axis (`-1.0` resting .. `+1.0` full pull, such as Linux
/// fallback `ABS_Z`/`ABS_RZ`) into a normalized `[0.0, 1.0]` trigger value.
pub fn fallback_trigger_axis_value(raw_axis: f64) -> f64 {
    if !raw_axis.is_finite() {
        return 0.0;
    }
    ((raw_axis.clamp(-1.0, 1.0) + 1.0) * 0.5).clamp(0.0, 1.0)
}

/// Pure stateful processor turning raw controller events into Nadir actions.
#[derive(Debug)]
pub struct GamepadProcessor {
    stick_config: StickConfig,
    /// True when gamepad is both enabled and allowed by current window focus / background setting.
    input_active: bool,
    connected: BTreeMap<usize, String>,
    active_gamepad: Option<usize>,

    // Live input state for the currently active controller
    raw_pan: f64,
    raw_tilt: f64,
    raw_right_x: f64,
    left_trigger: f64,
    right_trigger: f64,
    left_trigger_analog: bool,
    right_trigger_analog: bool,
    left_bumper: bool,
    right_bumper: bool,
    select_held: bool,
    start_held: bool,
    /// Currently held plain D-pad directions ordered oldest -> newest so rolling between
    /// adjacent directions stays strictly single-axis (most recently pressed wins).
    dpad_held: Vec<GamepadButton>,

    // Jog & zoom tracking + safety latches
    jog_active: bool,
    zoom_active: bool,
    zoom_brake_pending: bool,
    last_jog_sent: Option<Instant>,
    last_jog_vector: Option<(f64, f64, AxisLock)>,
    suppress_stick_until_centered: bool,
    suppress_triggers_until_released: bool,

    // Sequential trigger-zoom and right-stick roll cooldowns
    last_zoom_finished: Option<(Instant, bool)>,
    last_roll_finished: Option<(Instant, bool)>,
}

impl GamepadProcessor {
    /// Create a new processor with the given [`StickConfig`].
    pub fn new(stick_config: StickConfig) -> Self {
        Self {
            stick_config,
            input_active: true,
            connected: BTreeMap::new(),
            active_gamepad: None,
            raw_pan: 0.0,
            raw_tilt: 0.0,
            raw_right_x: 0.0,
            left_trigger: 0.0,
            right_trigger: 0.0,
            left_trigger_analog: false,
            right_trigger_analog: false,
            left_bumper: false,
            right_bumper: false,
            select_held: false,
            start_held: false,
            dpad_held: Vec::new(),
            jog_active: false,
            zoom_active: false,
            zoom_brake_pending: false,
            last_jog_sent: None,
            last_jog_vector: None,
            suppress_stick_until_centered: false,
            suppress_triggers_until_released: false,
            last_zoom_finished: None,
            last_roll_finished: None,
        }
    }

    /// Snapshot of current gamepad status for the UI.
    pub fn status(&self) -> GamepadStatus {
        let active_name = self
            .active_gamepad
            .and_then(|id| self.connected.get(&id).cloned());
        GamepadStatus {
            enabled: self.input_active,
            background_input: false,
            window_focused: true,
            active_name,
            connected_count: self.connected.len(),
            bumper_lock: self.bumper_lock(),
            init_error: None,
        }
    }

    /// Returns the temporary bumper override lock (`L1` = Pan Only, `R1` = Tilt Only), if any.
    pub fn bumper_lock(&self) -> Option<AxisLock> {
        match (self.left_bumper, self.right_bumper) {
            (true, false) => Some(AxisLock::PanOnly),
            (false, true) => Some(AxisLock::TiltOnly),
            _ => None,
        }
    }

    /// Compute the effective axis lock combining held bumpers (`L1`/`R1`) with `base_lock`.
    /// Holding both bumpers leaves the user's latched `base_lock` intact.
    pub fn effective_axis_lock(&self, base_lock: AxisLock) -> AxisLock {
        match (self.left_bumper, self.right_bumper) {
            (true, false) => AxisLock::PanOnly,
            (false, true) => AxisLock::TiltOnly,
            (true, true) | (false, false) => base_lock,
        }
    }

    /// Compute the next linear proportional trigger zoom step `(delta, http_speed)` from `L2`/`R2`.
    ///
    /// Both the step size (`0.01x..=0.60x`) and camera HTTP zoom speed (`1..=10`) scale linearly
    /// with trigger depression so a light press zooms slowly and a full press runs at max speed.
    pub fn compute_zoom_step(&self) -> Option<(f64, u8)> {
        let l2 = shape_trigger(self.left_trigger);
        let r2 = shape_trigger(self.right_trigger);
        let net = r2 - l2;
        if net.abs() < 0.01 {
            return None;
        }
        let mag = net.abs().clamp(0.0, 1.0);
        let delta_mag = ((mag * ZOOM_MAX_DELTA).max(ZOOM_MIN_DELTA) * 100.0).round() / 100.0;
        let delta = delta_mag.copysign(net);
        let speed = (1.0 + mag * f64::from(MAX_HTTP_ZOOM_SPEED - 1))
            .round()
            .clamp(1.0, f64::from(MAX_HTTP_ZOOM_SPEED)) as u8;
        Some((delta, speed))
    }

    /// Compute the next proportional right-stick roll trim step (degrees, rounded to `0.1°`).
    ///
    /// Scales from `0.3°` just past deadzone up to `1.5°` at full deflection.
    pub fn compute_roll_step(&self) -> Option<f64> {
        let abs_x = self.raw_right_x.abs();
        if abs_x <= ROLL_STICK_DEADZONE {
            return None;
        }
        let t = ((abs_x - ROLL_STICK_DEADZONE) / (1.0 - ROLL_STICK_DEADZONE)).clamp(0.0, 1.0);
        let step_mag = ((0.3 + t * t * 1.2) * 10.0).round() / 10.0;
        Some(step_mag.copysign(self.raw_right_x))
    }

    /// Pure cardinal direction vector from the most recently pressed held D-pad button,
    /// or `(0.0, 0.0)` if none is held (never diagonal).
    fn dpad_vector(&self) -> (f64, f64) {
        match self.dpad_held.last().copied() {
            Some(GamepadButton::DPadUp) => (0.0, 1.0),
            Some(GamepadButton::DPadDown) => (0.0, -1.0),
            Some(GamepadButton::DPadLeft) => (-1.0, 0.0),
            Some(GamepadButton::DPadRight) => (1.0, 0.0),
            _ => (0.0, 0.0),
        }
    }

    fn request_zoom_brake_if_active(&mut self) {
        if self.zoom_active {
            self.zoom_active = false;
            self.zoom_brake_pending = true;
        }
    }

    /// Update whether gamepad input is active (combining UI enable toggle and window focus gate).
    /// Deactivating immediately stops any gamepad-owned jog and requires stick/triggers to return
    /// to neutral before rearming once active again.
    pub fn set_input_active(&mut self, active: bool) -> Vec<GamepadAction> {
        let mut actions = Vec::new();
        if self.input_active == active {
            return actions;
        }
        self.input_active = active;
        if !active {
            self.clear_jog_tracking();
            self.request_zoom_brake_if_active();
            self.suppress_stick_until_centered = true;
            self.suppress_triggers_until_released = true;
            actions.push(GamepadAction::StopJogIfOwner);
        }
        actions
    }

    /// Handle a gate epoch transition (e.g. a brief focus blur+refocus or disable+re-enable
    /// between poll ticks): stop any active jog and require neutral before rearming.
    pub fn on_gate_bumped(&mut self) -> Vec<GamepadAction> {
        self.clear_jog_tracking();
        self.request_zoom_brake_if_active();
        self.suppress_stick_until_centered = true;
        self.suppress_triggers_until_released = true;
        vec![GamepadAction::StopJogIfOwner]
    }

    /// Record completion of the in-flight trigger zoom command.
    pub fn notify_zoom_finished(&mut self, now: Instant, succeeded: bool) {
        if !succeeded {
            self.zoom_active = false;
            self.zoom_brake_pending = false;
        }
        self.last_zoom_finished = Some((now, succeeded));
    }

    /// Record completion of the in-flight right-stick roll command.
    pub fn notify_roll_finished(&mut self, now: Instant, succeeded: bool) {
        self.last_roll_finished = Some((now, succeeded));
    }

    /// Process a single [`GamepadInputEvent`], returning any immediate discrete actions.
    ///
    /// Continuous actions (stick jog, heartbeat, trigger zoom, roll repeat) are evaluated
    /// in [`Self::tick`] after draining a batch of events so simultaneous updates coalesce.
    pub fn handle_event(
        &mut self,
        event: GamepadInputEvent,
        base_lock: AxisLock,
    ) -> Vec<GamepadAction> {
        let mut actions = Vec::new();
        match event {
            GamepadInputEvent::Connected { id, name } => {
                self.connected.insert(id, name);
                if self.active_gamepad.is_none() {
                    self.active_gamepad = Some(id);
                }
            }
            GamepadInputEvent::Disconnected { id } => {
                self.connected.remove(&id);
                if self.active_gamepad == Some(id) {
                    self.request_zoom_brake_if_active();
                    self.reset_active_inputs();
                    self.clear_jog_tracking();
                    self.active_gamepad = self.connected.keys().next().copied();
                    // Defense-in-depth: always emit StopJogIfOwner when the active controller disconnects.
                    actions.push(GamepadAction::StopJogIfOwner);
                }
            }
            GamepadInputEvent::AxisChanged { id, axis, value } => {
                let sanitized = sanitize_axis(value);
                // Do not let a second off-center controller steal focus mid-jog via axis drift.
                let intentional = !self.jog_active && sanitized.abs() > self.stick_config.deadzone;
                if !self.accept_or_switch_active(id, intentional) {
                    return actions;
                }
                if self.active_gamepad != Some(id) {
                    return actions;
                }
                match axis {
                    GamepadAxis::LeftStickX => self.raw_pan = sanitized,
                    GamepadAxis::LeftStickY => self.raw_tilt = sanitized,
                    GamepadAxis::RightStickX => self.raw_right_x = sanitized,
                }
            }
            GamepadInputEvent::ButtonChanged { id, button, value } => {
                let sanitized = sanitize_trigger(value);
                let intentional = !self.jog_active
                    && matches!(
                        button,
                        GamepadButton::LeftTrigger | GamepadButton::RightTrigger
                    )
                    && sanitized > TRIGGER_DEADZONE;
                if !self.accept_or_switch_active(id, intentional) {
                    return actions;
                }
                if self.active_gamepad != Some(id) {
                    return actions;
                }
                match button {
                    GamepadButton::LeftTrigger => {
                        self.left_trigger_analog = true;
                        self.left_trigger = sanitized;
                    }
                    GamepadButton::RightTrigger => {
                        self.right_trigger_analog = true;
                        self.right_trigger = sanitized;
                    }
                    _ => {}
                }
            }
            GamepadInputEvent::ButtonReleased { id, button } => {
                if self.active_gamepad != Some(id) {
                    return actions;
                }
                match button {
                    GamepadButton::LeftBumper => self.left_bumper = false,
                    GamepadButton::RightBumper => self.right_bumper = false,
                    GamepadButton::LeftTrigger => self.left_trigger = 0.0,
                    GamepadButton::RightTrigger => self.right_trigger = 0.0,
                    GamepadButton::Select => self.select_held = false,
                    GamepadButton::Start => self.start_held = false,
                    GamepadButton::DPadUp
                    | GamepadButton::DPadDown
                    | GamepadButton::DPadLeft
                    | GamepadButton::DPadRight => {
                        self.dpad_held.retain(|&b| b != button);
                    }
                    _ => {}
                }
            }
            GamepadInputEvent::ButtonPressed { id, button } => {
                // Emergency stop (East/B) can always switch/stop; other buttons wait if another
                // controller is actively jogging only for stick/trigger — button presses take over.
                if !self.accept_or_switch_active(id, true) {
                    return actions;
                }
                if self.active_gamepad != Some(id) {
                    return actions;
                }
                match button {
                    GamepadButton::LeftBumper => {
                        self.left_bumper = true;
                        return actions;
                    }
                    GamepadButton::RightBumper => {
                        self.right_bumper = true;
                        return actions;
                    }
                    GamepadButton::LeftTrigger => {
                        if !self.left_trigger_analog && self.left_trigger == 0.0 {
                            self.left_trigger = 1.0;
                        }
                        return actions;
                    }
                    GamepadButton::RightTrigger => {
                        if !self.right_trigger_analog && self.right_trigger == 0.0 {
                            self.right_trigger = 1.0;
                        }
                        return actions;
                    }
                    GamepadButton::Select => {
                        self.select_held = true;
                        return actions;
                    }
                    GamepadButton::Start => {
                        self.start_held = true;
                        return actions;
                    }
                    GamepadButton::DPadUp
                    | GamepadButton::DPadDown
                    | GamepadButton::DPadLeft
                    | GamepadButton::DPadRight
                        if !self.select_held && !self.start_held =>
                    {
                        self.dpad_held.retain(|&b| b != button);
                        self.dpad_held.push(button);
                        return actions;
                    }
                    _ => {}
                }

                if !self.input_active {
                    return actions;
                }

                match button {
                    GamepadButton::East => {
                        // Emergency STOP always wins, brakes any in-flight zoom, and latches until neutral.
                        self.clear_jog_tracking();
                        self.request_zoom_brake_if_active();
                        self.suppress_stick_until_centered = true;
                        self.suppress_triggers_until_released = true;
                        actions.push(GamepadAction::EmergencyStop);
                    }
                    GamepadButton::LeftThumb => {
                        actions.push(GamepadAction::SetAxisLock(next_axis_lock(base_lock)));
                    }
                    GamepadButton::RightThumb => {
                        actions.push(GamepadAction::SetRoll(0.0));
                    }
                    GamepadButton::South => {
                        actions.push(GamepadAction::RecallNextShot);
                    }
                    GamepadButton::West => {
                        actions.push(GamepadAction::RecallPrevShot);
                    }
                    GamepadButton::North => {
                        actions.push(GamepadAction::SaveCurrentShot);
                    }
                    GamepadButton::DPadUp => {
                        if self.select_held {
                            actions.push(GamepadAction::RecallShotByIndex(0));
                        }
                    }
                    GamepadButton::DPadRight => {
                        if self.select_held {
                            actions.push(GamepadAction::RecallShotByIndex(1));
                        } else if self.start_held {
                            actions.push(GamepadAction::RollNudge {
                                delta: ROLL_NUDGE_DEG,
                            });
                        }
                    }
                    GamepadButton::DPadDown => {
                        if self.select_held {
                            actions.push(GamepadAction::RecallShotByIndex(2));
                        } else if self.start_held {
                            actions.push(GamepadAction::SetRoll(0.0));
                        }
                    }
                    GamepadButton::DPadLeft => {
                        if self.select_held {
                            actions.push(GamepadAction::RecallShotByIndex(3));
                        } else if self.start_held {
                            actions.push(GamepadAction::RollNudge {
                                delta: -ROLL_NUDGE_DEG,
                            });
                        }
                    }
                    GamepadButton::LeftBumper
                    | GamepadButton::RightBumper
                    | GamepadButton::LeftTrigger
                    | GamepadButton::RightTrigger
                    | GamepadButton::Select
                    | GamepadButton::Start => {}
                }
            }
        }
        actions
    }

    /// Evaluate continuous controls (analog stick jog + deadman heartbeat, trigger zoom,
    /// and right-stick roll trim) at timestamp `now`.
    pub fn tick(
        &mut self,
        now: Instant,
        base_lock: AxisLock,
        zoom_in_flight: bool,
        roll_in_flight: bool,
    ) -> Vec<GamepadAction> {
        let mut actions = Vec::new();
        if !self.input_active {
            if self.jog_active {
                self.clear_jog_tracking();
                actions.push(GamepadAction::StopJogIfOwner);
            }
            if self.zoom_brake_pending && !zoom_in_flight {
                self.zoom_brake_pending = false;
                actions.push(GamepadAction::BrakeZoom);
            }
            return actions;
        }

        // Release stick suppression only after both sticks and D-pad have returned to neutral.
        let (dpad_x, dpad_y) = self.dpad_vector();
        if self.suppress_stick_until_centered {
            let (p, t) = self
                .stick_config
                .map_stick(self.raw_pan, self.raw_tilt, AxisLock::Free);
            if p == 0.0
                && t == 0.0
                && dpad_x == 0.0
                && dpad_y == 0.0
                && self.raw_right_x.abs() <= ROLL_STICK_DEADZONE
            {
                self.suppress_stick_until_centered = false;
            }
        }

        // Release trigger suppression only after both triggers have returned below deadzone.
        if self.suppress_triggers_until_released
            && shape_trigger(self.left_trigger) == 0.0
            && shape_trigger(self.right_trigger) == 0.0
        {
            self.suppress_triggers_until_released = false;
        }

        // 1. Continuous pan/tilt jog from D-Pad hold (pure axis) or Left Stick
        let eff_lock = self.effective_axis_lock(base_lock);
        let (pan, tilt) = if self.suppress_stick_until_centered {
            (0.0, 0.0)
        } else if dpad_x != 0.0 || dpad_y != 0.0 {
            self.stick_config.map_stick(dpad_x, dpad_y, eff_lock)
        } else {
            self.stick_config
                .map_stick(self.raw_pan, self.raw_tilt, eff_lock)
        };

        if pan == 0.0 && tilt == 0.0 {
            if self.jog_active {
                self.clear_jog_tracking();
                actions.push(GamepadAction::StopJogIfOwner);
            }
        } else {
            let should_send = match (self.last_jog_sent, self.last_jog_vector) {
                (None, _) | (_, None) => true,
                (Some(last_at), Some((last_pan, last_tilt, last_lock))) => {
                    let elapsed = now.saturating_duration_since(last_at);
                    let lock_changed = last_lock != eff_lock;
                    let vec_changed = (pan - last_pan).abs() >= JOG_CHANGE_EPS
                        || (tilt - last_tilt).abs() >= JOG_CHANGE_EPS;
                    lock_changed
                        || (vec_changed && elapsed >= MIN_JOG_INTERVAL)
                        || elapsed >= self.stick_config.heartbeat_interval
                }
            };
            if should_send {
                self.jog_active = true;
                self.last_jog_sent = Some(now);
                self.last_jog_vector = Some((pan, tilt, eff_lock));
                actions.push(GamepadAction::Jog {
                    pan,
                    tilt,
                    axis_lock: eff_lock,
                });
            }
        }

        // 2. Sequential trigger zoom (L2 = out, R2 = in), braking promptly on trigger release
        //    or safety transitions (focus loss, disconnect, controller switch, emergency stop).
        if !zoom_in_flight {
            if !self.suppress_triggers_until_released
                && let Some((delta, speed)) = self.compute_zoom_step()
            {
                let ready = match self.last_zoom_finished {
                    None => true,
                    Some((finished_at, ok)) => {
                        let pause = if ok {
                            ZOOM_STEP_PAUSE
                        } else {
                            ERROR_RETRY_BACKOFF
                        };
                        now.saturating_duration_since(finished_at) >= pause
                    }
                };
                if ready {
                    self.zoom_active = true;
                    self.zoom_brake_pending = false;
                    actions.push(GamepadAction::ZoomNudge { delta, speed });
                }
            } else {
                self.request_zoom_brake_if_active();
                if self.zoom_brake_pending {
                    self.zoom_brake_pending = false;
                    actions.push(GamepadAction::BrakeZoom);
                }
            }
        }

        // 3. Sequential proportional right-stick roll trim
        if !self.suppress_stick_until_centered
            && !roll_in_flight
            && let Some(delta) = self.compute_roll_step()
        {
            let ready = match self.last_roll_finished {
                None => true,
                Some((finished_at, ok)) => {
                    let pause = if ok {
                        ROLL_STEP_PAUSE
                    } else {
                        ERROR_RETRY_BACKOFF
                    };
                    now.saturating_duration_since(finished_at) >= pause
                }
            };
            if ready {
                actions.push(GamepadAction::RollStep { delta });
            }
        }

        actions
    }

    fn accept_or_switch_active(&mut self, id: usize, intentional: bool) -> bool {
        if !self.connected.contains_key(&id) {
            return false;
        }
        match self.active_gamepad {
            Some(cur) if cur == id => true,
            None => {
                self.active_gamepad = Some(id);
                true
            }
            Some(_) if intentional => {
                // Switch active controller cleanly without carrying stale stick/modifier/zoom state.
                self.request_zoom_brake_if_active();
                self.reset_active_inputs();
                self.active_gamepad = Some(id);
                true
            }
            Some(_) => false,
        }
    }

    fn reset_active_inputs(&mut self) {
        self.raw_pan = 0.0;
        self.raw_tilt = 0.0;
        self.raw_right_x = 0.0;
        self.left_trigger = 0.0;
        self.right_trigger = 0.0;
        self.left_trigger_analog = false;
        self.right_trigger_analog = false;
        self.left_bumper = false;
        self.right_bumper = false;
        self.select_held = false;
        self.start_held = false;
        self.dpad_held.clear();
        self.zoom_active = false;
    }

    fn clear_jog_tracking(&mut self) {
        self.jog_active = false;
        self.last_jog_sent = None;
        self.last_jog_vector = None;
    }
}

fn sanitize_axis(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn sanitize_trigger(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn shape_trigger(raw: f64) -> f64 {
    let v = sanitize_trigger(raw);
    if v <= TRIGGER_DEADZONE {
        0.0
    } else {
        ((v - TRIGGER_DEADZONE) / (1.0 - TRIGGER_DEADZONE)).clamp(0.0, 1.0)
    }
}

fn map_gilrs_button(button: Button) -> Option<GamepadButton> {
    match button {
        Button::South => Some(GamepadButton::South),
        Button::East => Some(GamepadButton::East),
        Button::West => Some(GamepadButton::West),
        Button::North => Some(GamepadButton::North),
        Button::LeftTrigger => Some(GamepadButton::LeftBumper),
        Button::RightTrigger => Some(GamepadButton::RightBumper),
        Button::LeftTrigger2 => Some(GamepadButton::LeftTrigger),
        Button::RightTrigger2 => Some(GamepadButton::RightTrigger),
        Button::Select => Some(GamepadButton::Select),
        Button::Start => Some(GamepadButton::Start),
        Button::LeftThumb => Some(GamepadButton::LeftThumb),
        Button::RightThumb => Some(GamepadButton::RightThumb),
        Button::DPadUp => Some(GamepadButton::DPadUp),
        Button::DPadDown => Some(GamepadButton::DPadDown),
        Button::DPadLeft => Some(GamepadButton::DPadLeft),
        Button::DPadRight => Some(GamepadButton::DPadRight),
        _ => None,
    }
}

fn map_gilrs_axis(axis: Axis) -> Option<GamepadAxis> {
    match axis {
        Axis::LeftStickX => Some(GamepadAxis::LeftStickX),
        Axis::LeftStickY => Some(GamepadAxis::LeftStickY),
        Axis::RightStickX => Some(GamepadAxis::RightStickX),
        _ => None,
    }
}

/// Ensures any gamepad-owned jog is stopped on thread exit, including on a panic inside `gilrs`.
struct GamepadStopGuard(BackendHandle);

impl Drop for GamepadStopGuard {
    fn drop(&mut self) {
        self.0.stop_jog_if_owner(GAMEPAD_CALLER_ID);
    }
}

/// Owning handle for the dedicated `"nadir-gamepad"` OS polling thread.
pub struct GamepadRuntime {
    shutdown: Arc<AtomicBool>,
    backend: BackendHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl GamepadRuntime {
    /// Spawn the background gamepad polling thread. Never fails app startup if HID/gamepad
    /// initialization is unavailable on the host — instead records `init_error` in status.
    pub fn start(backend: BackendHandle) -> Self {
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_backend = backend.clone();

        let thread = match std::thread::Builder::new()
            .name("nadir-gamepad".to_owned())
            .spawn(move || {
                run_gamepad_thread(thread_backend, thread_shutdown);
            }) {
            Ok(handle) => Some(handle),
            Err(err) => {
                tracing::warn!("failed to spawn nadir-gamepad thread: {err}");
                backend.set_gamepad_status(GamepadStatus {
                    enabled: backend.is_gamepad_enabled(),
                    init_error: Some(format!("Failed to start gamepad thread: {err}")),
                    ..GamepadStatus::default()
                });
                None
            }
        };

        Self {
            shutdown,
            backend,
            thread,
        }
    }

    /// Stop any gamepad-owned jog immediately and join the polling OS thread cleanly.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        if !self.shutdown.swap(true, Ordering::AcqRel) {
            self.backend.stop_jog_if_owner(GAMEPAD_CALLER_ID);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for GamepadRuntime {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn run_gamepad_thread(backend: BackendHandle, shutdown: Arc<AtomicBool>) {
    // Guaranteed cleanup even if gilrs or anything in this thread panics.
    let _stop_guard = GamepadStopGuard(backend.clone());

    // Disable gilrs's built-in deadzone and Jitter filters:
    // - StickConfig owns deadzone/curve cleanly without double shaping.
    // - Jitter filtering happens in GamepadProcessor *after* neutral detection so a small
    //   release step (< 0.01) crossing the deadzone is never dropped and stuck moving.
    // Keep axis_dpad_to_button so hat-based D-pads map to standard DPad buttons.
    let (mut gilrs, gilrs_err) = match GilrsBuilder::new()
        .with_default_filters(false)
        .set_update_state(false)
        .build()
    {
        Ok(g) => (Some(g), None),
        Err(err) => {
            tracing::warn!("gilrs gamepad initialization unavailable: {err}");
            (None, Some(err.to_string()))
        }
    };

    let (mut steam, steam_err) = match SteamControllerManager::new() {
        Ok(mgr) => (Some(mgr), None),
        Err(err) => {
            tracing::warn!("Steam Controller HID initialization unavailable: {err}");
            (None, Some(err.to_string()))
        }
    };

    if gilrs.is_none() && steam.is_none() {
        let detail = gilrs_err
            .or(steam_err)
            .unwrap_or_else(|| "no controller backend available".to_owned());
        backend.set_gamepad_status(GamepadStatus {
            enabled: backend.is_gamepad_enabled(),
            init_error: Some(format!("Gamepad unavailable: {detail}")),
            ..GamepadStatus::default()
        });
        return;
    }

    let mut processor = GamepadProcessor::new(StickConfig::default());
    let mut last_published_status: Option<GamepadStatus> = None;
    let (mut last_input_active, mut last_gate_epoch) = backend.gamepad_gate_state();
    let _ = processor.set_input_active(last_input_active);
    let mut zoom_in_flight: Option<oneshot::Receiver<std::result::Result<(), CommandError>>> = None;
    let mut roll_in_flight: Option<oneshot::Receiver<std::result::Result<(), CommandError>>> = None;
    let mut steam_events: Vec<GamepadInputEvent> = Vec::new();

    // Seed any controllers already connected before Nadir launched (Linux/Windows).
    let hid_handles_triton = steam.is_some();
    if let Some(g) = gilrs.as_ref() {
        let preconnected: Vec<(usize, String)> = g
            .gamepads()
            .filter(|(_, gp)| {
                gp.is_connected() && !(hid_handles_triton && is_gilrs_triton_gamepad(gp))
            })
            .map(|(id, gp)| (usize::from(id), gp.name().to_owned()))
            .collect();
        for (id, name) in preconnected {
            tracing::info!("gamepad detected at startup: {name} (id={id})");
            let _ =
                processor.handle_event(GamepadInputEvent::Connected { id, name }, AxisLock::Free);
        }
    }

    if let Some(mgr) = steam.as_mut() {
        steam_events.clear();
        mgr.poll(Instant::now(), last_input_active, &mut steam_events);
        for ev in steam_events.drain(..) {
            if let GamepadInputEvent::Connected { id, ref name } = ev {
                tracing::info!("Steam Controller detected at startup: {name} (id={id})");
            }
            let _ = processor.handle_event(ev, AxisLock::Free);
        }
    }

    let gilrs_notice = gilrs_err
        .as_deref()
        .map(|err| format!("Standard gamepads unavailable: {err}"));

    publish_status_if_changed(
        &backend,
        &processor,
        steam
            .as_ref()
            .and_then(SteamControllerManager::permission_hint)
            .or(gilrs_notice.as_deref()),
        &mut last_published_status,
    );

    while !shutdown.load(Ordering::Acquire) {
        let poll_timeout = if steam
            .as_ref()
            .is_some_and(SteamControllerManager::has_connected_devices)
        {
            HID_ACTIVE_POLL_TIMEOUT
        } else {
            POLL_TIMEOUT
        };

        // Poll the first gilrs event with a short blocking timeout so we stay responsive to
        // Steam Controller HID reports, deadman heartbeats, focus loss, and clean shutdown.
        let first = if let Some(g) = gilrs.as_mut() {
            g.next_event_blocking(Some(poll_timeout))
                .filter_ev(&axis_dpad_to_button, g)
        } else {
            std::thread::sleep(poll_timeout);
            None
        };

        if shutdown.load(Ordering::Acquire) {
            break;
        }

        // Sync enablement, focus gate, and gate epoch before processing new events.
        let (input_active, gate_epoch) = backend.gamepad_gate_state();
        if gate_epoch != last_gate_epoch {
            last_gate_epoch = gate_epoch;
            for action in processor.on_gate_bumped() {
                dispatch_action(
                    &backend,
                    gate_epoch,
                    action,
                    &mut zoom_in_flight,
                    &mut roll_in_flight,
                );
            }
        }
        if input_active != last_input_active {
            last_input_active = input_active;
            for action in processor.set_input_active(input_active) {
                dispatch_action(
                    &backend,
                    gate_epoch,
                    action,
                    &mut zoom_in_flight,
                    &mut roll_in_flight,
                );
            }
        }

        // Track latched axis_lock locally across the batch so multiple L3 presses advance cleanly.
        let mut batch_base_lock = backend.axis_lock();

        // Drain the first gilrs event plus up to MAX_EVENTS_PER_TICK queued events in a single batch.
        if let Some(g) = gilrs.as_mut() {
            let mut next_ev = first;
            let mut drained = 0usize;
            while let Some(ev) = next_ev {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if !ev.is_dropped() {
                    g.update(&ev);
                    let gp = g.gamepad(ev.id);
                    if hid_handles_triton && is_gilrs_triton_gamepad(&gp) {
                        drained += 1;
                        if drained >= MAX_EVENTS_PER_TICK {
                            break;
                        }
                        next_ev = g.next_event().filter_ev(&axis_dpad_to_button, g);
                        continue;
                    }
                    if let Some(mapped) = convert_gilrs_event(g, ev) {
                        if let GamepadInputEvent::Connected { id, ref name } = mapped {
                            tracing::info!("gamepad connected: {name} (id={id})");
                        } else if let GamepadInputEvent::Disconnected { id } = mapped {
                            tracing::info!("gamepad disconnected (id={id})");
                        }
                        for action in processor.handle_event(mapped, batch_base_lock) {
                            if let GamepadAction::SetAxisLock(next_lock) = action {
                                batch_base_lock = next_lock;
                            }
                            dispatch_action(
                                &backend,
                                gate_epoch,
                                action,
                                &mut zoom_in_flight,
                                &mut roll_in_flight,
                            );
                        }
                    }
                }
                drained += 1;
                if drained >= MAX_EVENTS_PER_TICK {
                    break;
                }
                next_ev = g.next_event().filter_ev(&axis_dpad_to_button, g);
            }
        }

        if shutdown.load(Ordering::Acquire) {
            break;
        }

        // Poll direct HID Steam Controllers and feed events into the same processor pipeline.
        if let Some(mgr) = steam.as_mut() {
            steam_events.clear();
            mgr.poll(Instant::now(), input_active, &mut steam_events);
            for mapped in steam_events.drain(..) {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if let GamepadInputEvent::Connected { id, ref name } = mapped {
                    tracing::info!("Steam Controller connected: {name} (id={id})");
                } else if let GamepadInputEvent::Disconnected { id } = mapped {
                    tracing::info!("Steam Controller disconnected (id={id})");
                }
                for action in processor.handle_event(mapped, batch_base_lock) {
                    if let GamepadAction::SetAxisLock(next_lock) = action {
                        batch_base_lock = next_lock;
                    }
                    dispatch_action(
                        &backend,
                        gate_epoch,
                        action,
                        &mut zoom_in_flight,
                        &mut roll_in_flight,
                    );
                }
            }
        }

        if shutdown.load(Ordering::Acquire) {
            break;
        }

        let now = Instant::now();

        // Poll sequential zoom/roll completion without blocking the gamepad loop.
        if let Some(rx) = zoom_in_flight.as_mut() {
            match rx.try_recv() {
                Ok(res) => {
                    zoom_in_flight = None;
                    processor.notify_zoom_finished(now, res.is_ok());
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    zoom_in_flight = None;
                    processor.notify_zoom_finished(now, false);
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = roll_in_flight.as_mut() {
            match rx.try_recv() {
                Ok(res) => {
                    roll_in_flight = None;
                    processor.notify_roll_finished(now, res.is_ok());
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    roll_in_flight = None;
                    processor.notify_roll_finished(now, false);
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }

        let tick_actions = processor.tick(
            now,
            batch_base_lock,
            zoom_in_flight.is_some(),
            roll_in_flight.is_some(),
        );
        for action in tick_actions {
            dispatch_action(
                &backend,
                gate_epoch,
                action,
                &mut zoom_in_flight,
                &mut roll_in_flight,
            );
        }

        publish_status_if_changed(
            &backend,
            &processor,
            steam
                .as_ref()
                .and_then(SteamControllerManager::permission_hint)
                .or(gilrs_notice.as_deref()),
            &mut last_published_status,
        );
    }
}

fn is_gilrs_triton_gamepad(gp: &gilrs::Gamepad<'_>) -> bool {
    matches!(
        (gp.vendor_id(), gp.product_id()),
        (Some(vid), Some(pid)) if is_triton_product(vid, pid)
    )
}

fn convert_gilrs_event(gilrs: &gilrs::Gilrs, ev: gilrs::Event) -> Option<GamepadInputEvent> {
    let id = usize::from(ev.id);
    match ev.event {
        EventType::Connected => {
            let name = gilrs.gamepad(ev.id).name().to_owned();
            Some(GamepadInputEvent::Connected { id, name })
        }
        EventType::Disconnected => Some(GamepadInputEvent::Disconnected { id }),
        EventType::AxisChanged(axis, val, _) => {
            if let Some(mapped) = map_gilrs_axis(axis) {
                return Some(GamepadInputEvent::AxisChanged {
                    id,
                    axis: mapped,
                    value: f64::from(val),
                });
            }
            // Fallback for unmapped Linux evdev controllers exposing ABS_Z / ABS_RZ as LeftZ / RightZ
            // instead of LeftTrigger2 / RightTrigger2.
            let gp = gilrs.gamepad(ev.id);
            match axis {
                Axis::LeftZ if gp.button_code(Button::LeftTrigger2).is_none() => {
                    Some(GamepadInputEvent::ButtonChanged {
                        id,
                        button: GamepadButton::LeftTrigger,
                        value: fallback_trigger_axis_value(f64::from(val)),
                    })
                }
                Axis::RightZ if gp.button_code(Button::RightTrigger2).is_none() => {
                    Some(GamepadInputEvent::ButtonChanged {
                        id,
                        button: GamepadButton::RightTrigger,
                        value: fallback_trigger_axis_value(f64::from(val)),
                    })
                }
                _ => None,
            }
        }
        EventType::ButtonPressed(btn, _) => map_gilrs_button(btn).map(|mapped| {
            // For analog triggers on gilrs controllers, preserve any fractional reading instead of
            // letting a digital ButtonPressed threshold spike zoom to 100%.
            if matches!(
                mapped,
                GamepadButton::LeftTrigger | GamepadButton::RightTrigger
            ) && let Some(data) = gilrs.gamepad(ev.id).button_data(btn)
            {
                let v = f64::from(data.value());
                if v > 0.0 && v < 1.0 {
                    return GamepadInputEvent::ButtonChanged {
                        id,
                        button: mapped,
                        value: v,
                    };
                }
            }
            GamepadInputEvent::ButtonPressed { id, button: mapped }
        }),
        EventType::ButtonReleased(btn, _) => map_gilrs_button(btn)
            .map(|mapped| GamepadInputEvent::ButtonReleased { id, button: mapped }),
        EventType::ButtonChanged(btn, val, _) => {
            map_gilrs_button(btn).map(|mapped| GamepadInputEvent::ButtonChanged {
                id,
                button: mapped,
                value: f64::from(val),
            })
        }
        _ => None,
    }
}

fn publish_status_if_changed(
    backend: &BackendHandle,
    processor: &GamepadProcessor,
    permission_hint: Option<&str>,
    last: &mut Option<GamepadStatus>,
) {
    let mut status = processor.status();
    if status.active_name.is_none() {
        status.init_error = permission_hint.map(str::to_owned);
    }
    if last.as_ref() != Some(&status) {
        backend.set_gamepad_status(status.clone());
        *last = Some(status);
    }
}

fn dispatch_action(
    backend: &BackendHandle,
    gate_epoch: u64,
    action: GamepadAction,
    zoom_in_flight: &mut Option<oneshot::Receiver<std::result::Result<(), CommandError>>>,
    roll_in_flight: &mut Option<oneshot::Receiver<std::result::Result<(), CommandError>>>,
) {
    match action {
        GamepadAction::Jog {
            pan,
            tilt,
            axis_lock,
        } => {
            // Use dispatch_gamepad_command (with reply + gate_epoch) so disconnected heartbeats
            // do not spam the UI banner and stale jogs cannot slip past disable/focus loss.
            drop(backend.dispatch_gamepad_command(
                gate_epoch,
                Command::Jog {
                    pan,
                    tilt,
                    axis_lock: Some(axis_lock),
                },
            ));
        }
        GamepadAction::StopJogIfOwner => {
            backend.stop_jog_if_owner(GAMEPAD_CALLER_ID);
        }
        GamepadAction::EmergencyStop => {
            backend.send_gamepad_command(gate_epoch, Command::Stop);
        }
        GamepadAction::SetAxisLock(axis_lock) => {
            backend.send_gamepad_command(gate_epoch, Command::SetAxisLock { axis_lock });
        }
        GamepadAction::ZoomNudge { delta, speed } => {
            let rx = backend.dispatch_gamepad_command(
                gate_epoch,
                Command::Nudge {
                    axis: NudgeAxis::Zoom,
                    delta,
                    speed: Some(speed),
                },
            );
            *zoom_in_flight = Some(rx);
        }
        GamepadAction::BrakeZoom => {
            let rx = backend.dispatch_gamepad_command(
                gate_epoch,
                Command::Nudge {
                    axis: NudgeAxis::Zoom,
                    delta: 0.0,
                    speed: Some(MAX_HTTP_ZOOM_SPEED),
                },
            );
            *zoom_in_flight = Some(rx);
        }
        GamepadAction::RollStep { delta } => {
            let rx = backend.dispatch_gamepad_roll_step(gate_epoch, delta);
            *roll_in_flight = Some(rx);
        }
        GamepadAction::RollNudge { delta } => {
            let rx = backend.dispatch_gamepad_command(
                gate_epoch,
                Command::Nudge {
                    axis: NudgeAxis::Roll,
                    delta,
                    speed: None,
                },
            );
            *roll_in_flight = Some(rx);
        }
        GamepadAction::SetRoll(angle) => {
            backend.send_gamepad_command(gate_epoch, Command::SetRoll { angle });
        }
        GamepadAction::RecallNextShot => {
            let snap = backend.snapshot();
            if let Some(id) = select_cycle_shot(&snap.shots, snap.active_shot_id, true) {
                backend.send_gamepad_command(
                    gate_epoch,
                    Command::RecallShot {
                        id,
                        speed: None,
                        apply_image_settings: None,
                    },
                );
            }
        }
        GamepadAction::RecallPrevShot => {
            let snap = backend.snapshot();
            if let Some(id) = select_cycle_shot(&snap.shots, snap.active_shot_id, false) {
                backend.send_gamepad_command(
                    gate_epoch,
                    Command::RecallShot {
                        id,
                        speed: None,
                        apply_image_settings: None,
                    },
                );
            }
        }
        GamepadAction::RecallShotByIndex(index) => {
            let snap = backend.snapshot();
            if let Some(id) = select_shot_by_index(&snap.shots, index) {
                backend.send_gamepad_command(
                    gate_epoch,
                    Command::RecallShot {
                        id,
                        speed: None,
                        apply_image_settings: None,
                    },
                );
            }
        }
        GamepadAction::SaveCurrentShot => {
            let snap = backend.snapshot();
            let name = next_gamepad_shot_name(&snap.shots);
            backend.send_gamepad_command(
                gate_epoch,
                Command::SaveShot {
                    name,
                    include_image_settings: false,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nadir_core::{AxisLock as CoreAxisLock, JogInput, JogMapping};

    fn make_shot(name: &str) -> Shot {
        Shot {
            id: Uuid::new_v4(),
            name: name.to_owned(),
            camera_id: None,
            pan_deg: 0.0,
            tilt_deg: -45.0,
            zoom: 1.0,
            roll_bias: 0.0,
            roll_joint_deg: None,
            roll_encoder_trim: None,
            exposure: None,
            white_balance: None,
            focus: None,
            linked_poses: Vec::new(),
        }
    }

    fn connected_processor() -> GamepadProcessor {
        let mut p = GamepadProcessor::new(StickConfig::default());
        let actions = p.handle_event(
            GamepadInputEvent::Connected {
                id: 0,
                name: "Test Pad".to_owned(),
            },
            AxisLock::Free,
        );
        assert!(actions.is_empty());
        p
    }

    #[test]
    fn stick_deadzone_curve_clamping_and_core_composition() {
        let cfg = StickConfig::default();
        let core_map = JogMapping::default();

        // Inside deadzone (including diagonal within radius 0.15) -> zero.
        assert_eq!(cfg.map_stick(0.0, 0.0, AxisLock::Free), (0.0, 0.0));
        assert_eq!(cfg.map_stick(0.15, 0.0, AxisLock::Free), (0.0, 0.0));
        assert_eq!(cfg.map_stick(0.10, 0.10, AxisLock::Free), (0.0, 0.0));

        // Non-finite inputs fail closed to zero.
        assert_eq!(cfg.map_stick(f64::NAN, 0.5, AxisLock::Free), (0.0, 0.0));
        assert_eq!(
            cfg.map_stick(0.5, f64::INFINITY, AxisLock::Free),
            (0.0, 0.0)
        );

        // Monotonic response outside deadzone, ending at 1.0.
        let (p_low, _) = cfg.map_stick(0.20, 0.0, AxisLock::Free);
        let (p_mid, _) = cfg.map_stick(0.55, 0.0, AxisLock::Free);
        let (p_full, _) = cfg.map_stick(1.0, 0.0, AxisLock::Free);
        assert!(p_low >= cfg.min_output);
        assert!(p_low < p_mid);
        assert!(p_mid < p_full);
        assert!((p_full - 1.0).abs() < 1e-9);

        // Composed with nadir-core JogMapping: every deflection just past radial deadzone
        // (including 45° diagonal (0.11, 0.11)) produces non-zero camera speed, and mid-stick
        // isn't overly crushed by double shaping.
        for angle_deg in (0..360).step_by(15) {
            let rad = f64::from(angle_deg).to_radians();
            let (pan, tilt) = cfg.map_stick(rad.cos() * 0.155, rad.sin() * 0.155, AxisLock::Free);
            assert!(pan != 0.0 || tilt != 0.0);
            let speeds = core_map
                .map_speeds(JogInput { pan, tilt }, CoreAxisLock::Free)
                .unwrap();
            assert_ne!(
                speeds,
                (0, 0),
                "angle {angle_deg}° produced zero core speed for ({pan}, {tilt})"
            );
        }
        let (diag_pan, diag_tilt) = cfg.map_stick(0.11, 0.11, AxisLock::Free);
        let diag_speeds = core_map
            .map_speeds(
                JogInput {
                    pan: diag_pan,
                    tilt: diag_tilt,
                },
                CoreAxisLock::Free,
            )
            .unwrap();
        assert_ne!(diag_speeds, (0, 0));

        // Optional custom curve_exponent > 1.0 bends mid-stick sub-linearly.
        let curved_cfg = StickConfig {
            curve_exponent: 1.6,
            ..StickConfig::default()
        };
        let (curved_mid, _) = curved_cfg.map_stick(0.55, 0.0, AxisLock::Free);
        assert!(curved_mid < p_mid);

        // Diagonal corner (1.0, 1.0) is normalized onto the unit circle.
        let (dx, dy) = cfg.map_stick(1.0, 1.0, AxisLock::Free);
        assert!(((dx * dx + dy * dy).sqrt() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn small_release_crossing_deadzone_by_less_than_0_01_stops_immediately() {
        let mut p = connected_processor();
        let t0 = Instant::now();

        // Barely above 0.15 deadzone -> starts jog.
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::LeftStickX,
                value: 0.154,
            },
            AxisLock::Free,
        );
        assert!(matches!(
            p.tick(t0, AxisLock::Free, false, false).as_slice(),
            [GamepadAction::Jog { .. }]
        ));

        // Final axis drop of 0.007 (< 0.01) crosses inside deadzone -> MUST emit StopJogIfOwner!
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::LeftStickX,
                value: 0.147,
            },
            AxisLock::Free,
        );
        assert_eq!(
            p.tick(t0 + Duration::from_millis(10), AxisLock::Free, false, false),
            vec![GamepadAction::StopJogIfOwner]
        );
    }

    #[test]
    fn axis_lock_bumpers_and_pure_1d_deadzone() {
        let mut p = connected_processor();
        let t0 = Instant::now();

        // Deflect stick diagonally, with slight pan inside deadzone and large tilt.
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::LeftStickX,
                value: 0.08,
            },
            AxisLock::Free,
        );
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::LeftStickY,
                value: 0.80,
            },
            AxisLock::Free,
        );

        // Hold L1 -> PanOnly: tilt is zeroed first, so pan=0.08 is within deadzone -> no jog!
        p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::LeftBumper,
            },
            AxisLock::Free,
        );
        assert_eq!(p.bumper_lock(), Some(AxisLock::PanOnly));
        assert_eq!(p.effective_axis_lock(AxisLock::Free), AxisLock::PanOnly);
        assert!(p.tick(t0, AxisLock::Free, false, false).is_empty());

        // Now push pan outside deadzone while holding L1 -> pure pan jog.
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::LeftStickX,
                value: 0.70,
            },
            AxisLock::Free,
        );
        let actions = p.tick(t0, AxisLock::Free, false, false);
        assert_eq!(actions.len(), 1);
        match actions[0] {
            GamepadAction::Jog {
                pan,
                tilt,
                axis_lock,
            } => {
                assert!(pan > 0.0);
                assert_eq!(tilt, 0.0);
                assert_eq!(axis_lock, AxisLock::PanOnly);
            }
            ref other => panic!("expected PanOnly Jog, got {other:?}"),
        }

        // Release L1 and hold R1 -> TiltOnly immediately updates jog with zero pan.
        p.handle_event(
            GamepadInputEvent::ButtonReleased {
                id: 0,
                button: GamepadButton::LeftBumper,
            },
            AxisLock::Free,
        );
        p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::RightBumper,
            },
            AxisLock::Free,
        );
        assert_eq!(p.bumper_lock(), Some(AxisLock::TiltOnly));
        let actions = p.tick(t0 + Duration::from_millis(5), AxisLock::Free, false, false);
        assert_eq!(actions.len(), 1);
        match actions[0] {
            GamepadAction::Jog {
                pan,
                tilt,
                axis_lock,
            } => {
                assert_eq!(pan, 0.0);
                assert!(tilt > 0.0);
                assert_eq!(axis_lock, AxisLock::TiltOnly);
            }
            ref other => panic!("expected TiltOnly Jog, got {other:?}"),
        }

        // Holding both bumpers preserves the user's latched base_lock.
        p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::LeftBumper,
            },
            AxisLock::Free,
        );
        assert_eq!(p.effective_axis_lock(AxisLock::PanOnly), AxisLock::PanOnly);
        assert_eq!(p.effective_axis_lock(AxisLock::Free), AxisLock::Free);

        // L3 cycles persistent base axis lock.
        let l3 = p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::LeftThumb,
            },
            AxisLock::PanOnly,
        );
        assert_eq!(l3, vec![GamepadAction::SetAxisLock(AxisLock::TiltOnly)]);
    }

    #[test]
    fn deadman_heartbeat_and_guaranteed_stop_on_release() {
        let mut p = connected_processor();
        let t0 = Instant::now();

        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::LeftStickX,
                value: 0.6,
            },
            AxisLock::Free,
        );

        // Initial deflection sends Jog immediately.
        let a0 = p.tick(t0, AxisLock::Free, false, false);
        assert!(matches!(a0.as_slice(), [GamepadAction::Jog { .. }]));

        // Before heartbeat interval with unchanged stick -> no spam.
        assert!(
            p.tick(t0 + Duration::from_millis(80), AxisLock::Free, false, false)
                .is_empty()
        );

        // At heartbeat interval (150ms) -> deadman refresh emitted.
        let a_hb = p.tick(
            t0 + Duration::from_millis(150),
            AxisLock::Free,
            false,
            false,
        );
        assert!(matches!(a_hb.as_slice(), [GamepadAction::Jog { .. }]));

        // Release stick back inside deadzone -> immediate StopJogIfOwner.
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::LeftStickX,
                value: 0.04,
            },
            AxisLock::Free,
        );
        let a_stop = p.tick(
            t0 + Duration::from_millis(160),
            AxisLock::Free,
            false,
            false,
        );
        assert_eq!(a_stop, vec![GamepadAction::StopJogIfOwner]);

        // Subsequent centered ticks do not emit redundant stops.
        assert!(
            p.tick(
                t0 + Duration::from_millis(320),
                AxisLock::Free,
                false,
                false
            )
            .is_empty()
        );
    }

    #[test]
    fn trigger_zoom_analog_digital_fallback_and_immediate_stop() {
        let mut p = connected_processor();
        let t0 = Instant::now();

        // Fallback trigger axis (-1.0 resting .. +1.0 full pull).
        assert_eq!(fallback_trigger_axis_value(-1.0), 0.0);
        assert!((fallback_trigger_axis_value(0.0) - 0.5).abs() < 1e-9);
        assert_eq!(fallback_trigger_axis_value(1.0), 1.0);
        assert_eq!(fallback_trigger_axis_value(f64::NAN), 0.0);

        // Within trigger deadzone -> no zoom.
        p.handle_event(
            GamepadInputEvent::ButtonChanged {
                id: 0,
                button: GamepadButton::RightTrigger,
                value: 0.05,
            },
            AxisLock::Free,
        );
        assert!(p.tick(t0, AxisLock::Free, false, false).is_empty());

        // Digital ButtonPressed on an already-analog trigger must NOT spike to 100%.
        p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::RightTrigger,
            },
            AxisLock::Free,
        );
        assert!(p.tick(t0, AxisLock::Free, false, false).is_empty());

        // Light trigger press -> slow zoom (small delta, low speed).
        p.handle_event(
            GamepadInputEvent::ButtonChanged {
                id: 0,
                button: GamepadButton::RightTrigger,
                value: 0.15,
            },
            AxisLock::Free,
        );
        let a_light = p.tick(t0, AxisLock::Free, false, false);
        let (d_light, spd_light) = match a_light.as_slice() {
            [GamepadAction::ZoomNudge { delta, speed }] => (*delta, *speed),
            other => panic!("expected light ZoomNudge, got {other:?}"),
        };
        assert!(d_light > 0.0 && d_light <= 0.10);
        assert!(spd_light <= 2);
        p.notify_zoom_finished(t0 + Duration::from_millis(10), true);

        // Pull R2 halfway -> linearly faster than light press and roughly half of full press.
        p.handle_event(
            GamepadInputEvent::ButtonChanged {
                id: 0,
                button: GamepadButton::RightTrigger,
                value: 0.53,
            },
            AxisLock::Free,
        );
        let a1 = p.tick(t0 + Duration::from_millis(60), AxisLock::Free, false, false);
        let (d_half, spd_half) = match a1.as_slice() {
            [GamepadAction::ZoomNudge { delta, speed }] => (*delta, *speed),
            other => panic!("expected ZoomNudge, got {other:?}"),
        };
        assert!(d_half > d_light);
        assert!(spd_half > spd_light);

        // While a zoom command is in flight, no second command is queued.
        assert!(
            p.tick(t0 + Duration::from_millis(100), AxisLock::Free, true, false)
                .is_empty()
        );

        // Command finishes at t0 + 100ms; before ZOOM_STEP_PAUSE (40ms) -> still waiting.
        p.notify_zoom_finished(t0 + Duration::from_millis(100), true);
        assert!(
            p.tick(
                t0 + Duration::from_millis(120),
                AxisLock::Free,
                false,
                false
            )
            .is_empty()
        );

        // Pull R2 to 1.0 and pass pause -> linear full step at full camera zoom speed (10).
        p.handle_event(
            GamepadInputEvent::ButtonChanged {
                id: 0,
                button: GamepadButton::RightTrigger,
                value: 1.0,
            },
            AxisLock::Free,
        );
        let a2 = p.tick(
            t0 + Duration::from_millis(150),
            AxisLock::Free,
            false,
            false,
        );
        let (d_full, spd_full) = match a2.as_slice() {
            [GamepadAction::ZoomNudge { delta, speed }] => (*delta, *speed),
            other => panic!("expected full ZoomNudge, got {other:?}"),
        };
        assert!(d_full > d_half);
        assert!(((d_half / d_full) - 0.5).abs() < 0.05);
        assert!(spd_full > spd_half);
        assert_eq!(spd_full, MAX_HTTP_ZOOM_SPEED);

        // Pressing both L2 and R2 equally cancels out -> emits one braking stop, then stays idle.
        p.handle_event(
            GamepadInputEvent::ButtonChanged {
                id: 0,
                button: GamepadButton::LeftTrigger,
                value: 1.0,
            },
            AxisLock::Free,
        );
        p.notify_zoom_finished(t0 + Duration::from_millis(200), true);
        assert_eq!(
            p.tick(
                t0 + Duration::from_millis(210),
                AxisLock::Free,
                false,
                false
            ),
            vec![GamepadAction::BrakeZoom]
        );
        p.notify_zoom_finished(t0 + Duration::from_millis(220), true);
        assert!(
            p.tick(
                t0 + Duration::from_millis(300),
                AxisLock::Free,
                false,
                false
            )
            .is_empty()
        );

        // Release R2 while keeping L2 pressed -> negative zoom out at full speed.
        p.handle_event(
            GamepadInputEvent::ButtonChanged {
                id: 0,
                button: GamepadButton::RightTrigger,
                value: 0.0,
            },
            AxisLock::Free,
        );
        let a_out = p.tick(
            t0 + Duration::from_millis(300),
            AxisLock::Free,
            false,
            false,
        );
        assert!(matches!(
            a_out.as_slice(),
            [GamepadAction::ZoomNudge { delta, speed }] if *delta < 0.0 && *speed == MAX_HTTP_ZOOM_SPEED
        ));

        // Releasing L2 emits one braking stop and then zero queued nudges.
        p.handle_event(
            GamepadInputEvent::ButtonReleased {
                id: 0,
                button: GamepadButton::LeftTrigger,
            },
            AxisLock::Free,
        );
        p.notify_zoom_finished(t0 + Duration::from_millis(350), true);
        assert_eq!(
            p.tick(
                t0 + Duration::from_millis(360),
                AxisLock::Free,
                false,
                false
            ),
            vec![GamepadAction::BrakeZoom]
        );
        p.notify_zoom_finished(t0 + Duration::from_millis(370), true);
        assert!(
            p.tick(
                t0 + Duration::from_millis(500),
                AxisLock::Free,
                false,
                false
            )
            .is_empty()
        );

        // Digital-only trigger press on a fresh controller (no ButtonChanged ever seen) still works.
        let mut p_digital = connected_processor();
        p_digital.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::RightTrigger,
            },
            AxisLock::Free,
        );
        assert!(matches!(
            p_digital
                .tick(
                    t0 + Duration::from_millis(520),
                    AxisLock::Free,
                    false,
                    false
                )
                .as_slice(),
            [GamepadAction::ZoomNudge { delta, speed }] if *delta > 0.0 && *speed == MAX_HTTP_ZOOM_SPEED
        ));
        p_digital.handle_event(
            GamepadInputEvent::ButtonReleased {
                id: 0,
                button: GamepadButton::RightTrigger,
            },
            AxisLock::Free,
        );
        p_digital.notify_zoom_finished(t0 + Duration::from_millis(560), true);
        assert_eq!(
            p_digital.tick(
                t0 + Duration::from_millis(570),
                AxisLock::Free,
                false,
                false
            ),
            vec![GamepadAction::BrakeZoom]
        );
        p_digital.notify_zoom_finished(t0 + Duration::from_millis(580), true);
        assert!(
            p_digital
                .tick(
                    t0 + Duration::from_millis(700),
                    AxisLock::Free,
                    false,
                    false
                )
                .is_empty()
        );
    }

    #[test]
    fn disconnect_stops_only_active_controller_and_sticky_jog_ignores_other_stick() {
        let mut p = connected_processor();
        let t0 = Instant::now();

        // Connect a second idle controller.
        p.handle_event(
            GamepadInputEvent::Connected {
                id: 1,
                name: "Backup Pad".to_owned(),
            },
            AxisLock::Free,
        );
        assert_eq!(p.status().connected_count, 2);
        assert_eq!(p.status().active_name.as_deref(), Some("Test Pad"));

        // Start jogging with controller 0.
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::LeftStickX,
                value: 0.8,
            },
            AxisLock::Free,
        );
        assert!(matches!(
            p.tick(t0, AxisLock::Free, false, false).as_slice(),
            [GamepadAction::Jog { .. }]
        ));

        // While controller 0 is actively jogging, stick drift on controller 1 must NOT steal focus.
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 1,
                axis: GamepadAxis::LeftStickX,
                value: -0.6,
            },
            AxisLock::Free,
        );
        assert_eq!(p.status().active_name.as_deref(), Some("Test Pad"));

        // Disconnecting inactive controller 1 must NOT stop controller 0's jog!
        let disc1 = p.handle_event(GamepadInputEvent::Disconnected { id: 1 }, AxisLock::Free);
        assert!(disc1.is_empty());
        assert_eq!(p.status().connected_count, 1);

        // Reconnect controller 1, then disconnect active controller 0 -> StopJogIfOwner + fallback.
        p.handle_event(
            GamepadInputEvent::Connected {
                id: 1,
                name: "Backup Pad".to_owned(),
            },
            AxisLock::Free,
        );
        let disc0 = p.handle_event(GamepadInputEvent::Disconnected { id: 0 }, AxisLock::Free);
        assert_eq!(disc0, vec![GamepadAction::StopJogIfOwner]);
        assert_eq!(p.status().active_name.as_deref(), Some("Backup Pad"));
        // Active stick state was cleared so subsequent ticks stay stopped.
        assert!(
            p.tick(
                t0 + Duration::from_millis(200),
                AxisLock::Free,
                false,
                false
            )
            .is_empty()
        );
    }

    #[test]
    fn focus_loss_disable_and_emergency_stop_latch_until_recentered() {
        let mut p = connected_processor();
        let t0 = Instant::now();

        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::LeftStickY,
                value: 0.75,
            },
            AxisLock::Free,
        );
        assert!(matches!(
            p.tick(t0, AxisLock::Free, false, false).as_slice(),
            [GamepadAction::Jog { .. }]
        ));

        // Deactivating (focus loss or UI disable) stops immediately and blocks input while inactive.
        assert_eq!(
            p.set_input_active(false),
            vec![GamepadAction::StopJogIfOwner]
        );
        assert!(
            p.tick(
                t0 + Duration::from_millis(200),
                AxisLock::Free,
                false,
                false
            )
            .is_empty()
        );
        assert!(
            p.handle_event(
                GamepadInputEvent::ButtonPressed {
                    id: 0,
                    button: GamepadButton::South,
                },
                AxisLock::Free
            )
            .is_empty()
        );

        // Even after becoming active again, stick stays suppressed until returned to neutral.
        assert!(p.set_input_active(true).is_empty());
        assert!(
            p.tick(
                t0 + Duration::from_millis(210),
                AxisLock::Free,
                false,
                false
            )
            .is_empty()
        );

        // Return stick to center, then deflect again -> resumes cleanly.
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::LeftStickY,
                value: 0.0,
            },
            AxisLock::Free,
        );
        assert!(
            p.tick(
                t0 + Duration::from_millis(220),
                AxisLock::Free,
                false,
                false
            )
            .is_empty()
        );
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::LeftStickY,
                value: -0.75,
            },
            AxisLock::Free,
        );
        assert!(matches!(
            p.tick(
                t0 + Duration::from_millis(240),
                AxisLock::Free,
                false,
                false
            )
            .as_slice(),
            [GamepadAction::Jog { tilt, .. }] if *tilt < 0.0
        ));

        // Gate bump (e.g. fast blur+refocus) stops and requires neutral too.
        assert_eq!(p.on_gate_bumped(), vec![GamepadAction::StopJogIfOwner]);
        assert!(
            p.tick(
                t0 + Duration::from_millis(300),
                AxisLock::Free,
                false,
                false
            )
            .is_empty()
        );

        // Emergency stop (East / B) -> EmergencyStop + stays suppressed until centered.
        let estop = p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::East,
            },
            AxisLock::Free,
        );
        assert_eq!(estop, vec![GamepadAction::EmergencyStop]);
        assert!(
            p.tick(
                t0 + Duration::from_millis(450),
                AxisLock::Free,
                false,
                false
            )
            .is_empty()
        );
    }

    #[test]
    fn dpad_face_buttons_roll_and_shot_helpers() {
        let mut p = connected_processor();
        let t0 = Instant::now();

        // Plain D-pad hold -> continuous pure single-axis jog (like holding the joystick straight).
        assert!(
            p.handle_event(
                GamepadInputEvent::ButtonPressed {
                    id: 0,
                    button: GamepadButton::DPadLeft,
                },
                AxisLock::Free,
            )
            .is_empty()
        );
        assert_eq!(
            p.tick(t0, AxisLock::Free, false, false),
            vec![GamepadAction::Jog {
                pan: -1.0,
                tilt: 0.0,
                axis_lock: AxisLock::Free,
            }]
        );
        // Releasing DPadLeft stops the jog immediately.
        p.handle_event(
            GamepadInputEvent::ButtonReleased {
                id: 0,
                button: GamepadButton::DPadLeft,
            },
            AxisLock::Free,
        );
        assert_eq!(
            p.tick(t0 + Duration::from_millis(20), AxisLock::Free, false, false),
            vec![GamepadAction::StopJogIfOwner]
        );
        // Holding DPadUp drives pure +1.0 tilt, then stops on release.
        p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::DPadUp,
            },
            AxisLock::Free,
        );
        assert_eq!(
            p.tick(t0 + Duration::from_millis(40), AxisLock::Free, false, false),
            vec![GamepadAction::Jog {
                pan: 0.0,
                tilt: 1.0,
                axis_lock: AxisLock::Free,
            }]
        );
        p.handle_event(
            GamepadInputEvent::ButtonReleased {
                id: 0,
                button: GamepadButton::DPadUp,
            },
            AxisLock::Free,
        );
        assert_eq!(
            p.tick(t0 + Duration::from_millis(60), AxisLock::Free, false, false),
            vec![GamepadAction::StopJogIfOwner]
        );

        // Select + D-pad -> direct recall shots 1..4 (indices 0..3).
        p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::Select,
            },
            AxisLock::Free,
        );
        assert_eq!(
            p.handle_event(
                GamepadInputEvent::ButtonPressed {
                    id: 0,
                    button: GamepadButton::DPadUp,
                },
                AxisLock::Free,
            ),
            vec![GamepadAction::RecallShotByIndex(0)]
        );
        assert_eq!(
            p.handle_event(
                GamepadInputEvent::ButtonPressed {
                    id: 0,
                    button: GamepadButton::DPadRight,
                },
                AxisLock::Free,
            ),
            vec![GamepadAction::RecallShotByIndex(1)]
        );
        p.handle_event(
            GamepadInputEvent::ButtonReleased {
                id: 0,
                button: GamepadButton::Select,
            },
            AxisLock::Free,
        );

        // Start + D-pad Left/Right/Down -> roll nudges and reset.
        p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::Start,
            },
            AxisLock::Free,
        );
        assert_eq!(
            p.handle_event(
                GamepadInputEvent::ButtonPressed {
                    id: 0,
                    button: GamepadButton::DPadRight,
                },
                AxisLock::Free,
            ),
            vec![GamepadAction::RollNudge {
                delta: ROLL_NUDGE_DEG,
            }]
        );
        assert_eq!(
            p.handle_event(
                GamepadInputEvent::ButtonPressed {
                    id: 0,
                    button: GamepadButton::DPadDown,
                },
                AxisLock::Free,
            ),
            vec![GamepadAction::SetRoll(0.0)]
        );
        p.handle_event(
            GamepadInputEvent::ButtonReleased {
                id: 0,
                button: GamepadButton::Start,
            },
            AxisLock::Free,
        );

        // Face buttons: South=Next, West=Prev, North=Save, RightThumb=Reset roll.
        assert_eq!(
            p.handle_event(
                GamepadInputEvent::ButtonPressed {
                    id: 0,
                    button: GamepadButton::South,
                },
                AxisLock::Free,
            ),
            vec![GamepadAction::RecallNextShot]
        );
        assert_eq!(
            p.handle_event(
                GamepadInputEvent::ButtonPressed {
                    id: 0,
                    button: GamepadButton::West,
                },
                AxisLock::Free,
            ),
            vec![GamepadAction::RecallPrevShot]
        );
        assert_eq!(
            p.handle_event(
                GamepadInputEvent::ButtonPressed {
                    id: 0,
                    button: GamepadButton::North,
                },
                AxisLock::Free,
            ),
            vec![GamepadAction::SaveCurrentShot]
        );
        assert_eq!(
            p.handle_event(
                GamepadInputEvent::ButtonPressed {
                    id: 0,
                    button: GamepadButton::RightThumb,
                },
                AxisLock::Free,
            ),
            vec![GamepadAction::SetRoll(0.0)]
        );

        // Right stick X emits proportional sequential roll nudges (gentle -> larger at full throw).
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::RightStickX,
                value: -0.4,
            },
            AxisLock::Free,
        );
        let roll_gentle = p.tick(
            t0 + Duration::from_millis(100),
            AxisLock::Free,
            false,
            false,
        );
        let d_gentle = match roll_gentle.as_slice() {
            [GamepadAction::RollStep { delta }] => *delta,
            other => panic!("expected gentle RollStep, got {other:?}"),
        };
        assert!(d_gentle < 0.0 && d_gentle.abs() <= 0.5);
        assert!(
            p.tick(t0 + Duration::from_millis(120), AxisLock::Free, false, true)
                .is_empty()
        );
        p.notify_roll_finished(t0 + Duration::from_millis(120), true);
        p.handle_event(
            GamepadInputEvent::AxisChanged {
                id: 0,
                axis: GamepadAxis::RightStickX,
                value: 1.0,
            },
            AxisLock::Free,
        );
        let roll_full = p.tick(
            t0 + Duration::from_millis(180),
            AxisLock::Free,
            false,
            false,
        );
        let d_full = match roll_full.as_slice() {
            [GamepadAction::RollStep { delta }] => *delta,
            other => panic!("expected full RollStep, got {other:?}"),
        };
        assert!(d_full > d_gentle.abs());
        assert!((d_full - 1.5).abs() < 1e-9);

        // Shot cycling & collision-free naming helpers.
        let s1 = make_shot("Gamepad 1");
        let s2 = make_shot("Desk");
        let s3 = make_shot("gamepad 2");
        let shots = vec![s1.clone(), s2.clone(), s3.clone()];

        assert_eq!(select_cycle_shot(&shots, None, true), Some(s1.id));
        assert_eq!(select_cycle_shot(&shots, None, false), Some(s3.id));
        assert_eq!(select_cycle_shot(&shots, Some(s1.id), true), Some(s2.id));
        assert_eq!(select_cycle_shot(&shots, Some(s3.id), true), Some(s1.id));
        assert_eq!(select_cycle_shot(&shots, Some(s1.id), false), Some(s3.id));
        assert_eq!(select_cycle_shot(&[], None, true), None);

        assert_eq!(select_shot_by_index(&shots, 1), Some(s2.id));
        assert_eq!(select_shot_by_index(&shots, 9), None);
        assert_eq!(next_gamepad_shot_name(&shots), "Gamepad 3");
    }

    #[test]
    fn zoom_brake_fires_on_focus_loss_gate_bump_disconnect_switch_and_estop() {
        let t0 = Instant::now();

        // 1. Focus loss while zoom is in flight -> waits for completion, then brakes even while inactive.
        let mut p = connected_processor();
        p.handle_event(
            GamepadInputEvent::ButtonChanged {
                id: 0,
                button: GamepadButton::RightTrigger,
                value: 1.0,
            },
            AxisLock::Free,
        );
        assert!(matches!(
            p.tick(t0, AxisLock::Free, false, false).as_slice(),
            [GamepadAction::ZoomNudge { .. }]
        ));
        let _ = p.set_input_active(false);
        assert!(
            p.tick(t0 + Duration::from_millis(10), AxisLock::Free, true, false)
                .is_empty()
        );
        p.notify_zoom_finished(t0 + Duration::from_millis(20), true);
        assert_eq!(
            p.tick(t0 + Duration::from_millis(20), AxisLock::Free, false, false),
            vec![GamepadAction::BrakeZoom]
        );
        assert!(
            p.tick(t0 + Duration::from_millis(40), AxisLock::Free, false, false)
                .is_empty()
        );

        // 2. Gate bump during active zoom -> brakes immediately once not in flight.
        let mut p2 = connected_processor();
        p2.handle_event(
            GamepadInputEvent::ButtonChanged {
                id: 0,
                button: GamepadButton::LeftTrigger,
                value: 1.0,
            },
            AxisLock::Free,
        );
        assert!(matches!(
            p2.tick(t0, AxisLock::Free, false, false).as_slice(),
            [GamepadAction::ZoomNudge { .. }]
        ));
        let _ = p2.on_gate_bumped();
        assert_eq!(
            p2.tick(t0 + Duration::from_millis(10), AxisLock::Free, false, false),
            vec![GamepadAction::BrakeZoom]
        );

        // 3. Emergency stop (B) during active zoom -> brakes zoom too.
        let mut p3 = connected_processor();
        p3.handle_event(
            GamepadInputEvent::ButtonChanged {
                id: 0,
                button: GamepadButton::RightTrigger,
                value: 1.0,
            },
            AxisLock::Free,
        );
        assert!(matches!(
            p3.tick(t0, AxisLock::Free, false, false).as_slice(),
            [GamepadAction::ZoomNudge { .. }]
        ));
        assert_eq!(
            p3.handle_event(
                GamepadInputEvent::ButtonPressed {
                    id: 0,
                    button: GamepadButton::East,
                },
                AxisLock::Free,
            ),
            vec![GamepadAction::EmergencyStop]
        );
        assert_eq!(
            p3.tick(t0 + Duration::from_millis(10), AxisLock::Free, false, false),
            vec![GamepadAction::BrakeZoom]
        );

        // 4. Active controller switch and active controller disconnect both brake zoom.
        let mut p4 = connected_processor();
        p4.handle_event(
            GamepadInputEvent::Connected {
                id: 1,
                name: "Second Pad".to_owned(),
            },
            AxisLock::Free,
        );
        p4.handle_event(
            GamepadInputEvent::ButtonChanged {
                id: 0,
                button: GamepadButton::RightTrigger,
                value: 1.0,
            },
            AxisLock::Free,
        );
        assert!(matches!(
            p4.tick(t0, AxisLock::Free, false, false).as_slice(),
            [GamepadAction::ZoomNudge { .. }]
        ));
        let _ = p4.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 1,
                button: GamepadButton::South,
            },
            AxisLock::Free,
        );
        assert_eq!(
            p4.tick(t0 + Duration::from_millis(10), AxisLock::Free, false, false),
            vec![GamepadAction::BrakeZoom]
        );
        p4.handle_event(
            GamepadInputEvent::ButtonChanged {
                id: 1,
                button: GamepadButton::LeftTrigger,
                value: 1.0,
            },
            AxisLock::Free,
        );
        p4.notify_zoom_finished(t0 + Duration::from_millis(20), true);
        assert!(matches!(
            p4.tick(t0 + Duration::from_millis(70), AxisLock::Free, false, false)
                .as_slice(),
            [GamepadAction::ZoomNudge { .. }]
        ));
        let _ = p4.handle_event(GamepadInputEvent::Disconnected { id: 1 }, AxisLock::Free);
        assert_eq!(
            p4.tick(t0 + Duration::from_millis(80), AxisLock::Free, false, false),
            vec![GamepadAction::BrakeZoom]
        );
    }

    #[test]
    fn dpad_stays_strictly_single_axis_when_rolling_directions_and_respects_axis_lock() {
        let mut p = connected_processor();
        let t0 = Instant::now();

        p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::DPadUp,
            },
            AxisLock::Free,
        );
        assert_eq!(
            p.tick(t0, AxisLock::Free, false, false),
            vec![GamepadAction::Jog {
                pan: 0.0,
                tilt: 1.0,
                axis_lock: AxisLock::Free,
            }]
        );

        // Rolling onto Right while Up is still held switches strictly to pure Right (never diagonal).
        p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::DPadRight,
            },
            AxisLock::Free,
        );
        assert_eq!(
            p.tick(t0 + Duration::from_millis(50), AxisLock::Free, false, false),
            vec![GamepadAction::Jog {
                pan: 1.0,
                tilt: 0.0,
                axis_lock: AxisLock::Free,
            }]
        );

        // Under TiltOnly axis lock, holding Right stops the jog cleanly.
        assert_eq!(
            p.tick(
                t0 + Duration::from_millis(100),
                AxisLock::TiltOnly,
                false,
                false
            ),
            vec![GamepadAction::StopJogIfOwner]
        );

        // Releasing Right while Up is still held seamlessly falls back to pure Up.
        p.handle_event(
            GamepadInputEvent::ButtonReleased {
                id: 0,
                button: GamepadButton::DPadRight,
            },
            AxisLock::Free,
        );
        assert_eq!(
            p.tick(
                t0 + Duration::from_millis(150),
                AxisLock::Free,
                false,
                false
            ),
            vec![GamepadAction::Jog {
                pan: 0.0,
                tilt: 1.0,
                axis_lock: AxisLock::Free,
            }]
        );

        // Pressing Select while DPadUp is held does not prevent DPadUp release from stopping jog.
        p.handle_event(
            GamepadInputEvent::ButtonPressed {
                id: 0,
                button: GamepadButton::Select,
            },
            AxisLock::Free,
        );
        p.handle_event(
            GamepadInputEvent::ButtonReleased {
                id: 0,
                button: GamepadButton::DPadUp,
            },
            AxisLock::Free,
        );
        assert_eq!(
            p.tick(
                t0 + Duration::from_millis(200),
                AxisLock::Free,
                false,
                false
            ),
            vec![GamepadAction::StopJogIfOwner]
        );
    }
}
