use crate::core::events::CoreError;
use crate::core::version::Version;
use crate::profile::{
    AppProfile, DEFAULT_INSTALLER_TIMEOUT_SECS, InstallMethod, InstallerKind, InstallerMode,
};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormFields {
    pub repo: String,
    pub name: String,
    pub asset_pattern: String,
    pub tag_prefix: String,
    pub version_exe: Option<String>,
    pub version_source_exe: bool,
    pub preserve: Vec<String>,
    pub install_method: InstallMethod,
    pub installer_kind: InstallerKind,
    pub installer_mode: InstallerMode,
    pub installer_args: String,
}

pub fn asset_pattern(asset: &str, tag: &str) -> Option<(String, String)> {
    if tag.is_empty() {
        return None;
    }

    // Prefijo: lo que va antes del primer dígito del tag; versión: el resto.
    let split = tag.find(|c: char| c.is_ascii_digit()).unwrap_or(0);
    let (prefix, ver) = tag.split_at(split);

    // Sin dígitos pegados a los lados, para que `v8` no case con `x86`.
    let bytes = asset.as_bytes();
    let pos = asset.match_indices(ver).map(|(i, _)| i).find(|&i| {
        let end = i + ver.len();
        !(i > 0 && bytes[i - 1].is_ascii_digit())
            && !bytes.get(end).is_some_and(u8::is_ascii_digit)
    });
    if let Some(i) = pos {
        let pattern = format!("{}{{version}}{}", &asset[..i], &asset[i + ver.len()..]);
        return Some((pattern, prefix.to_string()));
    }

    Version::parse(ver).map(|_| (asset.to_string(), prefix.to_string()))
}

/// Nombre estable del `.exe` instalado a partir del patrón del paquete.
pub fn package_exe_name(pattern: &str, repo: &str) -> String {
    let Some((head, tail)) = pattern.split_once("{version}") else {
        return pattern.to_string();
    };
    let is_sep = |c: char| matches!(c, '-' | '_' | '.' | ' ');
    let mut head = head;
    if let Some(rest) = head.strip_suffix(['v', 'V'])
        && rest.chars().next_back().is_none_or(is_sep)
    {
        head = rest;
    }
    let head = head.trim_end_matches(is_sep);
    if !head.is_empty() {
        return format!("{head}{tail}");
    }
    let stem = tail.rsplit_once('.').map_or(tail, |(s, _)| s);
    if stem.trim_start_matches(is_sep).is_empty() {
        let repo = repo.trim().rsplit('/').next().unwrap_or("");
        return format!("{repo}.exe");
    }
    tail.trim_start_matches(is_sep).to_string()
}

pub fn list_exes(dir: &Path, exe_name: Option<&str>) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut exes = Vec::new();
    for entry in entries.flatten() {
        if !entry.path().is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let is_exe = Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        if !is_exe {
            continue;
        }
        if exe_name.is_some_and(|own| name.eq_ignore_ascii_case(own)) {
            continue;
        }
        exes.push(name);
    }
    exes.sort();
    exes
}

pub fn list_top_entries(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut names = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name == ".craft-updater-backups" {
            continue;
        }
        names.push(name);
    }
    names.sort();
    names
}

pub fn id_from_repo(repo: &str) -> String {
    let name = repo.trim().rsplit('/').next().unwrap_or("");
    name.to_ascii_lowercase()
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '-' | '_' => c,
            _ => '-',
        })
        .collect()
}

