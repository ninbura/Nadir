//! Shared domain DTOs and validation bounds for Nadir's local WebSocket API.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{ProtocolError, Result};

/// Mechanical pan angle limit in degrees (`±150°`).
pub const PAN_LIMIT_DEG: f64 = 150.0;
/// Mechanical tilt angle limit in degrees (`±90°`).
pub const TILT_LIMIT_DEG: f64 = 90.0;
/// Minimum supported zoom ratio (`1.0x`).
pub const ZOOM_MIN: f64 = 1.0;
/// Maximum supported zoom ratio (`12.0x`).
pub const ZOOM_MAX: f64 = 12.0;
/// Minimum global roll trim angle in degrees (`-10.0°`).
pub const ROLL_BIAS_MIN: f64 = -10.0;
/// Maximum global roll trim angle in degrees (`+10.0°`).
pub const ROLL_BIAS_MAX: f64 = 10.0;
/// Minimum VISCA pan/tilt speed (`1`).
pub const VISCA_SPEED_MIN: u8 = 1;
/// Maximum VISCA pan/tilt speed (`24`).
pub const VISCA_SPEED_MAX: u8 = 24;
/// Maximum HTTP smooth zoom speed (`0..=10`).
pub const HTTP_ZOOM_SPEED_MAX: u8 = 10;
/// Maximum camera hardware preset slot index (`0..=2`).
pub const HARDWARE_PRESET_SLOT_MAX: u8 = 2;
/// Maximum length accepted for `request_id` correlation strings (Unicode scalar values).
pub const MAX_REQUEST_ID_LEN: usize = 128;
/// Maximum length accepted for `set_ai_mode` mode strings (Unicode scalar values).
pub const MAX_AI_MODE_LEN: usize = 64;

/// Single-axis lock mode for continuous joystick and gamepad input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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

/// Target axis for a deterministic single-axis nudge command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NudgeAxis {
    /// Pan angle step in degrees (VISCA absolute move; orthogonal tilt stays locked).
    Pan,
    /// Tilt angle step in degrees (VISCA absolute move; orthogonal pan stays locked).
    Tilt,
    /// Global roll trim step in degrees (`roll_bias`, readback-verified).
    Roll,
    /// Zoom ratio step (`1.0..=12.0`).
    Zoom,
}

/// High-level reachability and power state of the camera over Ethernet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PowerState {
    /// Camera daemon is awake and serving SDK endpoints.
    Awake,
    /// Camera is in Ethernet soft-hibernate (SDK returns HTTP `405`).
    Hibernating,
    /// Camera is unreachable over the network.
    #[default]
    Unreachable,
}

/// Reason the camera is currently reported as moving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MotionReason {
    /// Recalling a saved shot.
    Recall,
    /// Continuous joystick / gamepad jog is active.
    Jog,
    /// Single-axis nudge is in progress.
    Nudge,
    /// Direct or smooth zoom change is in progress.
    Zoom,
    /// Roll trim adjustment is in progress.
    Roll,
    /// Motorized 90° landscape/portrait barrel rotation is in progress.
    Orientation,
    /// Camera is waking from Ethernet soft-hibernate and un-stowing.
    Wake,
    /// Camera is entering Ethernet soft-hibernate.
    Sleep,
}

/// Anti-flicker line-frequency mode for artificial lighting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AntiFlickerMode {
    /// Anti-flicker disabled.
    #[default]
    Off,
    /// 50 Hz mains frequency.
    Hz50,
    /// 60 Hz mains frequency.
    Hz60,
}

/// Motorized lens barrel orientation (Tail 2 PTZR landscape/portrait switch).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    /// Standard horizontal landscape orientation.
    #[default]
    Landscape,
    /// Vertical 90° portrait orientation.
    Portrait,
}

/// Machine-readable error codes returned in `error` events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Incoming frame could not be parsed as JSON or did not match the v1 message schema.
    InvalidJson,
    /// Incoming JSON object omitted the required `"v"` field.
    MissingVersion,
    /// Incoming `"v"` field was not `1`.
    UnsupportedVersion,
    /// Command parameters failed range or semantic validation.
    InvalidParameter,
    /// Requested shot UUID does not exist in the store.
    ShotNotFound,
    /// Camera is not configured or not currently connected.
    CameraDisconnected,
    /// Camera is in Ethernet soft-hibernate; send `wake` first.
    CameraHibernating,
    /// Camera rejected or failed to execute the operation.
    CameraError,
    /// Camera did not settle or respond within the expected deadline.
    Timeout,
    /// Another conflicting motion or power operation is currently in progress.
    Busy,
    /// Unexpected internal server error.
    Internal,
}

