//! Unlimited software shot definitions and persistent JSON shot storage.

use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::http::{ExposureSettings, FocusSettings, WhiteBalanceSettings};
use crate::visca::validate_pan_tilt_degrees;

/// One additional camera's pose linked to a multi-camera [`Shot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkedCameraPose {
    /// Stable UUID of the linked camera profile.
    pub camera_id: Uuid,
    /// Target pan angle in degrees.
    pub pan_deg: f64,
    /// Target tilt angle in degrees (negative = downward on inverted mount).
    pub tilt_deg: f64,
    /// Target zoom ratio (`1.0..=12.0`).
    pub zoom: f64,
    /// Target global roll trim in degrees (`-10.0..=10.0`).
    pub roll_bias: f64,
    /// Optional physical roll motor encoder angle (`x_joint_angle`) captured with the pose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_joint_deg: Option<f64>,
    /// Optional per-pose override for motor-encoder roll trim (`None` = inherit camera default,
    /// `Some(false)` = hold exact `roll_bias`, `Some(true)` = always trim to `roll_joint_deg`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_encoder_trim: Option<bool>,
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

impl LinkedCameraPose {
    /// Validate finite numeric fields and mechanical bounds on this linked pose.
    pub fn validate(&self) -> Result<()> {
        validate_pan_tilt_degrees(self.pan_deg, self.tilt_deg)?;
        if !self.zoom.is_finite() || !(1.0..=12.0).contains(&self.zoom) {
            return Err(Error::InvalidParameter(format!(
                "linked pose zoom must be finite within [1.0, 12.0], got {}",
                self.zoom
            )));
        }
        if !self.roll_bias.is_finite() || !(-10.0..=10.0).contains(&self.roll_bias) {
            return Err(Error::InvalidParameter(format!(
                "linked pose roll_bias must be finite within [-10.0, 10.0], got {}",
                self.roll_bias
            )));
        }
        if let Some(j) = self.roll_joint_deg
            && !j.is_finite()
        {
            return Err(Error::InvalidParameter(format!(
                "linked pose roll_joint_deg must be finite, got {j}"
            )));
        }
        Ok(())
    }

    /// Materialize this linked pose as a single-camera [`Shot`] for recall execution.
    pub fn as_shot(&self, id: Uuid, name: String) -> Shot {
        Shot {
            id,
            name,
            camera_id: Some(self.camera_id),
            pan_deg: self.pan_deg,
            tilt_deg: self.tilt_deg,
            zoom: self.zoom,
            roll_bias: self.roll_bias,
            roll_joint_deg: self.roll_joint_deg,
            roll_encoder_trim: self.roll_encoder_trim,
            exposure: self.exposure.clone(),
            white_balance: self.white_balance.clone(),
            focus: self.focus.clone(),
            linked_poses: Vec::new(),
        }
    }
}

/// A saved camera framing preset stored by Nadir (unlimited count, not tied to hardware slots 0..=2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shot {
    /// Stable unique identifier (migrated & persisted when loading legacy shot files without `id`).
    pub id: Uuid,
    /// Human-readable shot name (e.g. `"Keyboard & Mouse"`).
    pub name: String,
    /// Optional owning camera profile UUID (`None` for legacy single-camera shots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_id: Option<Uuid>,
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
    /// Optional per-shot override for motor-encoder roll trim (`None` = inherit camera default,
    /// `Some(false)` = hold exact `roll_bias`, `Some(true)` = always trim to `roll_joint_deg`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_encoder_trim: Option<bool>,
    /// Optional exposure settings to apply on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure: Option<ExposureSettings>,
    /// Optional white balance settings to apply on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub white_balance: Option<WhiteBalanceSettings>,
    /// Optional focus settings to apply on recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<FocusSettings>,
    /// Optional additional camera poses linked to this shot for synchronized multi-camera recall.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_poses: Vec<LinkedCameraPose>,
}

impl Shot {
    /// Resolve whether motor-encoder roll trim should run for this shot given the camera default.
    pub fn effective_roll_encoder_trim(&self, camera_default: bool) -> bool {
        self.roll_encoder_trim.unwrap_or(camera_default)
    }

    /// Returns `true` when this shot carries linked poses for additional cameras.
    pub fn is_linked(&self) -> bool {
        !self.linked_poses.is_empty()
    }

    /// Returns whether this shot applies to `camera_id` (as primary owner, legacy unassigned, or linked).
    pub fn applies_to_camera(&self, camera_id: Uuid) -> bool {
        self.camera_id.is_none()
            || self.camera_id == Some(camera_id)
            || self
                .linked_poses
                .iter()
                .any(|pose| pose.camera_id == camera_id)
    }

