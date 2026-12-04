//! Unlimited software shot definitions and persistent JSON shot storage.

use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::http::{ExposureSettings, FocusSettings, WhiteBalanceSettings};

/// A saved camera framing preset stored by Nadir (unlimited count, not tied to hardware slots 0..=2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shot {
    /// Stable unique identifier (auto-generated when loading legacy shot files without `id`).
    #[serde(default = "Uuid::new_v4")]
    pub id: Uuid,
    /// Human-readable shot name (e.g. `"Keyboard & Mouse"`).
    pub name: String,
    /// Target pan angle in degrees.
    pub pan_deg: f64,
    /// Target tilt angle in degrees (negative = downward on inverted mount).
    pub tilt_deg: f64,
    /// Target zoom ratio (`1.0..=12.0`).
    pub zoom: f64,
    /// Target global roll trim in degrees (`-10.0..=10.0`).
    pub roll_bias: f64,
    /// Optional physical roll motor encoder angle (`x_joint_angle`) captured with the shot.
    /// When set, recall trims `roll_bias` to match this angle, cancelling cold-wake IMU drift.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_joint_deg: Option<f64>,
    /// Optional exposure settings to apply on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure: Option<ExposureSettings>,
    /// Optional white balance settings to apply on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub white_balance: Option<WhiteBalanceSettings>,
    /// Optional focus settings to apply on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<FocusSettings>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ShotFile {
    #[serde(default)]
    shots: Vec<Shot>,
}

/// Persistent JSON-backed store for an unlimited list of [`Shot`] presets.
#[derive(Debug, Clone)]
pub struct ShotStore {
    path: PathBuf,
    shots: Vec<Shot>,
}

impl ShotStore {
    /// Resolve the default platform-specific shot store path (`shots.json`).
    pub fn default_path() -> Result<PathBuf> {
        let dirs = ProjectDirs::from("com", "ninbura", "nadir").ok_or(Error::MissingAppDirs)?;
        Ok(dirs.data_dir().join("shots.json"))
    }