/// Exposure settings mirroring Tail 2 `/camera/sdk/image` (`exposure` object).
///
/// Sent as a complete group in `set_image` so partial updates do not silently reset `mode` or `compensate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ExposureSettings {
    /// Whether auto-exposure is enabled.
    pub auto: bool,
    /// Exposure mode index.
    pub mode: i32,
    /// Exposure compensation EV.
    pub compensate: f64,
    /// Auto-exposure ISO floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso_min: Option<u32>,
    /// Auto-exposure ISO ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso_max: Option<u32>,
    /// Auto-exposure slowest shutter index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutter_max: Option<u32>,
    /// Manual shutter index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutter_value: Option<u32>,
    /// Manual ISO value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso: Option<u32>,
}

impl ExposureSettings {
    /// Validate finite floating-point fields.
    pub fn validate(&self) -> Result<()> {
        if !self.compensate.is_finite() {
            return Err(ProtocolError::InvalidParameter(format!(
                "exposure compensate must be finite, got {}",
                self.compensate
            )));
        }
        Ok(())
    }
}

/// White balance settings mirroring Tail 2 `/camera/sdk/image` (`balance` object).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WhiteBalanceSettings {
    /// White balance mode (`0` = auto, manual kelvin mode otherwise).
    pub mode: i32,
    /// Color temperature in Kelvin (`2000..=10000` in manual mode).
    #[schemars(range(min = 0, max = 10000))]
    pub color: u32,
}

impl WhiteBalanceSettings {
    /// Validate color temperature range (`2000..=10000` K in manual mode; `0..=10000` in auto mode).
    pub fn validate(&self) -> Result<()> {
        if self.mode != 0 && !(2000..=10000).contains(&self.color) {
            return Err(ProtocolError::InvalidParameter(format!(
                "manual white balance color temperature must be within [2000, 10000], got {}",
                self.color
            )));
        }
        if self.color > 10000 {
            return Err(ProtocolError::InvalidParameter(format!(
                "white balance color temperature must not exceed 10000, got {}",
                self.color
            )));
        }
        Ok(())
    }
}

/// Focus settings mirroring Tail 2 `/camera/sdk/image` (`focus` object).
///
/// Sent as a complete group in `set_image` so partial updates do not silently zero `focus_position`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FocusSettings {
    /// Focus mode string (e.g. `"afs"`, `"afc"`, `"mf"`).
    #[schemars(length(min = 1))]
    pub focus_mode: String,
    /// Auto-focus region mode (e.g. `"global"`, `"face"`).
    pub auto_focus_mode: String,
    /// Manual focus position (`1..=100` in manual `"mf"` mode; `0..=100` otherwise).
    #[schemars(range(min = 0, max = 100))]
    pub focus_position: u32,
}

impl FocusSettings {
    /// Validate focus mode and manual focus position bounds (`1..=100` when `focus_mode == "mf"`).
    pub fn validate(&self) -> Result<()> {
        if self.focus_mode.trim().is_empty() {
            return Err(ProtocolError::InvalidParameter(
                "focus_mode must not be empty".to_owned(),
            ));
        }
        if self.focus_mode.eq_ignore_ascii_case("mf") {
            if !(1..=100).contains(&self.focus_position) {
                return Err(ProtocolError::InvalidParameter(format!(
                    "manual focus_position must be within [1, 100], got {}",
                    self.focus_position
                )));
            }
        } else if self.focus_position > 100 {
            return Err(ProtocolError::InvalidParameter(format!(
                "focus_position must be within [0, 100], got {}",
                self.focus_position
            )));
        }
        Ok(())
    }
}

