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

/// Application and camera configuration for Nadir.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// Camera LAN IP address (configured by user via config, env, or CLI).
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
        }
    }
}

impl Config {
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
        let cfg = Config {
            camera_ip: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))),
            api_port: 18000,
            default_speed: 14,
            inverted_mount: true,
            singularity_arc_enabled: true,
            roll_encoder_trim_enabled: true,
            roll_encoder_deadband_deg: 0.15,
            boot_shot_id: Some(Uuid::new_v4()),
        };
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, cfg);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_config_file_returns_defaults() {
        let path = std::env::temp_dir().join(format!("nadir-missing-{}.toml", Uuid::new_v4()));
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, Config::default());
        assert!(loaded.camera_ip.is_none());
    }
}
