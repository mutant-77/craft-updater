use crate::config::PreserveRules;
use crate::core::archive::{create_snapshot_zip, sha256_file, write_json_atomic};
use crate::core::events::{BackupReason, BackupSummary, BackupsState, CoreError};
use crate::core::version::Version;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_MAX_UNPINNED: usize = 5;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub max_unpinned: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_unpinned: DEFAULT_MAX_UNPINNED,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotRecord {
    pub id: String,
    pub version: String,
    pub saved_at: String,
    pub file: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub reason: BackupReason,
    pub target_version: Option<String>,
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupManifest {
    pub schema_version: u32,
    pub retention: RetentionPolicy,
    pub snapshots: Vec<SnapshotRecord>,
}

impl Default for BackupManifest {
    fn default() -> Self {
        Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            retention: RetentionPolicy::default(),
            snapshots: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BackupStore {
    root: PathBuf,
    app_id: String,
    manifest: BackupManifest,
}

impl BackupStore {
    pub fn load_or_init(root: &Path, app_id: &str, keep: u32) -> Result<Self, CoreError> {
        let manifest_path = Self::manifest_path(root);
        let mut manifest = if manifest_path.exists() {
            let raw = fs::read_to_string(&manifest_path).map_err(|e| {
                CoreError::new(
                    "Could not read the backup manifest.",
                    format!("read {}: {e}", manifest_path.display()),
                )
            })?;
            serde_json::from_str(&raw).map_err(|e| {
                CoreError::new(
                    "The file .craft-updater-backups/manifest.json is corrupted or malformed.",
                    format!("parse {}: {e}", manifest_path.display()),
                )
            })?
        } else {
            BackupManifest::default()
        };
        manifest.retention.max_unpinned = keep as usize;

        Ok(Self {
            root: root.to_path_buf(),
            app_id: app_id.to_string(),
            manifest,
        })
    }

    fn manifest_path(root: &Path) -> PathBuf {
        root.join(".craft-updater-backups").join("manifest.json")
    }

    fn backups_dir(&self) -> PathBuf {
        self.root.join(".craft-updater-backups")
    }

    fn snapshot_zip_path(&self, record: &SnapshotRecord) -> PathBuf {
        self.backups_dir().join(&record.file)
    }

    pub fn save(&self) -> Result<(), CoreError> {
        write_json_atomic(
            &Self::manifest_path(&self.root),
            &self.manifest,
            "the backup manifest",
        )
    }

    fn sorted_snapshots(&self) -> Vec<&SnapshotRecord> {
        let mut refs: Vec<&SnapshotRecord> = self.manifest.snapshots.iter().collect();
        refs.sort_by(|a, b| b.saved_at.cmp(&a.saved_at).then_with(|| b.id.cmp(&a.id)));
        refs
    }

    pub fn to_state(&self) -> BackupsState {
        let sorted = self.sorted_snapshots();
        let mut total_size_bytes: u64 = 0;
        let items = sorted
            .into_iter()
            .enumerate()
            .map(|(idx, s)| {
                total_size_bytes = total_size_bytes.saturating_add(s.size_bytes);
                BackupSummary {
                    id: s.id.clone(),
                    version: s.version.clone(),
                    saved_at: s.saved_at.clone(),
                    size_bytes: s.size_bytes,
                    reason: s.reason,
                    target_version: s.target_version.clone(),
                    pinned: s.pinned,
                    is_latest: idx == 0,
                }
            })
            .collect();

        BackupsState {
            items,
            total_size_bytes,
            max_unpinned: self.manifest.retention.max_unpinned,
        }
    }

    pub fn latest_snapshot_id(&self) -> Option<String> {
        self.sorted_snapshots().first().map(|s| s.id.clone())
    }

    pub fn get_record(&self, id: &str) -> Option<&SnapshotRecord> {
        self.manifest.snapshots.iter().find(|s| s.id == id)
    }

    pub fn find_duplicate_by_version(&self, version: &str) -> Option<&SnapshotRecord> {
        let target = Version::parse(version)?;
        if target.is_zero() {
            return None;
        }

        self.sorted_snapshots().into_iter().find(|s| {
            Version::parse(&s.version) == Some(target) && self.snapshot_zip_path(s).is_file()
        })
    }

    pub fn create_snapshot(
        &mut self,
        version: &str,
        reason: BackupReason,
        target_version: Option<String>,
        preserve: &PreserveRules,
        cancel_flag: &AtomicBool,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<SnapshotRecord, CoreError> {
        let now = OffsetDateTime::now_utc();
        let saved_at = now.format(&Rfc3339).map_err(|e| {
            CoreError::new(
                "Could not format the backup date.",
                format!("Rfc3339 format: {e}"),
            )
        })?;

        let clean_version = Version::parse(version)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "0.0.0".to_string());

        let base_id = format!("{}-{}", self.app_id, clean_version);

        let id = self.next_unique_id(&base_id);
        let rel_file = format!("{id}.zip");
        let dest_zip = self.backups_dir().join(&rel_file);

        let stats = create_snapshot_zip(
            &self.root,
            &dest_zip,
            preserve,
            cancel_flag,
            on_progress,
        )?;

        let record = SnapshotRecord {
            id,
            version: clean_version,
            saved_at,
            file: rel_file,
            size_bytes: stats.size_bytes,
            sha256: stats.sha256,
            reason,
            target_version,
            pinned: false,
        };

        self.manifest.snapshots.push(record.clone());
        self.save()?;
        Ok(record)
    }

    fn next_unique_id(&self, base_id: &str) -> String {
        let mut candidate = base_id.to_string();
        let mut suffix = 2usize;
        while self.manifest.snapshots.iter().any(|s| s.id == candidate)
            || self.backups_dir().join(format!("{candidate}.zip")).exists()
        {
            candidate = format!("{base_id}-{suffix}");
            suffix += 1;
        }
        candidate
    }

    pub fn validate_snapshot(&self, id: &str) -> Result<PathBuf, CoreError> {
        let record = self.get_record(id).ok_or_else(|| {
            CoreError::new(
                "The selected backup was not found.",
                format!("Snapshot id not found in manifest: {id}"),
            )
        })?;

        let zip_path = self.snapshot_zip_path(record);
        if !zip_path.is_file() {
            return Err(CoreError::new(
                "The backup file no longer exists on disk.",
                format!("Missing snapshot zip: {}", zip_path.display()),
            ));
        }

        let actual_sha = sha256_file(&zip_path)?;
        if !actual_sha.eq_ignore_ascii_case(&record.sha256) {
            return Err(CoreError::new(
                "The backup is corrupted (SHA-256 mismatch).",
                format!(
                    "Snapshot {id} sha256 mismatch: expected {}, got {actual_sha}",
                    record.sha256
                ),
            ));
        }

        Ok(zip_path)
    }

    pub fn toggle_pin(&mut self, id: &str) -> Result<BackupsState, CoreError> {
        let record = self
            .manifest
            .snapshots
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| {
                CoreError::new(
                    "Could not find the backup to pin or unpin.",
                    format!("toggle_pin unknown id: {id}"),
                )
            })?;

        record.pinned = !record.pinned;
        self.save()?;
        Ok(self.to_state())
    }

    pub fn delete_snapshot(&mut self, id: &str) -> Result<BackupsState, CoreError> {
        let idx = self
            .manifest
            .snapshots
            .iter()
            .position(|s| s.id == id)
            .ok_or_else(|| {
                CoreError::new(
                    "Could not find the backup to delete.",
                    format!("delete_snapshot unknown id: {id}"),
                )
            })?;

        let zip_path = self.snapshot_zip_path(&self.manifest.snapshots[idx]);
        remove_file_if_exists(&zip_path)?;
        self.manifest.snapshots.remove(idx);
        self.save()?;
        Ok(self.to_state())
    }

    pub fn enforce_retention(&mut self) -> Result<Vec<String>, CoreError> {
        let max_unpinned = self.manifest.retention.max_unpinned;
        let mut unpinned_ids: Vec<String> = self
            .sorted_snapshots()
            .into_iter()
            .filter(|s| !s.pinned)
            .map(|s| s.id.clone())
            .collect();

        if unpinned_ids.len() <= max_unpinned {
            return Ok(Vec::new());
        }

        let to_remove: Vec<String> = unpinned_ids.drain(max_unpinned..).collect();
        for id in &to_remove {
            if let Some(record) = self.manifest.snapshots.iter().find(|s| &s.id == id) {
                let zip_path = self.snapshot_zip_path(record);
                remove_file_if_exists(&zip_path)?;
            }
        }
        self.manifest
            .snapshots
            .retain(|s| !to_remove.iter().any(|id| id == &s.id));
        self.save()?;
        Ok(to_remove)
    }
}

fn remove_file_if_exists(path: &Path) -> Result<(), CoreError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CoreError::new(
            "Could not delete the backup file.",
            format!("remove_file {}: {e}", path.display()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{BackupManifest, BackupStore, RetentionPolicy, SnapshotRecord};
    use crate::config::PreserveRules;
    use crate::core::events::BackupReason;
    use std::fs;
    use std::sync::atomic::AtomicBool;
    use tempfile::TempDir;

    fn seed_dummy_app(root: &std::path::Path, content: &[u8]) {
        fs::write(root.join("VectorCraft.exe"), content).unwrap();
    }

    #[test]
    fn corrupt_manifest_returns_error_without_overwriting() {
        let dir = TempDir::new().unwrap();
        let backups_dir = dir.path().join(".craft-updater-backups");
        fs::create_dir_all(&backups_dir).unwrap();
        let manifest_path = backups_dir.join("manifest.json");
        fs::write(&manifest_path, "{corrupt json").unwrap();

        let err = BackupStore::load_or_init(dir.path(), "demo", 5).unwrap_err();
        assert!(err.user_message.contains(".craft-updater-backups/manifest.json"));
        assert_eq!(fs::read_to_string(&manifest_path).unwrap(), "{corrupt json");
    }

    #[test]
    fn creates_validates_pins_deletes_and_deduplicates_snapshots() {
        let dir = TempDir::new().unwrap();
        seed_dummy_app(dir.path(), b"v1.0.0");

        let mut store = BackupStore::load_or_init(dir.path(), "demo", 5).unwrap();
        let cancel = AtomicBool::new(false);
        let snap1 = store
            .create_snapshot(
                "1.0.0",
                BackupReason::PreUpdate,
                Some("1.1.0".to_string()),
                &PreserveRules::for_tests(),
                &cancel,
                &mut |_, _| {},
            )
            .unwrap();

        assert!(store.validate_snapshot(&snap1.id).is_ok());
        assert_eq!(
            store.find_duplicate_by_version("v1.0.0").map(|s| s.id.as_str()),
            Some(snap1.id.as_str())
        );

        let snap2 = store
            .create_snapshot(
                "1.1.0",
                BackupReason::PreUpdate,
                Some("1.2.0".to_string()),
                &PreserveRules::for_tests(),
                &cancel,
                &mut |_, _| {},
            )
            .unwrap();

        let state = store.to_state();
        assert_eq!(state.items.len(), 2);
        assert!(state.items[0].is_latest);
        assert_eq!(state.items[0].id, snap2.id);
        assert!(!state.items[1].is_latest);

        let pinned_state = store.toggle_pin(&snap1.id).unwrap();
        assert!(pinned_state.items.iter().find(|i| i.id == snap1.id).unwrap().pinned);

        let after_delete = store.delete_snapshot(&snap2.id).unwrap();
        assert_eq!(after_delete.items.len(), 1);
        assert!(after_delete.items[0].is_latest);
        assert_eq!(after_delete.items[0].id, snap1.id);
        assert_eq!(after_delete.total_size_bytes, snap1.size_bytes);
    }

    #[test]
    fn enforces_retention_keeping_pinned_snapshots_immune() {
        let dir = TempDir::new().unwrap();
        let backups_dir = dir.path().join(".craft-updater-backups/snapshots");
        fs::create_dir_all(&backups_dir).unwrap();

        let mut snapshots = Vec::new();
        for idx in 1..=7 {
            let id = format!("20261212-00000{idx}_v1.0.{idx}");
            let rel = format!("snapshots/{id}.zip");
            fs::write(dir.path().join(".craft-updater-backups").join(&rel), b"zip").unwrap();
            snapshots.push(SnapshotRecord {
                id,
                version: format!("1.0.{idx}"),
                saved_at: format!("2026-12-12T00:00:0{idx}Z"),
                file: rel,
                size_bytes: 3,
                sha256: "abc".to_string(),
                reason: BackupReason::PreUpdate,
                target_version: None,
                pinned: idx == 1,
            });
        }

        let manifest = BackupManifest {
            schema_version: 1,
            retention: RetentionPolicy { max_unpinned: 5 },
            snapshots,
        };
        fs::write(
            dir.path().join(".craft-updater-backups/manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let mut store = BackupStore::load_or_init(dir.path(), "demo", 5).unwrap();
        let removed = store.enforce_retention().unwrap();
        assert_eq!(removed, vec!["20261212-000002_v1.0.2".to_string()]);
        assert!(
            !dir.path()
                .join(".craft-updater-backups/snapshots/20261212-000002_v1.0.2.zip")
                .exists()
        );
        assert!(
            dir.path()
                .join(".craft-updater-backups/snapshots/20261212-000001_v1.0.1.zip")
                .exists()
        );
        assert_eq!(store.to_state().items.len(), 6);
    }

    #[test]
    fn snapshot_ids_use_app_id_and_collision_suffix() {
        let dir = TempDir::new().unwrap();
        seed_dummy_app(dir.path(), b"v1.2.0");

        let mut store = BackupStore::load_or_init(dir.path(), "demo", 5).unwrap();
        let cancel = AtomicBool::new(false);
        let first = store
            .create_snapshot(
                "1.2.0",
                BackupReason::PreUpdate,
                None,
                &PreserveRules::for_tests(),
                &cancel,
                &mut |_, _| {},
            )
            .unwrap();
        let second = store
            .create_snapshot(
                "1.2.0",
                BackupReason::PreUpdate,
                None,
                &PreserveRules::for_tests(),
                &cancel,
                &mut |_, _| {},
            )
            .unwrap();

        assert_eq!(first.id, "demo-1.2.0");
        assert_eq!(first.file, "demo-1.2.0.zip");
        assert!(
            dir.path()
                .join(".craft-updater-backups/demo-1.2.0.zip")
                .is_file()
        );
        assert_eq!(second.id, "demo-1.2.0-2");
        assert_eq!(second.file, "demo-1.2.0-2.zip");
        assert!(
            dir.path()
                .join(".craft-updater-backups/demo-1.2.0-2.zip")
                .is_file()
        );
    }

    #[test]
    fn retention_uses_keep_from_profile() {
        let dir = TempDir::new().unwrap();
        let store_dir = dir.path().join(".craft-updater-backups");
        fs::create_dir_all(&store_dir).unwrap();

        let mut snapshots = Vec::new();
        for idx in 1..=4 {
            let id = format!("demo-1.0.{idx}");
            let file = format!("{id}.zip");
            fs::write(store_dir.join(&file), b"zip").unwrap();
            snapshots.push(SnapshotRecord {
                id,
                version: format!("1.0.{idx}"),
                saved_at: format!("2026-12-12T00:00:0{idx}Z"),
                file,
                size_bytes: 3,
                sha256: "abc".to_string(),
                reason: BackupReason::PreUpdate,
                target_version: None,
                pinned: false,
            });
        }

        let manifest = BackupManifest {
            schema_version: 1,
            retention: RetentionPolicy { max_unpinned: 5 },
            snapshots,
        };
        fs::write(
            store_dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let mut store = BackupStore::load_or_init(dir.path(), "demo", 2).unwrap();
        assert_eq!(store.to_state().max_unpinned, 2);
        let removed = store.enforce_retention().unwrap();
        assert_eq!(
            removed,
            vec!["demo-1.0.2".to_string(), "demo-1.0.1".to_string()]
        );
        assert_eq!(store.to_state().items.len(), 2);
    }

    #[test]
    fn migrated_snapshot_under_snapshots_subdir_validates() {
        let dir = TempDir::new().unwrap();
        let store_dir = dir.path().join(".craft-updater-backups");
        let zip_rel = "snapshots/x.zip";
        let zip_path = store_dir.join(zip_rel);
        fs::create_dir_all(zip_path.parent().unwrap()).unwrap();
        fs::write(&zip_path, b"migrated-zip-content").unwrap();
        let sha = super::sha256_file(&zip_path).unwrap();

        let manifest = BackupManifest {
            schema_version: 1,
            retention: RetentionPolicy { max_unpinned: 5 },
            snapshots: vec![SnapshotRecord {
                id: "x".to_string(),
                version: "1.0.0".to_string(),
                saved_at: "2026-12-12T00:00:00Z".to_string(),
                file: zip_rel.to_string(),
                size_bytes: 20,
                sha256: sha,
                reason: BackupReason::PreUpdate,
                target_version: None,
                pinned: false,
            }],
        };
        fs::write(
            store_dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let store = BackupStore::load_or_init(dir.path(), "demo", 5).unwrap();
        let validated = store.validate_snapshot("x").unwrap();
        assert_eq!(validated, zip_path);
    }
}