/// Picture and color tuning settings mirroring Tail 2 `/camera/sdk/image` (`screen` object).
///
/// Sent as a complete group in `set_image` so partial updates do not silently reset sliders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PictureSettings {
    /// Image style mode index (`0..=100`; `0` = standard, manual style mode unlocks custom sliders).
    #[schemars(range(min = 0, max = 100))]
    pub mode: u32,
    /// Brightness (`luma`, `0..=100`).
    #[schemars(range(min = 0, max = 100))]
    pub luma: u32,
    /// Contrast (`0..=100`).
    #[schemars(range(min = 0, max = 100))]
    pub contrast: u32,
    /// Saturation (`0..=100`).
    #[schemars(range(min = 0, max = 100))]
    pub saturation: u32,
    /// Sharpness (`0..=100`).
    #[schemars(range(min = 0, max = 100))]
    pub sharpness: u32,
    /// Hue (`tone`, `0..=100`).
    #[schemars(range(min = 0, max = 100))]
    pub tone: u32,
}

impl PictureSettings {
    /// Validate that `mode` and all five picture sliders are within `[0, 100]`.
    pub fn validate(&self) -> Result<()> {
        for (name, val) in [
            ("mode", self.mode),
            ("luma", self.luma),
            ("contrast", self.contrast),
            ("saturation", self.saturation),
            ("sharpness", self.sharpness),
            ("tone", self.tone),
        ] {
            if val > 100 {
                return Err(ProtocolError::InvalidParameter(format!(
                    "picture {name} must be within [0, 100], got {val}"
                )));
            }
        }
        Ok(())
    }
}

/// Full image configuration snapshot reported in `camera_status` events.
///
/// Optional flags are omitted rather than defaulted when the camera does not report them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ImageSettings {
    /// Exposure parameters.
    pub exposure: ExposureSettings,
    /// White balance parameters.
    pub balance: WhiteBalanceSettings,
    /// Focus parameters.
    pub focus: FocusSettings,
    /// Picture and color tuning parameters (`screen`), if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<PictureSettings>,
    /// Horizontal mirror state, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<bool>,
    /// Anti-flicker line-frequency mode (`off`, `hz50`, `hz60`), if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anti_flicker: Option<AntiFlickerMode>,
    /// HDR mode enabled, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdr: Option<bool>,
    /// Night view mode enabled (read-only), if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub night_mode: Option<bool>,
}

impl ImageSettings {
    /// Validate numeric bounds and finite floats so server serialization never emits invalid frames.
    pub fn validate_finite(&self) -> Result<()> {
        self.exposure.validate()?;
        if let Some(pic) = &self.picture {
            pic.validate()?;
        }
        Ok(())
    }
}

/// One additional camera's pose linked to a multi-camera [`Shot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LinkedCameraPose {
    /// Stable UUID of the linked camera profile.
    pub camera_id: Uuid,
    /// Target pan angle in degrees (`-150.0..=150.0`).
    #[schemars(range(min = -150.0, max = 150.0))]
    pub pan_deg: f64,
    /// Target tilt angle in degrees (`-90.0..=90.0`; negative = downward on inverted mount).
    #[schemars(range(min = -90.0, max = 90.0))]
    pub tilt_deg: f64,
    /// Target zoom ratio (`1.0..=12.0`).
    #[schemars(range(min = 1.0, max = 12.0))]
    pub zoom: f64,
    /// Target global roll trim in degrees (`-10.0..=10.0`).
    #[schemars(range(min = -10.0, max = 10.0))]
    pub roll_bias: f64,
    /// Optional physical roll motor encoder angle (`x_joint_angle`) captured with the pose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_joint_deg: Option<f64>,
    /// Optional per-pose override for motor-encoder roll trim (absent/null = inherit camera default,
    /// `false` = hold exact `roll_bias`, `true` = always trim when `roll_joint_deg` is saved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_encoder_trim: Option<bool>,
    /// Optional exposure settings applied on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure: Option<ExposureSettings>,
    /// Optional white balance settings applied on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub white_balance: Option<WhiteBalanceSettings>,
    /// Optional focus settings applied on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<FocusSettings>,
}

