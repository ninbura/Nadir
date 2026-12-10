//! Persistent user configuration (`config.toml`) and environment overrides.
//!
//! Camera IP and settings always come from config, environment variables
//! (`NADIR_CAMERA_IP`, `NADIR_API_PORT`), or CLI flags — never hard-coded.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};

/// Default local WebSocket API port on `127.0.0.1`.
pub const DEFAULT_API_PORT: u16 = 17942;

/// Default VISCA pan/tilt recall speed (`1..=24`).
pub const DEFAULT_RECALL_SPEED: u8 = 16;

/// Default motor-encoder roll trim deadband in degrees.
pub const DEFAULT_ROLL_ENCODER_DEADBAND_DEG: f64 = 0.15;

/// Deterministic UUID assigned to the initial migrated `"Camera 1"` profile when loading a
/// legacy single-camera config (ensures shots saved before config persistence keep matching
/// across restarts).
pub const DEFAULT_CAMERA_ID: Uuid = Uuid::from_u128(0x6e616469_722d6361_6d657261_00000001);

/// Deterministic CoreMediaIO device UUID for the primary `"Nadir Camera 1"` virtual camera.
/// Matches the bootstrap device registered by `NadirCameraExtension`.
pub const DEFAULT_VIRTUAL_CAMERA_ID: Uuid = Uuid::from_u128(0x6e616469_722d7663_616d2d64_65760001);

/// Deterministic CoreMediaIO source stream UUID for the primary virtual camera.
pub const DEFAULT_VIRTUAL_CAMERA_SOURCE_STREAM_ID: Uuid =
    Uuid::from_u128(0x6e616469_722d7663_616d2d73_72630001);

/// Deterministic CoreMediaIO sink stream UUID for the primary virtual camera.
pub const DEFAULT_VIRTUAL_CAMERA_SINK_STREAM_ID: Uuid =
    Uuid::from_u128(0x6e616469_722d7663_616d2d73_6e6b0001);

/// Maximum number of dynamic virtual cameras Nadir exposes simultaneously.
pub const MAX_VIRTUAL_CAMERAS: usize = 8;

/// Persistent configuration for one virtual camera output exposed by Nadir's macOS `CMIOExtension`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualCameraConfig {
    /// Stable CoreMediaIO device UUID (`CMIOExtensionDevice.deviceID`).
    pub id: Uuid,
    /// Stable CoreMediaIO source stream UUID (consumer apps read frames here).
    pub source_stream_id: Uuid,
    /// Stable CoreMediaIO sink stream UUID (Nadir pushes frames here).
    pub sink_stream_id: Uuid,
    /// User-visible camera name shown in macOS camera pickers (e.g. `"Nadir Camera 1"`).
    pub name: String,
    /// Whether Nadir actively publishes frames to this virtual camera while capture runs.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional output resolution `(width, height)`. `None` passes through the capture resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_resolution: Option<(u32, u32)>,
    /// When `true`, the macOS `CMIOExtension` clocks the latest frame out at a constant frame rate
    /// (repeating the latest frame on brief source dips). When `false` (default), frames pass
    /// through immediately for minimum latency.
    #[serde(default)]
    pub constant_fps: bool,
}

impl VirtualCameraConfig {
    /// Create the default primary virtual camera matching the extension's bootstrap UUIDs.
    pub fn default_primary() -> Self {
        Self {
            id: DEFAULT_VIRTUAL_CAMERA_ID,
            source_stream_id: DEFAULT_VIRTUAL_CAMERA_SOURCE_STREAM_ID,
            sink_stream_id: DEFAULT_VIRTUAL_CAMERA_SINK_STREAM_ID,
            name: "Nadir Camera 1".to_owned(),
            enabled: true,
            output_resolution: None,
            constant_fps: false,
        }
    }

    /// Create a new dynamic virtual camera with fresh random stable UUIDs.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            source_stream_id: Uuid::new_v4(),
            sink_stream_id: Uuid::new_v4(),
            name: name.into(),
            enabled: true,
            output_resolution: None,
            constant_fps: false,
        }
    }
}

/// Desktop UI color theme preference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppTheme {
    /// Deep dark studio palette (default).
    #[default]
    Dark,
    /// Clean high-contrast light palette.
    Light,
}

