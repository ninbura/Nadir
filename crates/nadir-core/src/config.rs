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
    /// Optional preferred preview render resolution `(width, height)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_resolution: Option<(u32, u32)>,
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
        };
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, cfg);
        let _ = std::fs::remove_file(&path);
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
}