impl LinkedCameraPose {
    /// Validate finite numeric fields and mechanical bounds on this linked pose.
    pub fn validate(&self) -> Result<()> {
        if !self.pan_deg.is_finite() || !(-PAN_LIMIT_DEG..=PAN_LIMIT_DEG).contains(&self.pan_deg) {
            return Err(ProtocolError::InvalidParameter(format!(
                "linked pose pan_deg must be finite within [-{PAN_LIMIT_DEG}, {PAN_LIMIT_DEG}], got {}",
                self.pan_deg
            )));
        }
        if !self.tilt_deg.is_finite()
            || !(-TILT_LIMIT_DEG..=TILT_LIMIT_DEG).contains(&self.tilt_deg)
        {
            return Err(ProtocolError::InvalidParameter(format!(
                "linked pose tilt_deg must be finite within [-{TILT_LIMIT_DEG}, {TILT_LIMIT_DEG}], got {}",
                self.tilt_deg
            )));
        }
        if !self.zoom.is_finite() || !(ZOOM_MIN..=ZOOM_MAX).contains(&self.zoom) {
            return Err(ProtocolError::InvalidParameter(format!(
                "linked pose zoom must be finite within [{ZOOM_MIN}, {ZOOM_MAX}], got {}",
                self.zoom
            )));
        }
        if !self.roll_bias.is_finite() || !(ROLL_BIAS_MIN..=ROLL_BIAS_MAX).contains(&self.roll_bias)
        {
            return Err(ProtocolError::InvalidParameter(format!(
                "linked pose roll_bias must be finite within [{ROLL_BIAS_MIN}, {ROLL_BIAS_MAX}], got {}",
                self.roll_bias
            )));
        }
        if let Some(j) = self.roll_joint_deg
            && !j.is_finite()
        {
            return Err(ProtocolError::InvalidParameter(format!(
                "linked pose roll_joint_deg must be finite, got {j}"
            )));
        }
        if let Some(exp) = &self.exposure {
            exp.validate()?;
        }
        Ok(())
    }
}

/// A saved camera framing preset stored by Nadir (unlimited count).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Shot {
    /// Stable unique identifier for this shot.
    pub id: Uuid,
    /// Human-readable shot name.
    #[schemars(length(min = 1))]
    pub name: String,
    /// Optional owning camera profile UUID (`None` for legacy single-camera shots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_id: Option<Uuid>,
    /// Target pan angle in degrees (`-150.0..=150.0`).
    #[schemars(range(min = -150.0, max = 150.0))]
    pub pan_deg: f64,
    /// Target tilt angle in degrees (`-90.0..=90.0`; negative = downward on inverted mount).
    #[schemars(range(min = -90.0, max = 90.0))]
    pub tilt_deg: f64,
    /// Target zoom ratio (`1.0..=12.0`).
    #[schemars(range(min = 1.0, max = 12.0))]
    pub zoom: f64,
    /// Target global roll trim in degrees (`-10.0..=10.0`).
    #[schemars(range(min = -10.0, max = 10.0))]
    pub roll_bias: f64,
    /// Optional physical roll motor encoder angle (`x_joint_angle`) captured with the shot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_joint_deg: Option<f64>,
    /// Optional per-shot override for motor-encoder roll trim (absent/null = inherit camera default,
    /// `false` = hold exact `roll_bias`, `true` = always trim when `roll_joint_deg` is saved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_encoder_trim: Option<bool>,
    /// Optional exposure settings applied on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure: Option<ExposureSettings>,
    /// Optional white balance settings applied on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub white_balance: Option<WhiteBalanceSettings>,
    /// Optional focus settings applied on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<FocusSettings>,
    /// Optional additional camera poses linked to this shot for synchronized multi-camera recall.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_poses: Vec<LinkedCameraPose>,
}

