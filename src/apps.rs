use crate::core::archive::{atomic_rename, write_bytes_atomic, write_json_atomic};
use crate::core::events::CoreError;
use crate::profile::AppProfile;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct AppState {
    pub install_dir: PathBuf,
    pub installed_tag: Option<String>,
    pub last_check: Option<String>,
}

impl AppState {
    pub fn load(app_dir: &Path) -> Result<Self, CoreError> {
        let path = app_dir.join("state.json");
        let raw = fs::read_to_string(&path).map_err(|e| {
            let user_msg = if e.kind() == ErrorKind::NotFound {
                "The app state (state.json) was not found."
            } else {
                "Could not read the app state (state.json)."
            };
            CoreError::new(user_msg, format!("read {}: {e}", path.display()))
        })?;
        serde_json::from_str(&raw).map_err(|e| {
            CoreError::new(
                "The app state (state.json) is corrupted or invalid.",
                format!("serde_json {}: {e}", path.display()),
            )
        })
    }

    pub fn save(&self, app_dir: &Path) -> Result<(), CoreError> {
        write_json_atomic(&app_dir.join("state.json"), self, "the app state")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredApp {
    pub app_dir: PathBuf,
    pub profile: AppProfile,
    pub state: AppState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSlot {
    pub id: String,
    pub app: Result<RegisteredApp, CoreError>,
}

pub fn list(apps_dir: &Path) -> Result<Vec<AppSlot>, CoreError> {
    let subdirs = sorted_app_dirs(apps_dir)?;
    Ok(subdirs
        .into_iter()
        .map(|app_dir| {
            let id = folder_name(&app_dir).to_string();
            let app = load_app_dir(app_dir);
            AppSlot { id, app }
        })
        .collect())
}

pub fn unregister(apps_dir: &Path, id: &str) -> Result<(), CoreError> {
    if !is_single_normal_component(id) {
        return Err(CoreError::new(
            "The app identifier is invalid.",
            format!("invalid app id: {id:?}"),
        ));
    }

    let app_dir = apps_dir.join(id);
    if !app_dir.is_dir() {
        return Err(CoreError::new(
            format!("No registered app exists with id \"{id}\"."),
            format!("app_dir missing or not a directory: {}", app_dir.display()),
        ));
    }

    fs::remove_dir_all(&app_dir).map_err(|e| {
        CoreError::new(
            format!("Could not unregister the app \"{id}\"."),
            format!("remove_dir_all {}: {e}", app_dir.display()),
        )
    })
}

fn sorted_app_dirs(apps_dir: &Path) -> Result<Vec<PathBuf>, CoreError> {
    if !apps_dir.exists() {
        return Ok(Vec::new());
    }

    let entries = fs::read_dir(apps_dir).map_err(|e| {
        CoreError::new(
            "Could not read the apps folder.",
            format!("read_dir {}: {e}", apps_dir.display()),
        )
    })?;

    let mut subdirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            CoreError::new(
                "Could not read the apps folder.",
                format!("read_dir entry {}: {e}", apps_dir.display()),
            )
        })?;
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
        }
    }

    subdirs.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(subdirs)
}

fn load_app_dir(app_dir: PathBuf) -> Result<RegisteredApp, CoreError> {
    let profile_path = app_dir.join("profile.json");
    let profile_text = fs::read_to_string(&profile_path).map_err(|e| {
        CoreError::new(
            "Could not read the app profile (profile.json).",
            format!("read {}: {e}", profile_path.display()),
        )
    })?;
    let profile = AppProfile::from_json(&profile_text)?;

    let dir_name = folder_name(&app_dir);
    if profile.id != dir_name {
        return Err(CoreError::new(
            format!(
                "The profile id ({}) does not match the folder ({dir_name}).",
                profile.id
            ),
            format!("profile id '{}' != dir '{}'", profile.id, app_dir.display()),
        ));
    }

    let state = AppState::load(&app_dir)?;
    Ok(RegisteredApp {
        app_dir,
        profile,
        state,
    })
}