/// Persistent profile for one configured camera.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CameraProfile {
    /// Stable unique identifier for this camera profile.
    pub id: Uuid,
    /// User-assigned display label (e.g. `"Overhead"`, `"Side Angle"`).
    pub name: String,
    /// Camera LAN IP address, if configured.
    #[serde(default)]
    pub ip: Option<IpAddr>,
    /// Default VISCA pan/tilt speed (`1..=24`) for shot recalls and moves.
    #[serde(default = "default_recall_speed")]
    pub default_speed: u8,
    /// Whether this camera is mounted inverted / upside down (controls jog sign convention).
    #[serde(default = "default_true")]
    pub inverted_mount: bool,
    /// Whether cross-center steep moves arc through a shallower waypoint to avoid `-90°` roll lock.
    #[serde(default = "default_true")]
    pub singularity_arc_enabled: bool,
    /// Whether shot recalls trim `roll_bias` to match saved `roll_joint_deg` encoder angles.
    #[serde(default = "default_true")]
    pub roll_encoder_trim_enabled: bool,
    /// Minimum `x_joint_angle` error in degrees before firing a `roll_bias` trim step.
    #[serde(default = "default_roll_deadband")]
    pub roll_encoder_deadband_deg: f64,
    /// Optional shot ID to recall automatically after waking from hibernate.
    #[serde(default)]
    pub boot_shot_id: Option<Uuid>,
    /// Optional preferred local UVC preview device name for this camera.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_device: Option<String>,
    /// Optional preferred GPUI preview render resolution `(width, height)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_resolution: Option<(u32, u32)>,
    /// Optional hardware UVC capture resolution `(width, height)` (`None` = Auto / highest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_resolution: Option<(u32, u32)>,
    /// Optional locked hardware capture frame rate in fps (`None` = Auto, or e.g. 24/30/60/120).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_fps: Option<u32>,
    /// Whether Nadir retains exclusive AVFoundation configuration ownership while capturing.
    /// `false` (default) uses cooperative configure -> start -> unlock mode.
    #[serde(default)]
    pub lock_capture_config: bool,
}

impl CameraProfile {
    /// Create a new camera profile with sensible defaults.
    pub fn new(name: impl Into<String>, ip: Option<IpAddr>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            ip,
            default_speed: DEFAULT_RECALL_SPEED,
            inverted_mount: true,
            singularity_arc_enabled: true,
            roll_encoder_trim_enabled: true,
            roll_encoder_deadband_deg: DEFAULT_ROLL_ENCODER_DEADBAND_DEG,
            boot_shot_id: None,
            preview_device: None,
            preview_resolution: None,
            capture_resolution: None,
            capture_fps: None,
            lock_capture_config: false,
        }
    }
}

/// Application and camera configuration for Nadir.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// Camera LAN IP address (mirrored from active camera for backwards compatibility).
    #[serde(default)]
    pub camera_ip: Option<IpAddr>,
    /// Port for Nadir's local `127.0.0.1` WebSocket API.
    #[serde(default = "default_api_port")]
    pub api_port: u16,
    /// Default VISCA pan/tilt speed (`1..=24`) for shot recalls.
    #[serde(default = "default_recall_speed")]
    pub default_speed: u8,
    /// Whether the camera is mounted inverted / upside down (controls jog sign convention).
    #[serde(default = "default_true")]
    pub inverted_mount: bool,
    /// Whether cross-center steep moves arc through a shallower waypoint to avoid `-90°` roll wrapping.
    #[serde(default = "default_true")]
    pub singularity_arc_enabled: bool,
    /// Whether shot recalls trim `roll_bias` to match saved `roll_joint_deg` encoder angles.
    #[serde(default = "default_true")]
    pub roll_encoder_trim_enabled: bool,
    /// Minimum `x_joint_angle` error in degrees before firing a `roll_bias` trim step.
    #[serde(default = "default_roll_deadband")]
    pub roll_encoder_deadband_deg: f64,
    /// Optional shot ID to recall automatically after waking from hibernate.
    #[serde(default)]
    pub boot_shot_id: Option<Uuid>,
    /// Preferred desktop UI color theme (`dark` or `light`).
    #[serde(default)]
    pub theme: AppTheme,
    /// Configured camera profiles (migrated automatically from top-level fields when empty).
    #[serde(default)]
    pub cameras: Vec<CameraProfile>,
    /// Currently selected active camera profile UUID.
    #[serde(default)]
    pub active_camera_id: Option<Uuid>,
    /// Configured dynamic virtual cameras exposed by Nadir's macOS `CMIOExtension`.
    #[serde(default)]
    pub virtual_cameras: Vec<VirtualCameraConfig>,
}

