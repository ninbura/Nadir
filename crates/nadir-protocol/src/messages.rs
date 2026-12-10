//! Versioned client-to-server commands and server-to-client events.

use std::collections::HashSet;
use std::fmt;

use schemars::JsonSchema;
use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::error::{ProtocolError, Result};
use crate::types::{
    AntiFlickerMode, AxisLock, CameraStatusPayload, ErrorCode, ExposureSettings, FocusSettings,
    HARDWARE_PRESET_SLOT_MAX, HTTP_ZOOM_SPEED_MAX, MAX_AI_MODE_LEN, MAX_REQUEST_ID_LEN,
    MotionReason, NudgeAxis, Orientation, PAN_LIMIT_DEG, PictureSettings, ROLL_BIAS_MAX,
    ROLL_BIAS_MIN, RecallSummary, Shot, TILT_LIMIT_DEG, VISCA_SPEED_MAX, VISCA_SPEED_MIN,
    WhiteBalanceSettings, ZOOM_MAX, ZOOM_MIN,
};
use crate::version::{PROTOCOL_VERSION, ProtocolVersion};

fn default_true() -> bool {
    true
}

/// Deserialize an `Option<T>` while requiring the key to be explicitly present in JSON
/// (accepting `null` or a `T`, but rejecting an omitted field).
fn deserialize_required_option<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// Envelope for every client-to-server WebSocket text frame (`"v": 1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ClientMessage {
    /// Wire protocol version tag (must be `1`).
    pub v: ProtocolVersion,
    /// Optional client-supplied correlation identifier echoed on `ack` and `error` replies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 128))]
    pub request_id: Option<String>,
    /// Command payload tagged by `"type"`.
    #[serde(flatten)]
    pub command: Command,
}

impl ClientMessage {
    /// Wrap a [`Command`] in a v1 [`ClientMessage`] without a `request_id`.
    pub fn new(command: Command) -> Self {
        Self {
            v: ProtocolVersion,
            request_id: None,
            command,
        }
    }

    /// Wrap a [`Command`] in a v1 [`ClientMessage`] with a correlation `request_id`.
    pub fn with_request_id(request_id: impl Into<String>, command: Command) -> Self {
        Self {
            v: ProtocolVersion,
            request_id: Some(request_id.into()),
            command,
        }
    }

    /// Parse a JSON text frame, rejecting duplicate top-level keys, verifying `"v": 1`,
    /// and validating all command parameters.
    pub fn from_json_str(raw: &str) -> Result<Self> {
        inspect_raw_envelope(raw)?;
        let msg: Self = serde_json::from_str(raw)?;
        msg.validate()?;
        Ok(msg)
    }

    /// Validate this message and serialize it to compact JSON.
    pub fn to_json_string(&self) -> Result<String> {
        self.validate()?;
        Ok(serde_json::to_string(self)?)
    }

    /// Validate `request_id` and command parameters.
    pub fn validate(&self) -> Result<()> {
        if let Some(req_id) = &self.request_id {
            validate_request_id(req_id)?;
        }
        self.command.validate()
    }
}

