//! Core async camera control library for Nadir, an unofficial controller for
//! OBSBOT Tail 2 cameras.

pub mod config;
pub mod error;
pub mod http;
pub mod motion;
pub mod shot;
pub mod visca;
pub mod ws;

pub use config::{
    AppTheme, CameraProfile, Config, DEFAULT_VIRTUAL_CAMERA_ID,
    DEFAULT_VIRTUAL_CAMERA_SINK_STREAM_ID, DEFAULT_VIRTUAL_CAMERA_SOURCE_STREAM_ID,
    MAX_VIRTUAL_CAMERAS, VirtualCameraConfig,
};
pub use error::{Error, Result};
pub use http::{
    CameraPreset, DeviceInfo, ExposureSettings, FocusSettings, GimbalTelemetry, HttpClient,
    ImageSettings, PowerState, ScreenSettings, WhiteBalanceSettings,
};
pub use motion::{
    AxisLock, CameraController, JogInput, JogMapping, JogSession, RecallOptions, RecallReport,
    wake_camera,
};
pub use shot::{LinkedCameraPose, Shot, ShotStore};
pub use visca::{PanTiltPosition, ViscaTransport};
pub use ws::{StatusSnapshot, StatusWatcher};