    /// Resolve the single-camera target pose for `camera_id`, if this shot targets it.
    pub fn pose_for_camera(&self, camera_id: Uuid) -> Option<Shot> {
        if self.camera_id.is_none() || self.camera_id == Some(camera_id) {
            return Some(Shot {
                linked_poses: Vec::new(),
                ..self.clone()
            });
        }
        self.linked_poses
            .iter()
            .find(|pose| pose.camera_id == camera_id)
            .map(|pose| pose.as_shot(self.id, self.name.clone()))
    }

    /// Validate finite numeric fields and mechanical bounds on this shot.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(Error::InvalidParameter(
                "shot name must not be empty".to_owned(),
            ));
        }
        validate_pan_tilt_degrees(self.pan_deg, self.tilt_deg)?;
        if !self.zoom.is_finite() || !(1.0..=12.0).contains(&self.zoom) {
            return Err(Error::InvalidParameter(format!(
                "shot zoom must be finite within [1.0, 12.0], got {}",
                self.zoom
            )));
        }
        if !self.roll_bias.is_finite() || !(-10.0..=10.0).contains(&self.roll_bias) {
            return Err(Error::InvalidParameter(format!(
                "shot roll_bias must be finite within [-10.0, 10.0], got {}",
                self.roll_bias
            )));
        }
        if let Some(j) = self.roll_joint_deg
            && !j.is_finite()
        {
            return Err(Error::InvalidParameter(format!(
                "shot roll_joint_deg must be finite, got {j}"
            )));
        }
        if self.camera_id.is_none() && !self.linked_poses.is_empty() {
            return Err(Error::InvalidParameter(
                "shot with linked_poses must specify a primary camera_id".to_owned(),
            ));
        }
        let mut seen = std::collections::HashSet::with_capacity(self.linked_poses.len());
        for linked in &self.linked_poses {
            if self.camera_id == Some(linked.camera_id) {
                return Err(Error::InvalidParameter(format!(
                    "linked pose camera_id {} duplicates primary shot camera_id",
                    linked.camera_id
                )));
            }
            if !seen.insert(linked.camera_id) {
                return Err(Error::InvalidParameter(format!(
                    "duplicate linked pose camera_id {}",
                    linked.camera_id
                )));
            }
            linked.validate()?;
        }
        Ok(())
    }
}

/// Raw deserialization representation allowing legacy entries without an `id` field.
#[derive(Debug, Clone, Deserialize)]
struct RawShot {
    #[serde(default)]
    id: Option<Uuid>,
    name: String,
    #[serde(default)]
    camera_id: Option<Uuid>,
    pan_deg: f64,
    tilt_deg: f64,
    zoom: f64,
    roll_bias: f64,
    #[serde(default)]
    roll_joint_deg: Option<f64>,
    #[serde(default)]
    roll_encoder_trim: Option<bool>,
    #[serde(default)]
    exposure: Option<ExposureSettings>,
    #[serde(default)]
    white_balance: Option<WhiteBalanceSettings>,
    #[serde(default)]
    focus: Option<FocusSettings>,
    #[serde(default)]
    linked_poses: Vec<LinkedCameraPose>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RawShotFile {
    #[serde(default)]
    shots: Vec<RawShot>,
}

#[derive(Debug, Clone, Serialize)]
struct ShotFileRef<'a> {
    shots: &'a [Shot],
}