/// Commands accepted by `nadir-app`'s local WebSocket server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// Request the current ordered list of saved shots (`shots` event).
    ListShots,
    /// Request a fresh `camera_status`, `active_shot`, and `moving` snapshot.
    GetStatus,
    /// Recall a saved shot by UUID.
    RecallShot {
        /// Stable UUID of the shot to recall.
        id: Uuid,
        /// Optional VISCA pan/tilt speed override (`1..=24`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = 1, max = 24))]
        speed: Option<u8>,
        /// Override whether saved exposure/WB/focus settings on the shot are applied.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        apply_image_settings: Option<bool>,
    },
    /// Capture the camera's current pose as a new shot (or update an existing shot with the same name).
    SaveShot {
        /// Human-readable shot name (trimmed; must be non-empty).
        #[schemars(length(min = 1))]
        name: String,
        /// Whether to also capture current exposure, white balance, and focus settings.
        #[serde(default)]
        include_image_settings: bool,
    },
    /// Overwrite an existing shot's saved pose with the camera's current pose.
    UpdateShot {
        /// Stable UUID of the existing shot to update.
        id: Uuid,
        /// `true` captures current image settings, `false` clears them, `null`/omitted re-captures if previously stored.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        include_image_settings: Option<bool>,
    },
    /// Rename an existing shot without changing its UUID or pose.
    RenameShot {
        /// Stable UUID of the shot to rename.
        id: Uuid,
        /// New non-empty shot name.
        #[schemars(length(min = 1))]
        name: String,
    },
    /// Delete a saved shot by UUID.
    DeleteShot {
        /// Stable UUID of the shot to delete.
        id: Uuid,
    },
    /// Reorder all saved shots to match `ids` (must contain the exact set of existing shot UUIDs).
    ReorderShots {
        /// Complete ordered list of unique shot UUIDs.
        #[schemars(extend("uniqueItems" = true))]
        ids: Vec<Uuid>,
    },
    /// Set or clear the shot automatically recalled after waking from hibernate.
    SetBootShot {
        /// Shot UUID to recall after wake, or explicit `null` to clear.
        #[serde(deserialize_with = "deserialize_required_option")]
        #[schemars(required, extend("type" = ["string", "null"]))]
        id: Option<Uuid>,
    },
    /// Save the camera's current pose into a hardware preset slot (`0..=2`) and promote it to Boot Initial State.
    SetBootHome {
        /// Camera hardware preset slot (`0..=2`).
        #[schemars(range(min = 0, max = 2))]
        slot: u8,
        /// Preset label stored on the camera.
        #[schemars(length(min = 1))]
        name: String,
    },
    /// Send a continuous normalized pan/tilt joystick vector (`-1.0..=1.0`).
    ///
    /// Clients holding a stick off-center must resend updates faster than the server's
    /// deadman timeout (default 600 ms); otherwise the server stops the gimbal automatically.
    /// Sending `(0.0, 0.0)` stops continuous motion. Roll trim uses `set_roll` / `nudge`.
    Jog {
        /// Horizontal pan input (`-1.0` = full left, `+1.0` = full right).
        #[schemars(range(min = -1.0, max = 1.0))]
        pan: f64,
        /// Vertical tilt input (`-1.0` = full down, `+1.0` = full up).
        #[schemars(range(min = -1.0, max = 1.0))]
        tilt: f64,
        /// Optional per-update single-axis lock override; omits to use the active lock.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        axis_lock: Option<AxisLock>,
    },
    /// Set the active default single-axis lock mode (`free`, `pan_only`, `tilt_only`).
    SetAxisLock {
        /// New single-axis lock mode.
        axis_lock: AxisLock,
    },
    /// Execute a deterministic single-axis step (ideal for Stream Deck keys and fine UI buttons).
    Nudge {
        /// Axis to nudge (`pan`, `tilt`, `roll`, or `zoom`).
        axis: NudgeAxis,
        /// Relative step amount (degrees for pan/tilt/roll; zoom ratio delta for zoom).
        delta: f64,
        /// Optional speed (`1..=24` for VISCA pan/tilt; `0..=10` for HTTP zoom; omitted for roll).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = 0, max = 24))]
        speed: Option<u8>,
    },
    /// Immediately stop any active continuous gimbal motion (guaranteed stop with retries).
    Stop,
    /// Move pan and tilt to exact absolute angles in degrees over VISCA.
    SetPanTilt {
        /// Target pan angle in degrees (`-150.0..=150.0`).
        #[schemars(range(min = -150.0, max = 150.0))]
        pan_deg: f64,
        /// Target tilt angle in degrees (`-90.0..=90.0`; negative = downward on inverted mount).
        #[schemars(range(min = -90.0, max = 90.0))]
        tilt_deg: f64,
        /// Optional VISCA pan/tilt speed override (`1..=24`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = 1, max = 24))]
        speed: Option<u8>,
    },
    /// Set zoom ratio (`1.0..=12.0`).
    ///
    /// When `speed` is omitted, uses VISCA direct zoom with verification; when `speed` (`0..=10`)
    /// is provided, uses smooth HTTP zoom at that speed.
    SetZoom {
        /// Target zoom ratio (`1.0..=12.0`).
        #[schemars(range(min = 1.0, max = 12.0))]
        ratio: f64,
        /// Optional smooth HTTP zoom speed (`0..=10`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = 0, max = 10))]
        speed: Option<u8>,
    },
    /// Set global roll trim angle (`-10.0..=10.0`, rounded to `0.1°` and readback-verified).
    SetRoll {
        /// Target global roll trim angle in degrees (`-10.0..=10.0`).
        #[schemars(range(min = -10.0, max = 10.0))]
        angle: f64,
    },
    /// Update one or more camera image controls (exposure, white balance, focus, picture tuning, mirror, anti-flicker, HDR).
    ///
    /// Each supplied object replaces that full group on the camera; omitted top-level fields are left unchanged.
    SetImage {
        /// Optional complete exposure settings object to apply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exposure: Option<ExposureSettings>,
        /// Optional complete white balance settings object to apply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        white_balance: Option<WhiteBalanceSettings>,
        /// Optional complete focus settings object to apply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<FocusSettings>,
        /// Optional complete picture/color tuning settings (`screen`) to apply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        picture: Option<PictureSettings>,
        /// Optional horizontal mirror toggle.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mirror: Option<bool>,
        /// Optional anti-flicker line-frequency mode (`off`, `hz50`, `hz60`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anti_flicker: Option<AntiFlickerMode>,
        /// Optional HDR toggle (camera firmware interlocks HDR with Night View and frame rate <= 30 fps).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hdr: Option<bool>,
    },
    /// Switch the camera's motorized lens barrel between landscape and 90° portrait orientation.
    SetOrientation {
        /// Target orientation (`landscape` or `portrait`).
        orientation: Orientation,
    },
    /// Set the camera's AI tracking mode (e.g. `"none"` to disable tracking).
    SetAiMode {
        /// Firmware AI workmode string (`1..=64` non-whitespace characters).
        #[schemars(length(min = 1, max = 64))]
        mode: String,
    },
    /// Put the camera into Ethernet soft-hibernate (`POST /camera/sdk/poweroff`).
    ///
    /// Only invoke when explicitly requested by the user.
    Sleep,
    /// Wake the camera from Ethernet soft-hibernate (`POST /camera/sdk/poweron`).
    ///
    /// Only invoke when explicitly requested by the user.
    Wake {
        /// Wait for the gimbal's physical un-stow slew to settle after `READY` (default `true`).
        #[serde(default = "default_true")]
        wait_for_unstow: bool,
        /// Automatically recall the configured `boot_shot_id` after waking (default `false`).
        #[serde(default)]
        recall_boot_shot: bool,
    },
}