impl Shot {
    /// Validate finite numeric fields, non-empty name, and mechanical bounds (matching `nadir-core`).
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(ProtocolError::InvalidParameter(
                "shot name must not be empty".to_owned(),
            ));
        }
        if !self.pan_deg.is_finite() || !(-PAN_LIMIT_DEG..=PAN_LIMIT_DEG).contains(&self.pan_deg) {
            return Err(ProtocolError::InvalidParameter(format!(
                "shot pan_deg must be finite within [-{PAN_LIMIT_DEG}, {PAN_LIMIT_DEG}], got {}",
                self.pan_deg
            )));
        }
        if !self.tilt_deg.is_finite()
            || !(-TILT_LIMIT_DEG..=TILT_LIMIT_DEG).contains(&self.tilt_deg)
        {
            return Err(ProtocolError::InvalidParameter(format!(
                "shot tilt_deg must be finite within [-{TILT_LIMIT_DEG}, {TILT_LIMIT_DEG}], got {}",
                self.tilt_deg
            )));
        }
        if !self.zoom.is_finite() || !(ZOOM_MIN..=ZOOM_MAX).contains(&self.zoom) {
            return Err(ProtocolError::InvalidParameter(format!(
                "shot zoom must be finite within [{ZOOM_MIN}, {ZOOM_MAX}], got {}",
                self.zoom
            )));
        }
        if !self.roll_bias.is_finite() || !(ROLL_BIAS_MIN..=ROLL_BIAS_MAX).contains(&self.roll_bias)
        {
            return Err(ProtocolError::InvalidParameter(format!(
                "shot roll_bias must be finite within [{ROLL_BIAS_MIN}, {ROLL_BIAS_MAX}], got {}",
                self.roll_bias
            )));
        }
        if let Some(j) = self.roll_joint_deg
            && !j.is_finite()
        {
            return Err(ProtocolError::InvalidParameter(format!(
                "shot roll_joint_deg must be finite, got {j}"
            )));
        }
        if let Some(exp) = &self.exposure {
            exp.validate()?;
        }
        if self.camera_id.is_none() && !self.linked_poses.is_empty() {
            return Err(ProtocolError::InvalidParameter(
                "shot with linked_poses must specify a primary camera_id".to_owned(),
            ));
        }
        let mut seen = std::collections::HashSet::with_capacity(self.linked_poses.len());
        for linked in &self.linked_poses {
            if self.camera_id == Some(linked.camera_id) {
                return Err(ProtocolError::InvalidParameter(format!(
                    "linked pose camera_id {} duplicates primary shot camera_id",
                    linked.camera_id
                )));
            }
            if !seen.insert(linked.camera_id) {
                return Err(ProtocolError::InvalidParameter(format!(
                    "duplicate linked pose camera_id {}",
                    linked.camera_id
                )));
            }
            linked.validate()?;
        }
        Ok(())
    }
}

/// Live gimbal IMU and motor-encoder telemetry snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GimbalTelemetry {
    /// World roll angle relative to gravity in degrees (`x_euler_angle`).
    pub x_euler_deg: f64,
    /// World pitch angle relative to gravity in degrees (`y_euler_angle`).
    pub y_euler_deg: f64,
    /// World yaw angle in degrees (`z_euler_angle`).
    pub z_euler_deg: f64,
    /// Physical roll motor encoder angle in degrees (`x_joint_angle`).
    pub x_joint_deg: f64,
    /// Physical pitch motor encoder angle in degrees (`y_joint_angle`).
    pub y_joint_deg: f64,
    /// Physical yaw motor encoder angle in degrees (`z_joint_angle`).
    pub z_joint_deg: f64,
    /// Roll angular velocity in deg/s (`x_velo`).
    pub x_velo: f64,
    /// Pitch angular velocity in deg/s (`y_velo`).
    pub y_velo: f64,
    /// Yaw angular velocity in deg/s (`z_velo`).
    pub z_velo: f64,
    /// `true` when `|y_euler_deg| >= 82.5°` (near the ±90° gravity pole where horizon-leveling roll may hunt).
    pub near_gravity_singularity: bool,
    /// Firmware gimbal warning flag (`0` = clear).
    pub warn_flag: i64,
    /// Firmware gimbal error flag (`0` = clear).
    pub error_flag: i64,
    /// Firmware power state string (e.g. `"REMO_CAMERA_POWER_STATUS_READY"`).
    pub power_status: String,
    /// Mounting attitude string (e.g. `"REMO_BASE_HOOKS"`).
    pub attitude: String,
}

