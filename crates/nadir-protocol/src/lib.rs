//! Versioned (`"v": 1`) local WebSocket API message types and JSON Schema export
//! for Nadir, an unofficial controller for OBSBOT Tail 2 cameras.
//!
//! Shared between `nadir-app` (the loopback `127.0.0.1` WebSocket server) and
//! client integrations such as `nadir-streamdeck` and external plugins.

pub mod error;
pub mod messages;
pub mod schema;
pub mod types;
pub mod version;

pub use error::{ProtocolError, Result};
pub use messages::{ClientMessage, Command, Event, ServerMessage, extract_request_id};
pub use schema::{
    client_message_schema, client_message_schema_json, server_message_schema,
    server_message_schema_json,
};
pub use types::{
    AntiFlickerMode, AxisLock, CameraStatusPayload, ErrorCode, ExposureSettings, FocusSettings,
    GimbalTelemetry, HARDWARE_PRESET_SLOT_MAX, HTTP_ZOOM_SPEED_MAX, ImageSettings,
    LinkedCameraPose, MAX_AI_MODE_LEN, MAX_REQUEST_ID_LEN, MotionReason, NudgeAxis, Orientation,
    PAN_LIMIT_DEG, PictureSettings, PowerState, ROLL_BIAS_MAX, ROLL_BIAS_MIN, RecallSummary, Shot,
    TILT_LIMIT_DEG, VISCA_SPEED_MAX, VISCA_SPEED_MIN, WhiteBalanceSettings, ZOOM_MAX, ZOOM_MIN,
};
pub use version::{
    DEFAULT_API_HOST, DEFAULT_API_PORT, DEFAULT_WS_PATH, PROTOCOL_VERSION, ProtocolVersion,
};