fn folder_name(app_dir: &Path) -> &str {
    app_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
}

fn is_single_normal_component(id: &str) -> bool {
    let mut components = Path::new(id).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

pub fn register(
    apps_dir: &Path,
    profile_text: &str,
    install_dir: &Path,
) -> Result<RegisteredApp, CoreError> {
    let profile = AppProfile::from_json(profile_text)?;

    if !install_dir.exists() {
        return Err(CoreError::new(
            "The installation folder does not exist.",
            format!("install_dir missing: {}", install_dir.display()),
        ));
    }
    if !install_dir.is_dir() {
        return Err(CoreError::new(
            "The installation path must be a folder.",
            format!("install_dir is not a directory: {}", install_dir.display()),
        ));
    }

    let app_dir = apps_dir.join(&profile.id);
    let mut state = AppState {
        install_dir: install_dir.to_path_buf(),
        installed_tag: None,
        last_check: None,
    };
    if app_dir.join("state.json").exists() {
        let prev = AppState::load(&app_dir)?;
        if prev.install_dir == install_dir {
            state.installed_tag = prev.installed_tag;
            state.last_check = prev.last_check;
        }
    }

    let legacy_backups = install_dir.join("backups");
    let legacy_manifest = legacy_backups.join("manifest.json");
    let new_backups = install_dir.join(".craft-updater-backups");
    let has_legacy = legacy_manifest.is_file();
    let has_new = new_backups.exists();
    if has_legacy && has_new {
        return Err(CoreError::new(
            "The folder has backups from both vc-updater and Craft Updater; keep only one.",
            format!(
                "both {} and {} exist",
                legacy_backups.display(),
                new_backups.display()
            ),
        ));
    }
    if has_legacy && !has_new {
        atomic_rename(&legacy_backups, &new_backups)?;
    }

    state.save(&app_dir)?;
    write_bytes_atomic(
        &app_dir.join("profile.json"),
        profile_text.as_bytes(),
        "the app profile",
    )?;

    Ok(RegisteredApp {
        app_dir,
        profile,
        state,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const DEMO_PROFILE: &str = r#"{
  "schema": 1,
  "id": "demo",
  "name": "Demo App",
  "source": {
    "repo": "owner/demo",
    "asset": "demo-{version}.zip"
  }
}"#;

    #[test]
    fn register_and_reload_with_list() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let install_dir = tmp.path().join("install");
        fs::create_dir_all(&install_dir).unwrap();

        let registered = register(&apps_dir, DEMO_PROFILE, &install_dir).unwrap();
        assert_eq!(registered.app_dir, apps_dir.join("demo"));
        assert_eq!(registered.profile.id, "demo");
        assert_eq!(registered.state.install_dir, install_dir);
        assert_eq!(registered.state.installed_tag, None);
        assert_eq!(registered.state.last_check, None);
        assert_eq!(
            fs::read_to_string(registered.app_dir.join("profile.json")).unwrap(),
            DEMO_PROFILE
        );

        let slots = list(&apps_dir).unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].id, "demo");
        assert_eq!(slots[0].app.as_ref().unwrap(), &registered);
    }

    #[test]
    fn reregister_same_dir_preserves_state_and_different_dir_resets_it() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let dir_a = tmp.path().join("dir_a");
        let dir_b = tmp.path().join("dir_b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let reg = register(&apps_dir, DEMO_PROFILE, &dir_a).unwrap();
        let updated_state = AppState {
            install_dir: dir_a.clone(),
            installed_tag: Some("v1.2.3".to_string()),
            last_check: Some("2026-12-16T08:00:00Z".to_string()),
        };
        updated_state.save(&reg.app_dir).unwrap();

        let same = register(&apps_dir, DEMO_PROFILE, &dir_a).unwrap();
        assert_eq!(same.state.installed_tag.as_deref(), Some("v1.2.3"));
        assert_eq!(
            same.state.last_check.as_deref(),
            Some("2026-12-16T08:00:00Z")
        );

        let moved = register(&apps_dir, DEMO_PROFILE, &dir_b).unwrap();
        assert_eq!(moved.state.install_dir, dir_b);
        assert_eq!(moved.state.installed_tag, None);
        assert_eq!(moved.state.last_check, None);
    }

    #[test]
    fn invalid_profile_creates_nothing() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let install_dir = tmp.path().join("install");
        fs::create_dir_all(&install_dir).unwrap();

        let err = register(&apps_dir, r#"{"schema":1,"id":"demo"}"#, &install_dir).unwrap_err();
        assert!(err.user_message.contains("Invalid profile"));
        assert!(!apps_dir.exists());
    }

    #[test]
    fn missing_or_file_install_dir_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let missing = tmp.path().join("missing");

        let err = register(&apps_dir, DEMO_PROFILE, &missing).unwrap_err();
        assert_eq!(err.user_message, "The installation folder does not exist.");
        assert!(!apps_dir.exists());

        let file_path = tmp.path().join("not_a_dir");
        fs::write(&file_path, b"x").unwrap();
        let err = register(&apps_dir, DEMO_PROFILE, &file_path).unwrap_err();
        assert_eq!(
            err.user_message,
            "The installation path must be a folder."
        );
        assert!(!apps_dir.exists());
    }

    #[test]
    fn migration_moves_legacy_backups_with_manifest() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let install_dir = tmp.path().join("install");
        let legacy = install_dir.join("backups");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("manifest.json"), b"{\"schema\":1}").unwrap();

        register(&apps_dir, DEMO_PROFILE, &install_dir).unwrap();

        assert!(!legacy.exists());
        assert!(
            install_dir
                .join(".craft-updater-backups")
                .join("manifest.json")
                .is_file()
        );
    }

    #[test]
    fn migration_fails_without_touching_when_both_backup_dirs_exist() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let install_dir = tmp.path().join("install");
        let legacy = install_dir.join("backups");
        let new_dir = install_dir.join(".craft-updater-backups");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        fs::write(legacy.join("manifest.json"), b"old").unwrap();
        fs::write(new_dir.join("manifest.json"), b"new").unwrap();

        let err = register(&apps_dir, DEMO_PROFILE, &install_dir).unwrap_err();
        assert_eq!(
            err.user_message,
            "The folder has backups from both vc-updater and Craft Updater; keep only one."
        );
        assert_eq!(
            fs::read_to_string(legacy.join("manifest.json")).unwrap(),
            "old"
        );
        assert_eq!(
            fs::read_to_string(new_dir.join("manifest.json")).unwrap(),
            "new"
        );
        assert!(!apps_dir.exists());
    }

    #[test]
    fn list_isolates_corrupt_state_into_its_slot() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let app_dir = apps_dir.join("demo");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("profile.json"), DEMO_PROFILE).unwrap();
        fs::write(app_dir.join("state.json"), b"{not json").unwrap();

        let slots = list(&apps_dir).unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].id, "demo");
        let err = slots[0].app.as_ref().unwrap_err();
        assert!(err.user_message.contains("state.json"));
    }

    #[test]
    fn list_rejects_id_mismatch_and_sorts_folders() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let install_dir = tmp.path().join("install");
        fs::create_dir_all(&install_dir).unwrap();

        let valid = register(&apps_dir, DEMO_PROFILE, &install_dir).unwrap();
        let wrong_dir = apps_dir.join("alpha");
        fs::create_dir_all(&wrong_dir).unwrap();
        fs::write(wrong_dir.join("profile.json"), DEMO_PROFILE).unwrap();

        let slots = list(&apps_dir).unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].id, "alpha");
        let err = slots[0].app.as_ref().unwrap_err();
        assert!(err.user_message.contains("does not match the folder"));
        assert_eq!(slots[1].id, "demo");
        assert_eq!(slots[1].app.as_ref().unwrap(), &valid);
    }

    fn profile_json(id: &str) -> String {
        format!(
            r#"{{
  "schema": 1,
  "id": "{id}",
  "name": "App {id}",
  "source": {{
    "repo": "owner/{id}",
    "asset": "{id}-{{version}}.zip"
  }}
}}"#
        )
    }

    #[test]
    fn list_returns_valid_apps_sorted_by_folder_name() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let dir_zeta = tmp.path().join("install_zeta");
        let dir_alpha = tmp.path().join("install_alpha");
        fs::create_dir_all(&dir_zeta).unwrap();
        fs::create_dir_all(&dir_alpha).unwrap();

        let zeta = register(&apps_dir, &profile_json("zeta"), &dir_zeta).unwrap();
        let alpha = register(&apps_dir, &profile_json("alpha"), &dir_alpha).unwrap();
        fs::write(apps_dir.join("stray.txt"), b"x").unwrap();

        let slots = list(&apps_dir).unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].id, "alpha");
        assert_eq!(slots[0].app.as_ref().unwrap(), &alpha);
        assert_eq!(slots[1].id, "zeta");
        assert_eq!(slots[1].app.as_ref().unwrap(), &zeta);
    }

    #[test]
    fn list_isolates_broken_app_into_its_slot() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let install_dir = tmp.path().join("install_beta");
        fs::create_dir_all(&install_dir).unwrap();

        let beta = register(&apps_dir, &profile_json("beta"), &install_dir).unwrap();
        let broken_dir = apps_dir.join("alpha");
        fs::create_dir_all(&broken_dir).unwrap();
        fs::write(broken_dir.join("profile.json"), b"{not valid json").unwrap();

        let slots = list(&apps_dir).unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].id, "alpha");
        assert!(slots[0].app.is_err());
        assert_eq!(slots[1].id, "beta");
        assert_eq!(slots[1].app.as_ref().unwrap(), &beta);
    }

    #[test]
    fn list_missing_or_empty_apps_dir_returns_empty_vec() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");

        assert!(list(&apps_dir).unwrap().is_empty());

        fs::create_dir_all(&apps_dir).unwrap();
        fs::write(apps_dir.join("stray_file.txt"), b"x").unwrap();
        assert!(list(&apps_dir).unwrap().is_empty());
    }

    #[test]
    fn unregister_removes_app_slot_and_preserves_install_and_backups() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let install_dir = tmp.path().join("install");
        let backups_dir = install_dir.join(".craft-updater-backups").join("snap-1");
        fs::create_dir_all(&backups_dir).unwrap();
        fs::write(install_dir.join("app.exe"), b"binary").unwrap();
        fs::write(backups_dir.join("manifest.json"), b"{}").unwrap();

        register(&apps_dir, DEMO_PROFILE, &install_dir).unwrap();
        assert!(apps_dir.join("demo").is_dir());

        unregister(&apps_dir, "demo").unwrap();

        assert!(!apps_dir.join("demo").exists());
        assert!(install_dir.join("app.exe").is_file());
        assert!(backups_dir.join("manifest.json").is_file());
        assert!(list(&apps_dir).unwrap().is_empty());
    }

    #[test]
    fn unregister_missing_or_invalid_id_returns_error() {
        let tmp = TempDir::new().unwrap();
        let apps_dir = tmp.path().join("apps");
        let install_dir = tmp.path().join("install");
        fs::create_dir_all(&install_dir).unwrap();
        register(&apps_dir, DEMO_PROFILE, &install_dir).unwrap();

        let err = unregister(&apps_dir, "missing").unwrap_err();
        assert!(err.user_message.contains("missing"));

        let invalid_err = unregister(&apps_dir, "..").unwrap_err();
        assert!(!invalid_err.user_message.is_empty());
        assert!(apps_dir.join("demo").is_dir());
    }
}