    /// Open (or initialize empty if missing) a shot store at `path`.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let shots = if path.exists() {
            let text = std::fs::read_to_string(&path).map_err(|source| Error::Io {
                context: format!("reading shot store {}", path.display()),
                source,
            })?;
            let parsed: ShotFile = serde_json::from_str(&text).map_err(|source| Error::Json {
                context: format!("parsing shot store {}", path.display()),
                source,
            })?;
            parsed.shots
        } else {
            Vec::new()
        };
        Ok(Self { path, shots })
    }

    /// Path of the backing JSON file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return all saved shots in display order.
    pub fn shots(&self) -> &[Shot] {
        &self.shots
    }

    /// Look up a shot by its stable UUID.
    pub fn get_by_id(&self, id: Uuid) -> Option<&Shot> {
        self.shots.iter().find(|s| s.id == id)
    }

    /// Look up a shot by name (ASCII case-insensitive).
    pub fn get_by_name(&self, name: &str) -> Option<&Shot> {
        self.shots
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))
    }

    /// Insert a new shot or update an existing shot with the same `id` or case-insensitive `name`.
    ///
    /// When updating by name, the existing shot's stable `id` is preserved so external bindings stay valid.
    pub fn upsert(&mut self, mut shot: Shot) -> Result<Shot> {
        let trimmed = shot.name.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidParameter(
                "shot name must not be empty".to_owned(),
            ));
        }
        shot.name = trimmed.to_owned();

        if let Some(existing) = self.shots.iter_mut().find(|s| s.id == shot.id) {
            *existing = shot.clone();
        } else if let Some(existing) = self
            .shots
            .iter_mut()
            .find(|s| s.name.eq_ignore_ascii_case(&shot.name))
        {
            shot.id = existing.id;
            *existing = shot.clone();
        } else {
            self.shots.push(shot.clone());
        }
        self.save()?;
        Ok(shot)
    }

    /// Rename an existing shot by `id`.
    pub fn rename(&mut self, id: Uuid, new_name: impl Into<String>) -> Result<Shot> {
        let new_name = new_name.into();
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidParameter(
                "shot name must not be empty".to_owned(),
            ));
        }
        if self
            .shots
            .iter()
            .any(|s| s.id != id && s.name.eq_ignore_ascii_case(trimmed))
        {
            return Err(Error::InvalidParameter(format!(
                "a shot named {trimmed:?} already exists"
            )));
        }
        let target = self
            .shots
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| Error::ShotNotFound(id.to_string()))?;
        target.name = trimmed.to_owned();
        let updated = target.clone();
        self.save()?;
        Ok(updated)
    }

    /// Remove a shot by `id` and persist the updated list.
    pub fn delete(&mut self, id: Uuid) -> Result<Shot> {
        let pos = self
            .shots
            .iter()
            .position(|s| s.id == id)
            .ok_or_else(|| Error::ShotNotFound(id.to_string()))?;
        let removed = self.shots.remove(pos);
        self.save()?;
        Ok(removed)
    }

    /// Reorder shots to match `ordered_ids` (must contain the exact same set of IDs).
    pub fn reorder(&mut self, ordered_ids: &[Uuid]) -> Result<()> {
        if ordered_ids.len() != self.shots.len() {
            return Err(Error::InvalidParameter(format!(
                "reorder list has {} IDs, expected {}",
                ordered_ids.len(),
                self.shots.len()
            )));
        }
        let mut reordered = Vec::with_capacity(self.shots.len());
        for &id in ordered_ids {
            let shot = self
                .shots
                .iter()
                .find(|s| s.id == id)
                .ok_or_else(|| Error::ShotNotFound(id.to_string()))?;
            if reordered.iter().any(|s: &Shot| s.id == id) {
                return Err(Error::InvalidParameter(format!(
                    "duplicate shot id in reorder list: {id}"
                )));
            }
            reordered.push(shot.clone());
        }
        self.shots = reordered;
        self.save()
    }

    /// Persist shots atomically (write sibling temp file, then rename).
    pub fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                context: format!("creating directory {}", parent.display()),
                source,
            })?;
        }
        let payload = ShotFile {
            shots: self.shots.clone(),
        };
        let text = serde_json::to_string_pretty(&payload).map_err(|source| Error::Json {
            context: "serializing shot store".to_owned(),
            source,
        })?;
        let tmp_name = format!(
            ".{}.tmp.{}",
            self.path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("shots.json"),
            Uuid::new_v4()
        );
        let tmp_path = self.path.with_file_name(tmp_name);
        std::fs::write(&tmp_path, format!("{text}\n")).map_err(|source| Error::Io {
            context: format!("writing temporary shot store {}", tmp_path.display()),
            source,
        })?;
        if let Err(source) = std::fs::rename(&tmp_path, &self.path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(Error::Io {
                context: format!(
                    "replacing shot store {} from {}",
                    self.path.display(),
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

    fn temp_store_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("nadir-test-{label}-{}.json", Uuid::new_v4()))
    }

    #[test]
    fn loads_legacy_shot_file_without_ids_and_preserves_id_on_name_upsert() {
        let path = temp_store_path("legacy");
        std::fs::write(
            &path,
            r#"{"shots":[{"name":"Piano","pan_deg":2.25,"tilt_deg":-30.0,"zoom":2.0,"roll_bias":0.4,"roll_joint_deg":-1.17}]}"#,
        )
        .unwrap();

        let mut store = ShotStore::open(&path).unwrap();
        assert_eq!(store.shots().len(), 1);
        let original_id = store.shots()[0].id;
        assert_eq!(store.shots()[0].roll_joint_deg, Some(-1.17));

        let updated = store
            .upsert(Shot {
                id: Uuid::new_v4(),
                name: "piano".to_owned(),
                pan_deg: 2.3,
                tilt_deg: -30.1,
                zoom: 2.1,
                roll_bias: 0.5,
                roll_joint_deg: Some(-1.1),
                exposure: None,
                white_balance: None,
                focus: None,
            })
            .unwrap();
        assert_eq!(updated.id, original_id);
        assert_eq!(store.shots().len(), 1);
        assert_eq!(store.shots()[0].zoom, 2.1);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn crud_and_reorder_roundtrip() {
        let path = temp_store_path("crud");
        let mut store = ShotStore::open(&path).unwrap();

        let s1 = store
            .upsert(Shot {
                id: Uuid::new_v4(),
                name: "Desk".to_owned(),
                pan_deg: 0.0,
                tilt_deg: -20.0,
                zoom: 2.0,
                roll_bias: 0.0,
                roll_joint_deg: None,
                exposure: None,
                white_balance: None,
                focus: None,
            })
            .unwrap();
        let s2 = store
            .upsert(Shot {
                id: Uuid::new_v4(),
                name: "Keys".to_owned(),
                pan_deg: -25.0,
                tilt_deg: -40.0,
                zoom: 2.5,
                roll_bias: 5.0,
                roll_joint_deg: Some(-40.0),
                exposure: None,
                white_balance: None,
                focus: None,
            })
            .unwrap();

        store.rename(s1.id, "Wide Desk").unwrap();
        store.reorder(&[s2.id, s1.id]).unwrap();

        let reloaded = ShotStore::open(&path).unwrap();
        assert_eq!(reloaded.shots()[0].name, "Keys");
        assert_eq!(reloaded.shots()[1].name, "Wide Desk");

        store.delete(s2.id).unwrap();
        assert_eq!(store.shots().len(), 1);
        assert!(store.get_by_id(s2.id).is_none());

        let _ = std::fs::remove_file(&path);
    }
}