pub fn build_profile_json(
    base: Option<&str>,
    id: &str,
    f: &FormFields,
) -> Result<String, CoreError> {
    let mut root = match base {
        Some(raw) => serde_json::from_str::<Value>(raw).map_err(|e| {
            CoreError::new(
                "The base profile is not valid JSON.",
                format!("serde_json::from_str: {e}"),
            )
        })?,
        None => json!({ "schema": 1 }),
    };

    let root_obj = root.as_object_mut().ok_or_else(|| {
        CoreError::new(
            "The base profile is not a valid JSON object.",
            "base profile JSON is not an object",
        )
    })?;

    root_obj.insert("id".to_string(), Value::String(id.to_string()));
    root_obj.insert("name".to_string(), Value::String(f.name.clone()));

    let source = ensure_object(root_obj, "source");
    source.insert("repo".to_string(), Value::String(f.repo.clone()));
    source.insert("asset".to_string(), Value::String(f.asset_pattern.clone()));
    source.insert("tag_prefix".to_string(), Value::String(f.tag_prefix.clone()));

    let install = ensure_object(root_obj, "install");
    install.insert(
        "preserve".to_string(),
        Value::Array(f.preserve.iter().cloned().map(Value::String).collect()),
    );
    match f.install_method {
        InstallMethod::Portable => {
            install.insert("method".to_string(), Value::String("portable".to_string()));
            install.remove("installer");
        }
        InstallMethod::Installer => {
            install.insert("method".to_string(), Value::String("installer".to_string()));
            let installer = ensure_object(install, "installer");
            installer.insert(
                "type".to_string(),
                Value::String(
                    match f.installer_kind {
                        InstallerKind::Auto => "auto",
                        InstallerKind::Inno => "inno",
                        InstallerKind::Nsis => "nsis",
                        InstallerKind::Custom => "custom",
                    }
                    .to_string(),
                ),
            );
            installer.insert(
                "mode".to_string(),
                Value::String(
                    match f.installer_mode {
                        InstallerMode::Interactive => "interactive",
                        InstallerMode::Silent => "silent",
                    }
                    .to_string(),
                ),
            );
            installer.insert(
                "args".to_string(),
                Value::String(f.installer_args.trim().to_string()),
            );
            if !installer.contains_key("timeout_secs") {
                installer.insert(
                    "timeout_secs".to_string(),
                    Value::from(DEFAULT_INSTALLER_TIMEOUT_SECS),
                );
            }
        }
    }

    let version = ensure_object(root_obj, "version");
    version.insert(
        "source".to_string(),
        Value::String(if f.version_source_exe { "exe" } else { "tag" }.to_string()),
    );
    match f.version_exe.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(exe) => {
            version.insert("exe".to_string(), Value::String(exe.to_string()));
        }
        None => {
            version.remove("exe");
        }
    }

    let pretty = serde_json::to_string_pretty(&root).map_err(|e| {
        CoreError::new(
            "Could not generate the profile JSON.",
            format!("serde_json::to_string_pretty: {e}"),
        )
    })?;
    AppProfile::from_json(&pretty)?;
    Ok(pretty)
}