impl Command {
    /// Return the wire `"type"` string for this command (used in [`Event::Ack`]).
    pub const fn command_name(&self) -> &'static str {
        match self {
            Self::ListShots => "list_shots",
            Self::GetStatus => "get_status",
            Self::RecallShot { .. } => "recall_shot",
            Self::SaveShot { .. } => "save_shot",
            Self::UpdateShot { .. } => "update_shot",
            Self::RenameShot { .. } => "rename_shot",
            Self::DeleteShot { .. } => "delete_shot",
            Self::ReorderShots { .. } => "reorder_shots",
            Self::SetBootShot { .. } => "set_boot_shot",
            Self::SetBootHome { .. } => "set_boot_home",
            Self::Jog { .. } => "jog",
            Self::SetAxisLock { .. } => "set_axis_lock",
            Self::Nudge { .. } => "nudge",
            Self::Stop => "stop",
            Self::SetPanTilt { .. } => "set_pan_tilt",
            Self::SetZoom { .. } => "set_zoom",
            Self::SetRoll { .. } => "set_roll",
            Self::SetImage { .. } => "set_image",
            Self::SetOrientation { .. } => "set_orientation",
            Self::SetAiMode { .. } => "set_ai_mode",
            Self::Sleep => "sleep",
            Self::Wake { .. } => "wake",
        }
    }

    /// Validate all parameter bounds and invariants on this command.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::ListShots
            | Self::GetStatus
            | Self::UpdateShot { .. }
            | Self::DeleteShot { .. }
            | Self::SetBootShot { .. }
            | Self::SetAxisLock { .. }
            | Self::SetOrientation { .. }
            | Self::Stop
            | Self::Sleep
            | Self::Wake { .. } => Ok(()),
            Self::RecallShot { speed, .. } => {
                if let Some(s) = *speed
                    && !(VISCA_SPEED_MIN..=VISCA_SPEED_MAX).contains(&s)
                {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "recall_shot speed must be within [{VISCA_SPEED_MIN}, {VISCA_SPEED_MAX}], got {s}"
                    )));
                }
                Ok(())
            }
            Self::SaveShot { name, .. } | Self::RenameShot { name, .. } => {
                if name.trim().is_empty() {
                    return Err(ProtocolError::InvalidParameter(
                        "shot name must not be empty".to_owned(),
                    ));
                }
                Ok(())
            }
            Self::ReorderShots { ids } => {
                let mut seen = HashSet::with_capacity(ids.len());
                for id in ids {
                    if !seen.insert(*id) {
                        return Err(ProtocolError::InvalidParameter(format!(
                            "duplicate shot id in reorder_shots: {id}"
                        )));
                    }
                }
                Ok(())
            }
            Self::SetBootHome { slot, name } => {
                if *slot > HARDWARE_PRESET_SLOT_MAX {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "hardware preset slot must be within [0, {HARDWARE_PRESET_SLOT_MAX}], got {slot}"
                    )));
                }
                if name.trim().is_empty() {
                    return Err(ProtocolError::InvalidParameter(
                        "boot home preset name must not be empty".to_owned(),
                    ));
                }
                Ok(())
            }
            Self::Jog { pan, tilt, .. } => {
                if !pan.is_finite() || !(-1.0..=1.0).contains(pan) {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "jog pan must be finite within [-1.0, 1.0], got {pan}"
                    )));
                }
                if !tilt.is_finite() || !(-1.0..=1.0).contains(tilt) {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "jog tilt must be finite within [-1.0, 1.0], got {tilt}"
                    )));
                }
                Ok(())
            }
            Self::Nudge { axis, delta, speed } => {
                if !delta.is_finite() {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "nudge delta must be finite, got {delta}"
                    )));
                }
                match (axis, speed) {
                    (NudgeAxis::Pan | NudgeAxis::Tilt, Some(s))
                        if !(VISCA_SPEED_MIN..=VISCA_SPEED_MAX).contains(s) =>
                    {
                        return Err(ProtocolError::InvalidParameter(format!(
                            "pan/tilt nudge speed must be within [{VISCA_SPEED_MIN}, {VISCA_SPEED_MAX}], got {s}"
                        )));
                    }
                    (NudgeAxis::Zoom, Some(s)) if *s > HTTP_ZOOM_SPEED_MAX => {
                        return Err(ProtocolError::InvalidParameter(format!(
                            "zoom nudge speed must be within [0, {HTTP_ZOOM_SPEED_MAX}], got {s}"
                        )));
                    }
                    (NudgeAxis::Roll, Some(_)) => {
                        return Err(ProtocolError::InvalidParameter(
                            "nudge speed is not supported for the roll axis".to_owned(),
                        ));
                    }
                    _ => {}
                }
                Ok(())
            }
            Self::SetPanTilt {
                pan_deg,
                tilt_deg,
                speed,
            } => {
                if !pan_deg.is_finite() || !(-PAN_LIMIT_DEG..=PAN_LIMIT_DEG).contains(pan_deg) {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "pan_deg must be finite within [-{PAN_LIMIT_DEG}, {PAN_LIMIT_DEG}], got {pan_deg}"
                    )));
                }
                if !tilt_deg.is_finite() || !(-TILT_LIMIT_DEG..=TILT_LIMIT_DEG).contains(tilt_deg) {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "tilt_deg must be finite within [-{TILT_LIMIT_DEG}, {TILT_LIMIT_DEG}], got {tilt_deg}"
                    )));
                }
                if let Some(s) = *speed
                    && !(VISCA_SPEED_MIN..=VISCA_SPEED_MAX).contains(&s)
                {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "set_pan_tilt speed must be within [{VISCA_SPEED_MIN}, {VISCA_SPEED_MAX}], got {s}"
                    )));
                }
                Ok(())
            }
            Self::SetZoom { ratio, speed } => {
                if !ratio.is_finite() || !(ZOOM_MIN..=ZOOM_MAX).contains(ratio) {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "zoom ratio must be finite within [{ZOOM_MIN}, {ZOOM_MAX}], got {ratio}"
                    )));
                }
                if let Some(s) = *speed
                    && s > HTTP_ZOOM_SPEED_MAX
                {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "zoom speed must be within [0, {HTTP_ZOOM_SPEED_MAX}], got {s}"
                    )));
                }
                Ok(())
            }
            Self::SetRoll { angle } => {
                if !angle.is_finite() || !(ROLL_BIAS_MIN..=ROLL_BIAS_MAX).contains(angle) {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "roll angle must be finite within [{ROLL_BIAS_MIN}, {ROLL_BIAS_MAX}], got {angle}"
                    )));
                }
                Ok(())
            }
            Self::SetImage {
                exposure,
                white_balance,
                focus,
                picture,
                mirror,
                anti_flicker,
                hdr,
            } => {
                if exposure.is_none()
                    && white_balance.is_none()
                    && focus.is_none()
                    && picture.is_none()
                    && mirror.is_none()
                    && anti_flicker.is_none()
                    && hdr.is_none()
                {
                    return Err(ProtocolError::InvalidParameter(
                        "set_image requires at least one setting field".to_owned(),
                    ));
                }
                if let Some(exp) = exposure {
                    exp.validate()?;
                }
                if let Some(wb) = white_balance {
                    wb.validate()?;
                }
                if let Some(f) = focus {
                    f.validate()?;
                }
                if let Some(pic) = picture {
                    pic.validate()?;
                }
                Ok(())
            }
            Self::SetAiMode { mode } => {
                if mode.trim().is_empty() {
                    return Err(ProtocolError::InvalidParameter(
                        "ai mode must not be empty".to_owned(),
                    ));
                }
                if mode.chars().count() > MAX_AI_MODE_LEN {
                    return Err(ProtocolError::InvalidParameter(format!(
                        "ai mode exceeds maximum length of {MAX_AI_MODE_LEN} characters"
                    )));
                }
                Ok(())
            }
        }
    }
}