/// Persistent JSON-backed store for an unlimited list of [`Shot`] presets.
///
/// Every mutation persists atomically *before* committing in-memory state so a failed
/// disk write never leaves the store diverged from disk.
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
    ///
    /// If any legacy entries lacked an `id`, stable UUIDs are assigned and persisted
    /// immediately so `boot_shot_id` and Stream Deck bindings survive restarts.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let mut migrated = false;
        let shots = if path.exists() {
            let text = std::fs::read_to_string(&path).map_err(|source| Error::Io {
                context: format!("reading shot store {}", path.display()),
                source,
            })?;
            let parsed: RawShotFile =
                serde_json::from_str(&text).map_err(|source| Error::Json {
                    context: format!("parsing shot store {}", path.display()),
                    source,
                })?;
            parsed
                .shots
                .into_iter()
                .map(|raw| {
                    let id = match raw.id {
                        Some(id) => id,
                        None => {
                            migrated = true;
                            Uuid::new_v4()
                        }
                    };
                    Shot {
                        id,
                        name: raw.name,
                        camera_id: raw.camera_id,
                        pan_deg: raw.pan_deg,
                        tilt_deg: raw.tilt_deg,
                        zoom: raw.zoom,
                        roll_bias: raw.roll_bias,
                        roll_joint_deg: raw.roll_joint_deg,
                        roll_encoder_trim: raw.roll_encoder_trim,
                        exposure: raw.exposure,
                        white_balance: raw.white_balance,
                        focus: raw.focus,
                        linked_poses: raw.linked_poses,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let store = Self { path, shots };
        if migrated {
            store.save()?;
        }
        Ok(store)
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
    /// Rejects updates by ID that collide with another shot's name. Preserves the existing
    /// shot's stable `id` when updating by name.
    pub fn upsert(&mut self, mut shot: Shot) -> Result<Shot> {
        shot.name = shot.name.trim().to_owned();
        shot.validate()?;

        let mut next = self.shots.clone();
        if let Some(existing_pos) = next.iter().position(|s| s.id == shot.id) {
            if next
                .iter()
                .any(|s| s.id != shot.id && s.name.eq_ignore_ascii_case(&shot.name))
            {
                return Err(Error::InvalidParameter(format!(
                    "a shot named {:?} already exists",
                    shot.name
                )));
            }
            next[existing_pos] = shot.clone();
        } else if let Some(existing) = next
            .iter_mut()
            .find(|s| s.name.eq_ignore_ascii_case(&shot.name))
        {
            // Refuse to silently overwrite a shot owned by a different camera (preserves Stream Deck UUID bindings).
            if let (Some(existing_cam), Some(new_cam)) = (existing.camera_id, shot.camera_id)
                && existing_cam != new_cam
            {
                return Err(Error::InvalidParameter(format!(
                    "a shot named {:?} already exists on another camera; pick a unique name or link it",
                    shot.name
                )));
            }
            shot.id = existing.id;
            *existing = shot.clone();
        } else {
            next.push(shot.clone());
        }

        write_shots_atomic(&self.path, &next)?;
        self.shots = next;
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
        let mut next = self.shots.clone();
        if next
            .iter()
            .any(|s| s.id != id && s.name.eq_ignore_ascii_case(trimmed))
        {
            return Err(Error::InvalidParameter(format!(
                "a shot named {trimmed:?} already exists"
            )));
        }
        let target = next
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| Error::ShotNotFound(id.to_string()))?;
        target.name = trimmed.to_owned();
        let updated = target.clone();

        write_shots_atomic(&self.path, &next)?;
        self.shots = next;
        Ok(updated)
    }

    /// Remove a shot by `id` and persist the updated list.
    pub fn delete(&mut self, id: Uuid) -> Result<Shot> {
        let mut next = self.shots.clone();
        let pos = next
            .iter()
            .position(|s| s.id == id)
            .ok_or_else(|| Error::ShotNotFound(id.to_string()))?;
        let removed = next.remove(pos);

        write_shots_atomic(&self.path, &next)?;
        self.shots = next;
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

        write_shots_atomic(&self.path, &reordered)?;
        self.shots = reordered;
        Ok(())
    }

    /// Persist shots atomically (write sibling temp file, then rename).
    pub fn save(&self) -> Result<()> {
        write_shots_atomic(&self.path, &self.shots)
    }
}

fn write_shots_atomic(path: &Path, shots: &[Shot]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| Error::Io {
            context: format!("creating directory {}", parent.display()),
            source,
        })?;
    }
    let text =
        serde_json::to_string_pretty(&ShotFileRef { shots }).map_err(|source| Error::Json {
            context: "serializing shot store".to_owned(),
            source,
        })?;
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("shots.json"),
        Uuid::new_v4()
    );
    let tmp_path = path.with_file_name(tmp_name);
    std::fs::write(&tmp_path, format!("{text}\n")).map_err(|source| Error::Io {
        context: format!("writing temporary shot store {}", tmp_path.display()),
        source,
    })?;
    if let Err(source) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(Error::Io {
            context: format!(
                "replacing shot store {} from {}",
                path.display(),
                tmp_path.display()
            ),
            source,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("nadir-test-{label}-{}.json", Uuid::new_v4()))
    }

    fn sample_shot(name: &str) -> Shot {
        Shot {
            id: Uuid::new_v4(),
            name: name.to_owned(),
            camera_id: None,
            pan_deg: 0.0,
            tilt_deg: -20.0,
            zoom: 2.0,
            roll_bias: 0.0,
            roll_joint_deg: None,
            roll_encoder_trim: None,
            exposure: None,
            white_balance: None,
            focus: None,
            linked_poses: Vec::new(),
        }
    }

    #[test]
    fn linked_shot_validation_and_roundtrip() {
        let path = temp_store_path("linked");
        let cam_a = Uuid::new_v4();
        let cam_b = Uuid::new_v4();
        let mut store = ShotStore::open(&path).unwrap();

        let mut shot = sample_shot("Dual Desk");
        shot.camera_id = Some(cam_a);
        shot.linked_poses.push(LinkedCameraPose {
            camera_id: cam_b,
            pan_deg: 15.0,
            tilt_deg: -35.0,
            zoom: 1.5,
            roll_bias: -1.0,
            roll_joint_deg: Some(2.5),
            roll_encoder_trim: Some(false),
            exposure: None,
            white_balance: None,
            focus: None,
        });
        let saved = store.upsert(shot).unwrap();
        assert!(saved.is_linked());
        assert!(saved.applies_to_camera(cam_a));
        assert!(saved.applies_to_camera(cam_b));
        assert!(!saved.applies_to_camera(Uuid::new_v4()));
        assert_eq!(saved.pose_for_camera(cam_b).unwrap().pan_deg, 15.0);
        assert_eq!(
            saved.pose_for_camera(cam_b).unwrap().roll_encoder_trim,
            Some(false)
        );
        assert!(
            !saved
                .pose_for_camera(cam_b)
                .unwrap()
                .effective_roll_encoder_trim(true)
        );
        assert!(saved.effective_roll_encoder_trim(true));
        assert!(!saved.effective_roll_encoder_trim(false));

        let reloaded = ShotStore::open(&path).unwrap();
        assert_eq!(reloaded.shots()[0].linked_poses.len(), 1);
        assert_eq!(reloaded.shots()[0].camera_id, Some(cam_a));
        assert_eq!(
            reloaded.shots()[0].linked_poses[0].roll_encoder_trim,
            Some(false)
        );

        // Duplicate camera_id matching primary must be rejected.
        let mut bad = saved.clone();
        bad.linked_poses.push(LinkedCameraPose {
            camera_id: cam_a,
            pan_deg: 0.0,
            tilt_deg: 0.0,
            zoom: 1.0,
            roll_bias: 0.0,
            roll_joint_deg: None,
            roll_encoder_trim: None,
            exposure: None,
            white_balance: None,
            focus: None,
        });
        assert!(bad.validate().is_err());

        // Linked poses without a primary camera_id must be rejected.
        let mut no_owner = saved.clone();
        no_owner.camera_id = None;
        assert!(no_owner.validate().is_err());

        // Saving a shot with the same name on a different camera must not silently overwrite cam_a's shot.
        let mut collide_other_cam = sample_shot("Dual Desk");
        collide_other_cam.camera_id = Some(cam_b);
        assert!(store.upsert(collide_other_cam).is_err());
        assert_eq!(store.get_by_id(saved.id).unwrap().camera_id, Some(cam_a));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn migrates_legacy_shot_ids_persistently_and_preserves_id_on_name_upsert() {
        let path = temp_store_path("legacy");
        std::fs::write(
            &path,
            r#"{"shots":[{"name":"Piano","pan_deg":2.25,"tilt_deg":-30.0,"zoom":2.0,"roll_bias":0.4,"roll_joint_deg":-1.17}]}"#,
        )
        .unwrap();

        let store1 = ShotStore::open(&path).unwrap();
        let original_id = store1.shots()[0].id;

        // Reopening must produce the exact same migrated UUID.
        let mut store2 = ShotStore::open(&path).unwrap();
        assert_eq!(store2.shots()[0].id, original_id);

        let updated = store2
            .upsert(Shot {
                id: Uuid::new_v4(),
                name: "piano".to_owned(),
                camera_id: None,
                pan_deg: 2.3,
                tilt_deg: -30.1,
                zoom: 2.1,
                roll_bias: 0.5,
                roll_joint_deg: Some(-1.1),
                roll_encoder_trim: Some(true),
                exposure: None,
                white_balance: None,
                focus: None,
                linked_poses: Vec::new(),
            })
            .unwrap();
        assert_eq!(updated.id, original_id);
        assert_eq!(store2.shots().len(), 1);
        assert_eq!(store2.shots()[0].zoom, 2.1);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn upsert_by_id_rejects_duplicate_name_and_crud_roundtrips() {
        let path = temp_store_path("crud");
        let mut store = ShotStore::open(&path).unwrap();

        let s1 = store.upsert(sample_shot("Desk")).unwrap();
        let s2 = store.upsert(sample_shot("Keys")).unwrap();

        // Updating s2 with s1's name must fail without mutating store.
        let mut collide = s2.clone();
        collide.name = "desk".to_owned();
        assert!(store.upsert(collide).is_err());
        assert_eq!(store.get_by_id(s2.id).unwrap().name, "Keys");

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

    #[test]
    fn failed_save_does_not_mutate_in_memory_shots() {
        let dir = std::env::temp_dir().join(format!("nadir-dir-as-file-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = ShotStore {
            path: dir.clone(),
            shots: vec![sample_shot("Desk")],
        };
        let id = store.shots()[0].id;
        // Renaming a temp file over an existing directory fails on disk.
        assert!(store.delete(id).is_err());
        assert_eq!(store.shots().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