fn ensure_object<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
) -> &'a mut Map<String, Value> {
    if !parent.get(key).is_some_and(Value::is_object) {
        parent.insert(key.to_string(), Value::Object(Map::new()));
    }
    parent
        .get_mut(key)
        .and_then(Value::as_object_mut)
        .expect("inserted object")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::VersionSource;
    use tempfile::TempDir;

    #[test]
    fn asset_pattern_detects_v_prefix_plain_tag_and_missing_version() {
        assert_eq!(
            asset_pattern("ripgrep-14.1.0-x86_64-pc-windows-msvc.zip", "v14.1.0"),
            Some((
                "ripgrep-{version}-x86_64-pc-windows-msvc.zip".to_string(),
                "v".to_string()
            ))
        );
        assert_eq!(
            asset_pattern("demo-1.2.3-win64.zip", "1.2.3"),
            Some(("demo-{version}-win64.zip".to_string(), String::new()))
        );
        assert_eq!(
            asset_pattern("demo-latest.zip", "v1.2.3"),
            Some(("demo-latest.zip".to_string(), "v".to_string()))
        );
        assert_eq!(asset_pattern("demo-1.2.3.zip", ""), None);
    }

    #[test]
    fn asset_pattern_handles_real_world_names() {
        let p = |a: &str, t: &str| asset_pattern(a, t);
        let some = |a: &str, pre: &str| Some((a.to_string(), pre.to_string()));
        assert_eq!(p("yt-dlp.exe", "2026.12.12"), some("yt-dlp.exe", ""));
        assert_eq!(p("jq-windows-amd64.exe", "jq-1.8.2"), some("jq-windows-amd64.exe", "jq-"));
        assert_eq!(p("rufus-4.16.exe", "v4.16"), some("rufus-{version}.exe", "v"));
        assert_eq!(
            p("mkcert-v1.4.4-windows-amd64.exe", "v1.4.4"),
            some("mkcert-v{version}-windows-amd64.exe", "v")
        );
        assert_eq!(p("app-2.0.0.exe", "app-v2.0.0"), some("app-{version}.exe", "app-v"));
        assert_eq!(p("tool-x86.exe", "v8"), some("tool-x86.exe", "v"));
        assert_eq!(p("app-nightly.zip", "nightly"), some("app-{version}.zip", ""));
        assert_eq!(p("app.exe", "latest"), None);
    }

    #[test]
    fn package_exe_name_drops_version_and_falls_back_to_repo() {
        let n = package_exe_name;
        assert_eq!(n("tool.exe", "o/r"), "tool.exe");
        assert_eq!(n("rufus-{version}.exe", "o/r"), "rufus.exe");
        assert_eq!(n("rufus-{version}_arm64.exe", "o/r"), "rufus_arm64.exe");
        assert_eq!(
            n("mkcert-v{version}-windows-amd64.exe", "o/r"),
            "mkcert-windows-amd64.exe"
        );
        assert_eq!(n("dev{version}.exe", "o/r"), "dev.exe");
        assert_eq!(n("{version}-win.exe", "o/r"), "win.exe");
        assert_eq!(n("v{version}.exe", "owner/tool"), "tool.exe");
        assert_eq!(n("{version}.exe", "owner/tool"), "tool.exe");
    }

    #[test]
    fn list_exes_and_top_entries_filter_and_sort() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("Zeta.exe"), b"").unwrap();
        fs::write(root.join("alpha.EXE"), b"").unwrap();
        fs::write(root.join("CraftUpdater.exe"), b"").unwrap();
        fs::write(root.join("readme.txt"), b"").unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir_all(root.join("subdir.exe")).unwrap();
        fs::create_dir_all(root.join(".craft-updater-backups")).unwrap();

        assert_eq!(
            list_exes(root, Some("craftupdater.exe")),
            vec!["Zeta.exe".to_string(), "alpha.EXE".to_string()]
        );
        assert_eq!(
            list_top_entries(root),
            vec![
                "CraftUpdater.exe",
                "Zeta.exe",
                "alpha.EXE",
                "data",
                "readme.txt",
                "subdir.exe",
            ]
        );
        assert!(list_exes(&root.join("missing"), None).is_empty());
        assert!(list_top_entries(&root.join("missing")).is_empty());
    }

    #[test]
    fn id_from_repo_normalizes_name() {
        assert_eq!(id_from_repo("Owner/My.App"), "my-app");
        assert_eq!(id_from_repo("storytold/vectorcraft"), "vectorcraft");
    }

    #[test]
    fn build_profile_json_creates_valid_profile_and_preserves_base_keys() {
        let fresh = FormFields {
            repo: "owner/demo".to_string(),
            name: "Demo App".to_string(),
            asset_pattern: "demo-{version}.zip".to_string(),
            tag_prefix: "v".to_string(),
            version_exe: Some("demo.exe".to_string()),
            version_source_exe: true,
            preserve: vec!["data".to_string()],
            install_method: InstallMethod::Portable,
            installer_kind: InstallerKind::Auto,
            installer_mode: InstallerMode::Interactive,
            installer_args: String::new(),
        };
        let json_fresh = build_profile_json(None, "demo", &fresh).unwrap();
        let parsed = AppProfile::from_json(&json_fresh).unwrap();
        assert_eq!(parsed.id, "demo");
        assert_eq!(parsed.name, "Demo App");
        assert_eq!(parsed.source.repo, "owner/demo");
        assert_eq!(parsed.source.asset, "demo-{version}.zip");
        assert_eq!(parsed.source.tag_prefix, "v");
        assert_eq!(parsed.version.source, VersionSource::Exe);
        assert_eq!(parsed.version.exe.as_deref(), Some("demo.exe"));
        assert_eq!(parsed.install.preserve, vec!["data"]);

        let base = r#"{
  "schema": 1,
  "id": "demo",
  "name": "Old Name",
  "source": {
    "repo": "owner/demo",
    "asset": "old-{version}.zip",
    "prerelease": true
  },
  "install": {
    "preserve": ["old"],
    "verify_unchanged": ["ui.json"]
  },
  "version": {
    "source": "exe",
    "exe": "old.exe"
  },
  "backups": {
    "keep": 9
  }
}"#;
        let edited = FormFields {
            repo: "owner/demo".to_string(),
            name: "New Name".to_string(),
            asset_pattern: "new-{version}.zip".to_string(),
            tag_prefix: String::new(),
            version_exe: None,
            version_source_exe: false,
            preserve: vec!["data".to_string(), "mods".to_string()],
            install_method: InstallMethod::Portable,
            installer_kind: InstallerKind::Auto,
            installer_mode: InstallerMode::Interactive,
            installer_args: String::new(),
        };
        let json_edited = build_profile_json(Some(base), "demo", &edited).unwrap();
        let parsed_edited = AppProfile::from_json(&json_edited).unwrap();
        assert_eq!(parsed_edited.name, "New Name");
        assert!(parsed_edited.source.prerelease);
        assert_eq!(parsed_edited.install.verify_unchanged, vec!["ui.json"]);
        assert_eq!(parsed_edited.backups.keep, 9);
        assert_eq!(parsed_edited.version.source, VersionSource::Tag);
        assert_eq!(parsed_edited.version.exe, None);
        assert_eq!(parsed_edited.install.preserve, vec!["data", "mods"]);
        assert_eq!(parsed_edited.install.method, InstallMethod::Portable);
    }

    #[test]
    fn build_profile_json_writes_installer_settings_and_removes_them_for_portable() {
        let installer = FormFields {
            repo: "owner/demo".to_string(),
            name: "Demo".to_string(),
            asset_pattern: "demo-{version}-setup.exe".to_string(),
            tag_prefix: "v".to_string(),
            version_exe: Some("demo.exe".to_string()),
            version_source_exe: true,
            preserve: vec!["data".to_string()],
            install_method: InstallMethod::Installer,
            installer_kind: InstallerKind::Inno,
            installer_mode: InstallerMode::Silent,
            installer_args: "  /S /DIR=\"{folder}\"  ".to_string(),
        };
        let json = build_profile_json(None, "demo", &installer).unwrap();
        let parsed = AppProfile::from_json(&json).unwrap();
        assert_eq!(parsed.install.method, InstallMethod::Installer);
        assert_eq!(parsed.install.installer.kind, InstallerKind::Inno);
        assert_eq!(parsed.install.installer.mode, InstallerMode::Silent);
        assert_eq!(parsed.install.installer.args, "/S /DIR=\"{folder}\"");
        assert_eq!(
            parsed.install.installer.timeout_secs,
            DEFAULT_INSTALLER_TIMEOUT_SECS
        );

        let portable = FormFields {
            install_method: InstallMethod::Portable,
            ..installer
        };
        let switched = build_profile_json(Some(&json), "demo", &portable).unwrap();
        let reparsed = AppProfile::from_json(&switched).unwrap();
        assert_eq!(reparsed.install.method, InstallMethod::Portable);
        let value: Value = serde_json::from_str(&switched).unwrap();
        assert!(value["install"].get("installer").is_none());
    }
}