/// Envelope for every server-to-client WebSocket text frame (`"v": 1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ServerMessage {
    /// Wire protocol version tag (always `1`).
    pub v: ProtocolVersion,
    /// Echoed client `request_id` when this message responds directly to a client command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 128))]
    pub request_id: Option<String>,
    /// Event payload tagged by `"type"`.
    #[serde(flatten)]
    pub event: Event,
}

impl ServerMessage {
    /// Wrap a broadcast [`Event`] in a v1 [`ServerMessage`].
    pub fn new(event: Event) -> Self {
        Self {
            v: ProtocolVersion,
            request_id: None,
            event,
        }
    }

    /// Wrap an [`Event`] with an optional echoed `request_id`.
    pub fn with_request_id(request_id: Option<String>, event: Event) -> Self {
        Self {
            v: ProtocolVersion,
            request_id,
            event,
        }
    }

    /// Build a v1 [`Event::Ack`] reply for a completed command.
    pub fn ack(request_id: Option<String>, command: impl Into<String>) -> Self {
        Self::with_request_id(
            request_id,
            Event::Ack {
                command: command.into(),
            },
        )
    }

    /// Build a v1 [`Event::Error`] reply.
    pub fn error(request_id: Option<String>, code: ErrorCode, message: impl Into<String>) -> Self {
        Self::with_request_id(
            request_id,
            Event::Error {
                code,
                message: message.into(),
            },
        )
    }

    /// Validate that this message contains no non-finite floats or invalid `request_id`
    /// that would serialize to an undecodable wire frame.
    pub fn validate(&self) -> Result<()> {
        if let Some(req_id) = &self.request_id {
            validate_request_id(req_id)?;
        }
        self.event.validate()
    }

    /// Parse a JSON text frame from the server, rejecting duplicate top-level keys and verifying `"v": 1`.
    pub fn from_json_str(raw: &str) -> Result<Self> {
        inspect_raw_envelope(raw)?;
        let msg: Self = serde_json::from_str(raw)?;
        msg.validate()?;
        Ok(msg)
    }

    /// Validate and serialize this server message to compact JSON.
    pub fn to_json_string(&self) -> Result<String> {
        self.validate()?;
        Ok(serde_json::to_string(self)?)
    }
}

/// Events emitted by `nadir-app`'s local WebSocket server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// Initial handshake emitted immediately after a client connects.
    Hello {
        /// Semantic version of the running `nadir-app` server.
        server_version: String,
    },
    /// Full ordered list of saved shots (sent on connect, on `list_shots`, and after any shot mutation).
    Shots {
        /// All saved shots in display order.
        shots: Vec<Shot>,
        /// Currently configured post-wake boot shot UUID, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        boot_shot_id: Option<Uuid>,
    },
    /// Currently active/recalled shot (`null` after manual motion away from a shot).
    ActiveShot {
        /// Active shot UUID, or `null` when no shot is active.
        #[serde(deserialize_with = "deserialize_required_option")]
        #[schemars(required, extend("type" = ["string", "null"]))]
        id: Option<Uuid>,
        /// Verified readback summary when emitted at the end of a `recall_shot`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recall: Option<RecallSummary>,
    },
    /// Live camera connection, power, pose, roll trim, IMU telemetry, and image state.
    CameraStatus(Box<CameraStatusPayload>),
    /// Motion activity indicator (`true` while recalling, jogging, nudging, waking, or sleeping).
    Moving {
        /// Whether camera motion or a power transition is currently in progress.
        moving: bool,
        /// Optional high-level cause of the current motion (`null`/omitted when `moving` is `false`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<MotionReason>,
    },
    /// Confirmation that a client command completed successfully.
    Ack {
        /// The command `"type"` name that completed (e.g. `"recall_shot"`).
        command: String,
    },
    /// Structured error returned when a frame cannot be parsed, validated, or executed.
    Error {
        /// Machine-readable error category.
        code: ErrorCode,
        /// Human-readable description naming what failed and why.
        message: String,
    },
}

impl Event {
    /// Validate finite floats on event payloads so serialization never silently emits `null` for numbers.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Hello { .. } | Self::Moving { .. } | Self::Ack { .. } | Self::Error { .. } => {
                Ok(())
            }
            Self::Shots { shots, .. } => {
                for shot in shots {
                    shot.validate()?;
                }
                Ok(())
            }
            Self::ActiveShot { recall, .. } => {
                if let Some(summary) = recall {
                    summary.validate_finite()?;
                }
                Ok(())
            }
            Self::CameraStatus(status) => status.validate_finite(),
        }
    }
}