fn default_api_port() -> u16 {
    DEFAULT_API_PORT
}

fn default_recall_speed() -> u8 {
    DEFAULT_RECALL_SPEED
}

fn default_true() -> bool {
    true
}

fn default_roll_deadband() -> f64 {
    DEFAULT_ROLL_ENCODER_DEADBAND_DEG
}

impl Default for Config {
    fn default() -> Self {
        Self {
            camera_ip: None,
            api_port: DEFAULT_API_PORT,
            default_speed: DEFAULT_RECALL_SPEED,
            inverted_mount: true,
            singularity_arc_enabled: true,
            roll_encoder_trim_enabled: true,
            roll_encoder_deadband_deg: DEFAULT_ROLL_ENCODER_DEADBAND_DEG,
            boot_shot_id: None,
            theme: AppTheme::Dark,
            cameras: Vec::new(),
            active_camera_id: None,
            virtual_cameras: Vec::new(),
        }
    }
}

impl Config {
    /// Ensure at least one [`CameraProfile`] exists and `active_camera_id` points to a valid profile.
    ///
    /// Legacy configs that only populated top-level `camera_ip` / motion fields are migrated
    /// seamlessly into a single default `"Camera 1"` profile using [`DEFAULT_CAMERA_ID`].
    pub fn ensure_cameras(&mut self) -> Uuid {
        if self.cameras.is_empty() {
            let profile = CameraProfile {
                id: DEFAULT_CAMERA_ID,
                name: "Camera 1".to_owned(),
                ip: self.camera_ip,
                default_speed: self.default_speed.clamp(1, 24),
                inverted_mount: self.inverted_mount,
                singularity_arc_enabled: self.singularity_arc_enabled,
                roll_encoder_trim_enabled: self.roll_encoder_trim_enabled,
                roll_encoder_deadband_deg: self.roll_encoder_deadband_deg,
                boot_shot_id: self.boot_shot_id,
                preview_device: None,
                preview_resolution: None,
                capture_resolution: None,
                capture_fps: None,
                lock_capture_config: false,
            };
            let id = profile.id;
            self.cameras.push(profile);
            self.active_camera_id = Some(id);
            return id;
        }
        let valid_active = self
            .active_camera_id
            .filter(|id| self.cameras.iter().any(|c| c.id == *id));
        let active_id = valid_active.unwrap_or(self.cameras[0].id);
        self.active_camera_id = Some(active_id);
        self.sync_legacy_fields_from_active();
        active_id
    }

    /// Ensure at least one primary [`VirtualCameraConfig`] exists so Nadir always has a
    /// stable bootstrap virtual camera matching `NadirCameraExtension`.
    pub fn ensure_virtual_cameras(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.virtual_cameras.retain(|vc| seen.insert(vc.id));

        if let Some(pos) = self
            .virtual_cameras
            .iter()
            .position(|vc| vc.id == DEFAULT_VIRTUAL_CAMERA_ID)
        {
            if pos != 0 {
                let primary = self.virtual_cameras.remove(pos);
                self.virtual_cameras.insert(0, primary);
            }
        } else {
            self.virtual_cameras
                .insert(0, VirtualCameraConfig::default_primary());
        }

        if self.virtual_cameras.len() > MAX_VIRTUAL_CAMERAS {
            self.virtual_cameras.truncate(MAX_VIRTUAL_CAMERAS);
        }
        for (idx, vc) in self.virtual_cameras.iter_mut().enumerate() {
            if vc.name.trim().is_empty() {
                vc.name = format!("Nadir Camera {}", idx + 1);
            }
        }
    }