impl GimbalTelemetry {
    /// Reject non-finite telemetry floats before serialization (serde_json would otherwise encode them as `null`).
    pub fn validate_finite(&self) -> Result<()> {
        let fields = [
            ("x_euler_deg", self.x_euler_deg),
            ("y_euler_deg", self.y_euler_deg),
            ("z_euler_deg", self.z_euler_deg),
            ("x_joint_deg", self.x_joint_deg),
            ("y_joint_deg", self.y_joint_deg),
            ("z_joint_deg", self.z_joint_deg),
            ("x_velo", self.x_velo),
            ("y_velo", self.y_velo),
            ("z_velo", self.z_velo),
        ];
        for (name, val) in fields {
            if !val.is_finite() {
                return Err(ProtocolError::InvalidParameter(format!(
                    "telemetry {name} must be finite, got {val}"
                )));
            }
        }
        Ok(())
    }
}

/// Summary of a completed shot recall with verified readback values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RecallSummary {
    /// Total elapsed recall duration in milliseconds.
    pub elapsed_ms: u64,
    /// Whether a center-crossing singularity-avoidance arc was executed.
    pub arced: bool,
    /// Settled pan angle in degrees.
    pub pan_deg: f64,
    /// Settled tilt angle in degrees.
    pub tilt_deg: f64,
    /// Settled zoom ratio.
    pub zoom: f64,
    /// Final applied global `roll_bias` in degrees.
    pub roll_bias: f64,
    /// Settled physical roll motor encoder angle (`x_joint_angle`), if telemetry was available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_joint_deg: Option<f64>,
    /// Number of motor-encoder roll trim adjustments executed.
    pub roll_trim_steps: u8,
}

impl RecallSummary {
    /// Reject non-finite readback floats before serialization.
    pub fn validate_finite(&self) -> Result<()> {
        for (name, val) in [
            ("pan_deg", self.pan_deg),
            ("tilt_deg", self.tilt_deg),
            ("zoom", self.zoom),
            ("roll_bias", self.roll_bias),
        ] {
            if !val.is_finite() {
                return Err(ProtocolError::InvalidParameter(format!(
                    "recall {name} must be finite, got {val}"
                )));
            }
        }
        if let Some(j) = self.roll_joint_deg
            && !j.is_finite()
        {
            return Err(ProtocolError::InvalidParameter(format!(
                "recall roll_joint_deg must be finite, got {j}"
            )));
        }
        Ok(())
    }
}

/// Live camera status payload carried by `camera_status` events.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CameraStatusPayload {
    /// Whether Nadir currently has an active control connection to the camera.
    pub connected: bool,
    /// Reachability and Ethernet soft-hibernate state of the camera.
    pub power_state: PowerState,
    /// Advertised camera device name, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_name: Option<String>,
    /// Current pan angle in degrees from VISCA inquiry, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pan_deg: Option<f64>,
    /// Current tilt angle in degrees from VISCA inquiry, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tilt_deg: Option<f64>,
    /// Current zoom ratio (`1.0..=12.0`), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f64>,
    /// Current global roll trim in degrees (`-10.0..=10.0`), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_bias: Option<f64>,
    /// Active single-axis lock mode applied to continuous jogs when omitted.
    #[serde(default)]
    pub axis_lock: AxisLock,
    /// Live gimbal IMU and motor-encoder telemetry, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<GimbalTelemetry>,
    /// Current exposure, white balance, and focus settings, if fetched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ImageSettings>,
    /// Live focus mode string from the camera status WebSocket, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_mode: Option<String>,
    /// Live AI tracking mode string from the camera status WebSocket (e.g. `"none"`), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_mode: Option<String>,
    /// Live landscape/portrait barrel orientation from the camera status WebSocket, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orientation: Option<Orientation>,
}

impl CameraStatusPayload {
    /// Reject non-finite floats before serialization.
    pub fn validate_finite(&self) -> Result<()> {
        for (name, val) in [
            ("pan_deg", self.pan_deg),
            ("tilt_deg", self.tilt_deg),
            ("zoom", self.zoom),
            ("roll_bias", self.roll_bias),
        ] {
            if let Some(v) = val
                && !v.is_finite()
            {
                return Err(ProtocolError::InvalidParameter(format!(
                    "camera_status {name} must be finite, got {v}"
                )));
            }
        }
        if let Some(t) = &self.telemetry {
            t.validate_finite()?;
        }
        if let Some(img) = &self.image {
            img.validate_finite()?;
        }
        Ok(())
    }
}