/// Best-effort extraction of `"request_id"` from a raw JSON text frame.
///
/// Useful on the server when [`ClientMessage::from_json_str`] fails so the resulting
/// [`Event::Error`] can still echo the client's valid correlation ID.
pub fn extract_request_id(raw: &str) -> Option<String> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let req_id = val.as_object()?.get("request_id")?.as_str()?;
    validate_request_id(req_id).ok()?;
    Some(req_id.to_owned())
}

fn validate_request_id(req_id: &str) -> Result<()> {
    if req_id.trim().is_empty() {
        return Err(ProtocolError::InvalidParameter(
            "request_id must not be empty when provided".to_owned(),
        ));
    }
    if req_id.chars().count() > MAX_REQUEST_ID_LEN {
        return Err(ProtocolError::InvalidParameter(format!(
            "request_id exceeds maximum length of {MAX_REQUEST_ID_LEN} characters"
        )));
    }
    Ok(())
}

/// Pre-scan the top-level JSON object directly from the raw text so we reject duplicate keys
/// (like repeated `"v"` or `"type"`) and distinguish `MissingVersion` / `UnsupportedVersion`
/// before full serde deserialization.
fn inspect_raw_envelope(raw: &str) -> Result<()> {
    struct EnvelopeProbe;

    struct ProbeOutput {
        version: Option<Value>,
        duplicate_key: Option<String>,
        is_object: bool,
    }

    impl<'de> Visitor<'de> for EnvelopeProbe {
        type Value = ProbeOutput;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object with protocol version field \"v\"")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut seen = HashSet::new();
            let mut version = None;
            let mut duplicate_key = None;
            while let Some(key) = map.next_key::<String>()? {
                if !seen.insert(key.clone()) && duplicate_key.is_none() {
                    duplicate_key = Some(key.clone());
                }
                if key == "v" {
                    let val: Value = map.next_value()?;
                    if version.is_none() {
                        version = Some(val);
                    }
                } else {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
            Ok(ProbeOutput {
                version,
                duplicate_key,
                is_object: true,
            })
        }

        fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
            Ok(ProbeOutput {
                version: None,
                duplicate_key: None,
                is_object: false,
            })
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
            Ok(ProbeOutput {
                version: None,
                duplicate_key: None,
                is_object: false,
            })
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
            Ok(ProbeOutput {
                version: None,
                duplicate_key: None,
                is_object: false,
            })
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
            Ok(ProbeOutput {
                version: None,
                duplicate_key: None,
                is_object: false,
            })
        }
        fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
            Ok(ProbeOutput {
                version: None,
                duplicate_key: None,
                is_object: false,
            })
        }
        fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(ProbeOutput {
                version: None,
                duplicate_key: None,
                is_object: false,
            })
        }
        fn visit_seq<A: de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(ProbeOutput {
                version: None,
                duplicate_key: None,
                is_object: false,
            })
        }
    }

    let mut de = serde_json::Deserializer::from_str(raw);
    let probe = de.deserialize_any(EnvelopeProbe)?;
    de.end()?;

    if !probe.is_object {
        return Err(ProtocolError::InvalidEnvelope(
            "protocol message must be a JSON object".to_owned(),
        ));
    }
    if let Some(dup) = probe.duplicate_key {
        return Err(ProtocolError::InvalidEnvelope(format!(
            "duplicate top-level key {dup:?}"
        )));
    }
    let Some(v) = probe.version else {
        return Err(ProtocolError::MissingVersion);
    };
    if let Some(u) = v.as_u64() {
        if u == u64::from(PROTOCOL_VERSION) {
            return Ok(());
        }
        return Err(ProtocolError::UnsupportedVersion {
            got: u.to_string(),
            expected: PROTOCOL_VERSION,
        });
    }
    if let Some(i) = v.as_i64() {
        return Err(ProtocolError::UnsupportedVersion {
            got: i.to_string(),
            expected: PROTOCOL_VERSION,
        });
    }
    Err(ProtocolError::InvalidEnvelope(format!(
        "field \"v\" must be integer {PROTOCOL_VERSION}, got {v}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{GimbalTelemetry, ImageSettings, PowerState};
    use serde_json::json;

    fn sample_shot() -> Shot {
        Shot {
            id: Uuid::nil(),
            name: "Desk Top-Down".to_owned(),
            camera_id: None,
            pan_deg: 0.0,
            tilt_deg: -78.0,
            zoom: 2.4,
            roll_bias: -1.5,
            roll_joint_deg: Some(-2.1),
            roll_encoder_trim: Some(false),
            exposure: Some(ExposureSettings {
                auto: true,
                mode: 0,
                compensate: 0.0,
                iso_min: Some(100),
                iso_max: Some(3200),
                shutter_max: None,
                shutter_value: None,
                iso: None,
            }),
            white_balance: Some(WhiteBalanceSettings {
                mode: 0,
                color: 5200,
            }),
            focus: Some(FocusSettings {
                focus_mode: "afs".to_owned(),
                auto_focus_mode: "global".to_owned(),
                focus_position: 50,
            }),
            linked_poses: Vec::new(),
        }
    }

    #[test]
    fn roundtrips_all_client_commands_with_v1_tag() {
        let id = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let commands = vec![
            Command::ListShots,
            Command::GetStatus,
            Command::RecallShot {
                id,
                speed: Some(16),
                apply_image_settings: Some(true),
            },
            Command::SaveShot {
                name: "Overhead".to_owned(),
                include_image_settings: true,
            },
            Command::UpdateShot {
                id,
                include_image_settings: None,
            },
            Command::RenameShot {
                id,
                name: "Wide Overhead".to_owned(),
            },
            Command::DeleteShot { id },
            Command::ReorderShots { ids: vec![id, id2] },
            Command::SetBootShot { id: Some(id) },
            Command::SetBootShot { id: None },
            Command::SetBootHome {
                slot: 0,
                name: "Safe Home".to_owned(),
            },
            Command::Jog {
                pan: 0.5,
                tilt: -0.25,
                axis_lock: Some(AxisLock::PanOnly),
            },
            Command::SetAxisLock {
                axis_lock: AxisLock::TiltOnly,
            },
            Command::Nudge {
                axis: NudgeAxis::Tilt,
                delta: -1.5,
                speed: Some(12),
            },
            Command::Nudge {
                axis: NudgeAxis::Roll,
                delta: 0.5,
                speed: None,
            },
            Command::Nudge {
                axis: NudgeAxis::Zoom,
                delta: 0.2,
                speed: Some(6),
            },
            Command::Stop,
            Command::SetZoom {
                ratio: 3.5,
                speed: Some(5),
            },
            Command::SetRoll { angle: -3.2 },
            Command::SetImage {
                exposure: Some(ExposureSettings {
                    auto: false,
                    mode: 1,
                    compensate: -0.3,
                    iso_min: None,
                    iso_max: None,
                    shutter_max: None,
                    shutter_value: Some(15),
                    iso: Some(400),
                }),
                white_balance: None,
                focus: Some(FocusSettings {
                    focus_mode: "mf".to_owned(),
                    auto_focus_mode: "global".to_owned(),
                    focus_position: 65,
                }),
                picture: Some(PictureSettings {
                    mode: 1,
                    luma: 52,
                    contrast: 50,
                    saturation: 48,
                    sharpness: 55,
                    tone: 50,
                }),
                mirror: Some(false),
                anti_flicker: Some(AntiFlickerMode::Hz60),
                hdr: Some(false),
            },
            Command::SetOrientation {
                orientation: Orientation::Portrait,
            },
            Command::SetAiMode {
                mode: "none".to_owned(),
            },
            Command::Sleep,
            Command::Wake {
                wait_for_unstow: true,
                recall_boot_shot: true,
            },
        ];

        for cmd in commands {
            let expected_type = cmd.command_name();
            let msg = ClientMessage::with_request_id("req-1", cmd);
            let encoded = msg.to_json_string().unwrap();
            let raw: Value = serde_json::from_str(&encoded).unwrap();
            assert_eq!(raw["v"], json!(1));
            assert_eq!(raw["request_id"], json!("req-1"));
            assert_eq!(raw["type"], json!(expected_type));

            let decoded = ClientMessage::from_json_str(&encoded).unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn roundtrips_all_server_events_with_v1_tag() {
        let shot = sample_shot();
        shot.validate().unwrap();

        let events = vec![
            Event::Hello {
                server_version: "0.1.0".to_owned(),
            },
            Event::Shots {
                shots: vec![shot.clone()],
                boot_shot_id: Some(shot.id),
            },
            Event::ActiveShot {
                id: Some(shot.id),
                recall: Some(RecallSummary {
                    elapsed_ms: 1420,
                    arced: true,
                    pan_deg: 0.0,
                    tilt_deg: -77.925,
                    zoom: 2.4,
                    roll_bias: -1.5,
                    roll_joint_deg: Some(-2.1),
                    roll_trim_steps: 1,
                }),
            },
            Event::ActiveShot {
                id: None,
                recall: None,
            },
            Event::CameraStatus(Box::new(CameraStatusPayload {
                connected: true,
                power_state: PowerState::Awake,
                camera_name: Some("Tail 2".to_owned()),
                pan_deg: Some(0.0),
                tilt_deg: Some(-78.0),
                zoom: Some(2.4),
                roll_bias: Some(-1.5),
                axis_lock: AxisLock::Free,
                telemetry: Some(GimbalTelemetry {
                    x_euler_deg: -1.5,
                    y_euler_deg: -78.0,
                    z_euler_deg: 0.0,
                    x_joint_deg: -2.1,
                    y_joint_deg: -78.0,
                    z_joint_deg: 0.0,
                    x_velo: 0.0,
                    y_velo: 0.0,
                    z_velo: 0.0,
                    near_gravity_singularity: false,
                    warn_flag: 0,
                    error_flag: 0,
                    power_status: "REMO_CAMERA_POWER_STATUS_READY".to_owned(),
                    attitude: "REMO_BASE_HOOKS".to_owned(),
                }),
                image: Some(ImageSettings {
                    exposure: shot.exposure.clone().unwrap(),
                    balance: shot.white_balance.clone().unwrap(),
                    focus: shot.focus.clone().unwrap(),
                    picture: Some(PictureSettings {
                        mode: 0,
                        luma: 50,
                        contrast: 50,
                        saturation: 50,
                        sharpness: 50,
                        tone: 50,
                    }),
                    mirror: Some(false),
                    anti_flicker: Some(AntiFlickerMode::Off),
                    hdr: Some(false),
                    night_mode: Some(false),
                }),
                focus_mode: Some("afs".to_owned()),
                ai_mode: Some("none".to_owned()),
                orientation: Some(Orientation::Landscape),
            })),
            Event::Moving {
                moving: true,
                reason: Some(MotionReason::Recall),
            },
            Event::Ack {
                command: "recall_shot".to_owned(),
            },
            Event::Error {
                code: ErrorCode::CameraHibernating,
                message: "camera is hibernating; send wake first".to_owned(),
            },
        ];

        for event in events {
            let msg = ServerMessage::new(event);
            let encoded = msg.to_json_string().unwrap();
            let raw: Value = serde_json::from_str(&encoded).unwrap();
            assert_eq!(raw["v"], json!(1));
            let decoded = ServerMessage::from_json_str(&encoded).unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn enforces_v1_strictly_rejects_duplicate_keys_and_reports_consistent_error_codes() {
        let missing = ClientMessage::from_json_str(r#"{"type":"stop"}"#).unwrap_err();
        assert!(matches!(missing, ProtocolError::MissingVersion));
        assert_eq!(missing.error_code(), ErrorCode::MissingVersion);

        let wrong_v2 = ClientMessage::from_json_str(r#"{"v":2,"type":"stop"}"#).unwrap_err();
        assert!(matches!(
            wrong_v2,
            ProtocolError::UnsupportedVersion { ref got, expected: 1 } if got == "2"
        ));
        assert_eq!(wrong_v2.error_code(), ErrorCode::UnsupportedVersion);

        let wrong_neg = ClientMessage::from_json_str(r#"{"v":-1,"type":"stop"}"#).unwrap_err();
        assert!(matches!(
            wrong_neg,
            ProtocolError::UnsupportedVersion { ref got, expected: 1 } if got == "-1"
        ));

        let wrong_str = ClientMessage::from_json_str(r#"{"v":"1","type":"stop"}"#).unwrap_err();
        assert!(matches!(wrong_str, ProtocolError::InvalidEnvelope(_)));
        assert_eq!(wrong_str.error_code(), ErrorCode::InvalidJson);

        let wrong_float = ClientMessage::from_json_str(r#"{"v":1.0,"type":"stop"}"#).unwrap_err();
        assert!(matches!(wrong_float, ProtocolError::InvalidEnvelope(_)));
        assert_eq!(wrong_float.error_code(), ErrorCode::InvalidJson);

        let not_object = ClientMessage::from_json_str(r#"[1, 2, 3]"#).unwrap_err();
        assert!(matches!(not_object, ProtocolError::InvalidEnvelope(_)));
        assert_eq!(not_object.error_code(), ErrorCode::InvalidJson);

        let bad_json = ClientMessage::from_json_str(r#"{"v":1,"#).unwrap_err();
        assert!(matches!(bad_json, ProtocolError::InvalidJson(_)));

        // Duplicate discriminants must be rejected instead of silently keeping the last key.
        let dup_v = ClientMessage::from_json_str(r#"{"v":2,"v":1,"type":"stop"}"#).unwrap_err();
        assert!(matches!(dup_v, ProtocolError::InvalidEnvelope(_)));
        assert_eq!(dup_v.error_code(), ErrorCode::InvalidJson);

        let dup_type =
            ClientMessage::from_json_str(r#"{"v":1,"type":"stop","type":"sleep"}"#).unwrap_err();
        assert!(matches!(dup_type, ProtocolError::InvalidEnvelope(_)));
        assert_eq!(dup_type.error_code(), ErrorCode::InvalidJson);

        // Direct serde deserialization without from_json_str also rejects v != 1.
        assert!(serde_json::from_str::<ClientMessage>(r#"{"v":2,"type":"stop"}"#).is_err());
        assert!(
            serde_json::from_str::<ServerMessage>(r#"{"v":0,"type":"moving","moving":false}"#)
                .is_err()
        );
    }

    #[test]
    fn extracts_request_id_from_failing_frames_and_measures_characters() {
        let raw = r#"{"v":2,"request_id":"sd-99","type":"stop"}"#;
        assert!(ClientMessage::from_json_str(raw).is_err());
        assert_eq!(extract_request_id(raw).as_deref(), Some("sd-99"));

        // Blank request_id is ignored.
        assert_eq!(extract_request_id(r#"{"v":1,"request_id":"   "}"#), None);

        // 65 multi-byte characters (130 UTF-8 bytes) is <= 128 chars so it matches JSON Schema maxLength.
        let accented = "é".repeat(65);
        let msg = ClientMessage::with_request_id(accented, Command::Stop);
        assert!(msg.validate().is_ok());

        let too_long = "é".repeat(129);
        let msg_too_long = ClientMessage::with_request_id(too_long, Command::Stop);
        assert!(msg_too_long.validate().is_err());
    }

    #[test]
    fn validates_command_ranges_required_fields_and_rejects_non_finite_values() {
        assert!(
            ClientMessage::from_json_str(r#"{"v":1,"type":"jog","pan":1.5,"tilt":0.0}"#).is_err()
        );
        assert!(ClientMessage::from_json_str(r#"{"v":1,"type":"set_zoom","ratio":15.0}"#).is_err());
        assert!(
            ClientMessage::from_json_str(r#"{"v":1,"type":"set_zoom","ratio":2.0,"speed":11}"#)
                .is_err()
        );
        assert!(ClientMessage::from_json_str(r#"{"v":1,"type":"set_roll","angle":10.5}"#).is_err());
        assert!(
            ClientMessage::from_json_str(r#"{"v":1,"type":"save_shot","name":"   "}"#).is_err()
        );
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"set_boot_home","slot":3,"name":"Home"}"#
            )
            .is_err()
        );
        assert!(ClientMessage::from_json_str(r#"{"v":1,"type":"set_image"}"#).is_err());
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"nudge","axis":"roll","delta":0.5,"speed":5}"#
            )
            .is_err()
        );
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"nudge","axis":"pan","delta":1.0,"speed":0}"#
            )
            .is_err()
        );
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"nudge","axis":"zoom","delta":0.5,"speed":12}"#
            )
            .is_err()
        );
        assert!(ClientMessage::from_json_str(r#"{"v":1,"request_id":"","type":"stop"}"#).is_err());

        // set_boot_shot requires an explicit "id" key (prevents typos silently clearing boot_shot_id).
        assert!(ClientMessage::from_json_str(r#"{"v":1,"type":"set_boot_shot"}"#).is_err());
        assert!(
            ClientMessage::from_json_str(r#"{"v":1,"type":"set_boot_shot","shot_id":null}"#)
                .is_err()
        );
        let clear_boot =
            ClientMessage::from_json_str(r#"{"v":1,"type":"set_boot_shot","id":null}"#).unwrap();
        assert_eq!(clear_boot.command, Command::SetBootShot { id: None });

        // Partial exposure/focus objects without required fields must not silently zero settings.
        assert!(
            ClientMessage::from_json_str(r#"{"v":1,"type":"set_image","exposure":{"auto":true}}"#)
                .is_err()
        );
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"set_image","focus":{"focus_mode":"mf"}}"#
            )
            .is_err()
        );
        // Manual focus position 0 is rejected (camera range is 1..=100).
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"set_image","focus":{"focus_mode":"mf","auto_focus_mode":"global","focus_position":0}}"#
            )
            .is_err()
        );
        // Auto focus allows position 0 if reported by firmware.
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"set_image","focus":{"focus_mode":"afs","auto_focus_mode":"global","focus_position":0}}"#
            )
            .is_ok()
        );
        // Auto white balance allows color 0, while manual white balance requires 2000..=10000.
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"set_image","white_balance":{"mode":0,"color":0}}"#
            )
            .is_ok()
        );
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"set_image","white_balance":{"mode":1,"color":0}}"#
            )
            .is_err()
        );
        // Picture mode and sliders must be in 0..=100; standalone image toggles are valid.
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"set_image","picture":{"mode":101,"luma":50,"contrast":50,"saturation":50,"sharpness":50,"tone":50}}"#
            )
            .is_err()
        );
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"set_image","picture":{"mode":1,"luma":101,"contrast":50,"saturation":50,"sharpness":50,"tone":50}}"#
            )
            .is_err()
        );
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"set_image","mirror":true,"anti_flicker":"hz60"}"#
            )
            .is_ok()
        );
        assert!(
            ClientMessage::from_json_str(r#"{"v":1,"type":"set_ai_mode","mode":"   "}"#).is_err()
        );
        let long_ai = ClientMessage::new(Command::SetAiMode {
            mode: "a".repeat(65),
        });
        assert!(long_ai.validate().is_err());
        assert!(
            ClientMessage::from_json_str(
                r#"{"v":1,"type":"set_orientation","orientation":"portrait"}"#
            )
            .is_ok()
        );

        let dup_id = Uuid::new_v4();
        let dup_reorder = ClientMessage::new(Command::ReorderShots {
            ids: vec![dup_id, dup_id],
        });
        assert!(dup_reorder.validate().is_err());

        let nan_jog = ClientMessage::new(Command::Jog {
            pan: f64::NAN,
            tilt: 0.0,
            axis_lock: None,
        });
        assert!(nan_jog.validate().is_err());

        // Minimal defaults work cleanly when optional fields are omitted.
        let wake = ClientMessage::from_json_str(r#"{"v":1,"type":"wake"}"#).unwrap();
        assert_eq!(
            wake.command,
            Command::Wake {
                wait_for_unstow: true,
                recall_boot_shot: false,
            }
        );
        let save =
            ClientMessage::from_json_str(r#"{"v":1,"type":"save_shot","name":"Desk"}"#).unwrap();
        assert_eq!(
            save.command,
            Command::SaveShot {
                name: "Desk".to_owned(),
                include_image_settings: false,
            }
        );
    }

    #[test]
    fn server_serialization_rejects_non_finite_floats() {
        let bad_telemetry =
            ServerMessage::new(Event::CameraStatus(Box::new(CameraStatusPayload {
                connected: true,
                power_state: PowerState::Awake,
                telemetry: Some(GimbalTelemetry {
                    x_euler_deg: 0.0,
                    y_euler_deg: 0.0,
                    z_euler_deg: 0.0,
                    x_joint_deg: 0.0,
                    y_joint_deg: 0.0,
                    z_joint_deg: 0.0,
                    x_velo: f64::NAN,
                    y_velo: 0.0,
                    z_velo: 0.0,
                    near_gravity_singularity: false,
                    warn_flag: 0,
                    error_flag: 0,
                    power_status: "READY".to_owned(),
                    attitude: "REMO_BASE_HOOKS".to_owned(),
                }),
                ..CameraStatusPayload::default()
            })));
        assert!(bad_telemetry.to_json_string().is_err());

        let bad_recall = ServerMessage::new(Event::ActiveShot {
            id: Some(Uuid::nil()),
            recall: Some(RecallSummary {
                elapsed_ms: 100,
                arced: false,
                pan_deg: f64::INFINITY,
                tilt_deg: 0.0,
                zoom: 1.0,
                roll_bias: 0.0,
                roll_joint_deg: None,
                roll_trim_steps: 0,
            }),
        });
        assert!(bad_recall.to_json_string().is_err());

        // Server serialization must also reject out-of-range picture sliders in camera_status.
        let shot = sample_shot();
        let bad_picture = ServerMessage::new(Event::CameraStatus(Box::new(CameraStatusPayload {
            connected: true,
            power_state: PowerState::Awake,
            image: Some(ImageSettings {
                exposure: shot.exposure.unwrap(),
                balance: shot.white_balance.unwrap(),
                focus: shot.focus.unwrap(),
                picture: Some(PictureSettings {
                    mode: 0,
                    luma: 101,
                    contrast: 50,
                    saturation: 50,
                    sharpness: 50,
                    tone: 50,
                }),
                mirror: None,
                anti_flicker: None,
                hdr: None,
                night_mode: None,
            }),
            ..CameraStatusPayload::default()
        })));
        assert!(bad_picture.to_json_string().is_err());
    }
}