    /// Borrow the currently selected camera profile, if initialized.
    pub fn active_camera(&self) -> Option<&CameraProfile> {
        let id = self.active_camera_id?;
        self.cameras.iter().find(|c| c.id == id)
    }

    /// Mutably borrow the currently selected camera profile, if initialized.
    pub fn active_camera_mut(&mut self) -> Option<&mut CameraProfile> {
        let id = self.active_camera_id?;
        self.cameras.iter_mut().find(|c| c.id == id)
    }

    /// Look up a configured camera profile by UUID.
    pub fn camera_by_id(&self, id: Uuid) -> Option<&CameraProfile> {
        self.cameras.iter().find(|c| c.id == id)
    }

    /// Mutably look up a configured camera profile by UUID.
    pub fn camera_by_id_mut(&mut self, id: Uuid) -> Option<&mut CameraProfile> {
        self.cameras.iter_mut().find(|c| c.id == id)
    }

    /// Mirror the active camera profile's settings into the legacy top-level fields.
    pub fn sync_legacy_fields_from_active(&mut self) {
        if let Some(cam) = self.active_camera().cloned() {
            self.camera_ip = cam.ip;
            self.default_speed = cam.default_speed.clamp(1, 24);
            self.inverted_mount = cam.inverted_mount;
            self.singularity_arc_enabled = cam.singularity_arc_enabled;
            self.roll_encoder_trim_enabled = cam.roll_encoder_trim_enabled;
            self.roll_encoder_deadband_deg = cam.roll_encoder_deadband_deg;
            self.boot_shot_id = cam.boot_shot_id;
        }
    }

    /// Resolve the default platform-specific config path (`config.toml`).
    pub fn default_path() -> Result<PathBuf> {
        let dirs = ProjectDirs::from("com", "ninbura", "nadir").ok_or(Error::MissingAppDirs)?;
        Ok(dirs.config_dir().join("config.toml"))
    }

    /// Load configuration from `path` (returning defaults if the file does not exist yet).
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path).map_err(|source| Error::Io {
            context: format!("reading config {}", path.display()),
            source,
        })?;
        toml::from_str(&text).map_err(|err| Error::ConfigToml {
            context: format!("parsing config {}", path.display()),
            message: err.to_string(),
        })
    }

    /// Overlay `NADIR_CAMERA_IP` and `NADIR_API_PORT` environment variables onto this config.
    pub fn apply_env(&mut self) -> Result<()> {
        if let Ok(raw_ip) = std::env::var("NADIR_CAMERA_IP")
            && !raw_ip.trim().is_empty()
        {
            let parsed = raw_ip.trim().parse::<IpAddr>().map_err(|err| {
                Error::InvalidParameter(format!("invalid NADIR_CAMERA_IP {raw_ip:?}: {err}"))
            })?;
            self.camera_ip = Some(parsed);
            if let Some(active) = self.active_camera_mut() {
                active.ip = Some(parsed);
            }
        }
        if let Ok(raw_port) = std::env::var("NADIR_API_PORT")
            && !raw_port.trim().is_empty()
        {
            let parsed = raw_port.trim().parse::<u16>().map_err(|err| {
                Error::InvalidParameter(format!("invalid NADIR_API_PORT {raw_port:?}: {err}"))
            })?;
            self.api_port = parsed;
        }
        Ok(())
    }

    /// Save configuration to `path` atomically as TOML (creating parent directories if needed).
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                context: format!("creating config directory {}", parent.display()),
                source,
            })?;
        }
        let text = toml::to_string_pretty(self).map_err(|err| Error::ConfigToml {
            context: "serializing config".to_owned(),
            message: err.to_string(),
        })?;
        let tmp_name = format!(
            ".{}.tmp.{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("config.toml"),
            Uuid::new_v4()
        );
        let tmp_path = path.with_file_name(tmp_name);
        std::fs::write(&tmp_path, text).map_err(|source| Error::Io {
            context: format!("writing temporary config {}", tmp_path.display()),
            source,
        })?;
        if let Err(source) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(Error::Io {
                context: format!(
                    "replacing config {} from {}",
                    path.display(),
                    tmp_path.display()
                ),
                source,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn toml_roundtrip_preserves_fields() {
        let path = std::env::temp_dir().join(format!("nadir-cfg-{}.toml", Uuid::new_v4()));
        let cam1 = CameraProfile::new("Overhead", Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))));
        let cam2 = CameraProfile::new("Side", Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11))));
        let cfg = Config {
            camera_ip: cam1.ip,
            api_port: 18000,
            default_speed: 14,
            inverted_mount: true,
            singularity_arc_enabled: true,
            roll_encoder_trim_enabled: true,
            roll_encoder_deadband_deg: 0.15,
            boot_shot_id: Some(Uuid::new_v4()),
            theme: AppTheme::Light,
            active_camera_id: Some(cam1.id),
            cameras: vec![cam1, cam2],
            virtual_cameras: vec![
                VirtualCameraConfig::default_primary(),
                VirtualCameraConfig {
                    output_resolution: Some((1920, 1080)),
                    constant_fps: true,
                    ..VirtualCameraConfig::new("Nadir Discord")
                },
            ],
        };
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, cfg);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ensure_virtual_cameras_seeds_primary_and_fixes_blank_names() {
        let mut cfg = Config::default();
        cfg.ensure_virtual_cameras();
        assert_eq!(cfg.virtual_cameras.len(), 1);
        assert_eq!(cfg.virtual_cameras[0].id, DEFAULT_VIRTUAL_CAMERA_ID);
        assert_eq!(cfg.virtual_cameras[0].name, "Nadir Camera 1");

        cfg.virtual_cameras[0].name = "   ".to_owned();
        cfg.ensure_virtual_cameras();
        assert_eq!(cfg.virtual_cameras[0].name, "Nadir Camera 1");

        // Primary at the end past MAX_VIRTUAL_CAMERAS is promoted to index 0 before truncation,
        // and duplicate IDs are removed.
        let mut extras: Vec<VirtualCameraConfig> = (0..MAX_VIRTUAL_CAMERAS + 2)
            .map(|i| VirtualCameraConfig::new(format!("Cam {i}")))
            .collect();
        let dup = extras[0].clone();
        extras.push(dup);
        extras.push(VirtualCameraConfig::default_primary());
        cfg.virtual_cameras = extras;
        cfg.ensure_virtual_cameras();
        assert_eq!(cfg.virtual_cameras.len(), MAX_VIRTUAL_CAMERAS);
        assert_eq!(cfg.virtual_cameras[0].id, DEFAULT_VIRTUAL_CAMERA_ID);
        assert_eq!(
            DEFAULT_VIRTUAL_CAMERA_ID.to_string().to_uppercase(),
            "6E616469-722D-7663-616D-2D6465760001"
        );
    }

    #[test]
    fn ensure_cameras_migrates_legacy_single_camera_fields() {
        let mut cfg = Config {
            camera_ip: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 42))),
            default_speed: 12,
            inverted_mount: false,
            ..Config::default()
        };
        let active_id = cfg.ensure_cameras();
        assert_eq!(cfg.cameras.len(), 1);
        assert_eq!(cfg.active_camera_id, Some(active_id));
        let cam = cfg.active_camera().unwrap();
        assert_eq!(cam.ip, Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 42))));
        assert_eq!(cam.default_speed, 12);
        assert!(!cam.inverted_mount);
    }

    #[test]
    fn missing_config_file_returns_defaults() {
        let path = std::env::temp_dir().join(format!("nadir-missing-{}.toml", Uuid::new_v4()));
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, Config::default());
        assert!(loaded.camera_ip.is_none());
    }

    #[test]
    fn legacy_virtual_camera_toml_without_constant_fps_defaults_false() {
        let raw = r#"
[[virtual_cameras]]
id = "6e616469-722d-7663-616d-2d6465760001"
source_stream_id = "6e616469-722d-7663-616d-2d7372630001"
sink_stream_id = "6e616469-722d-7663-616d-2d736e6b0001"
name = "Nadir Camera 1"
enabled = true
"#;
        let parsed: Config = toml::from_str(raw).unwrap();
        assert_eq!(parsed.virtual_cameras.len(), 1);
        assert!(!parsed.virtual_cameras[0].constant_fps);
    }
}
