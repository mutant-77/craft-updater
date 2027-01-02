use crate::core::events::CoreError;
use serde::Deserialize;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AppProfile {
    #[serde(default)]
    pub schema: Option<u32>,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub source: SourceSpec,
    #[serde(default)]
    pub install: InstallSpec,
    #[serde(default)]
    pub version: VersionSpec,
    #[serde(default)]
    pub processes: Vec<String>,
    #[serde(default)]
    pub backups: BackupsSpec,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SourceSpec {
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub asset: String,
    #[serde(default)]
    pub tag_prefix: String,
    #[serde(default)]
    pub prerelease: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct InstallSpec {
    #[serde(default)]
    pub preserve: Vec<String>,
    #[serde(default)]
    pub exclude_from_package: Vec<String>,
    #[serde(default)]
    pub verify_unchanged: Vec<String>,
    #[serde(default)]
    pub method: InstallMethod,
    #[serde(default)]
    pub installer: InstallerSpec,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallMethod {
    #[default]
    Portable,
    Installer,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallerMode {
    Interactive,
    #[default]
    Silent,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallerKind {
    #[default]
    Auto,
    Inno,
    Nsis,
    Custom,
}

pub const DEFAULT_INSTALLER_TIMEOUT_SECS: u64 = 900;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InstallerSpec {
    #[serde(default, rename = "type")]
    pub kind: InstallerKind,
    #[serde(default)]
    pub mode: InstallerMode,
    #[serde(default)]
    pub args: String,
    #[serde(default = "default_installer_timeout")]
    pub timeout_secs: u64,
}

impl Default for InstallerSpec {
    fn default() -> Self {
        Self {
            kind: InstallerKind::Auto,
            mode: InstallerMode::Silent,
            args: String::new(),
            timeout_secs: DEFAULT_INSTALLER_TIMEOUT_SECS,
        }
    }
}

fn default_installer_timeout() -> u64 {
    DEFAULT_INSTALLER_TIMEOUT_SECS
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct VersionSpec {
    #[serde(default)]
    pub source: VersionSource,
    #[serde(default)]
    pub exe: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VersionSource {
    Exe,
    #[default]
    Tag,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BackupsSpec {
    #[serde(default = "default_keep")]
    pub keep: u32,
}

impl Default for BackupsSpec {
    fn default() -> Self {
        Self { keep: default_keep() }
    }
}

fn default_keep() -> u32 {
    5
}

impl AppProfile {
    pub fn from_json(text: &str) -> Result<Self, CoreError> {
        let profile: Self = serde_json::from_str(text).map_err(|e| {
            CoreError::new(
                "The profile is not valid JSON.",
                format!("serde_json::from_str: {e}"),
            )
        })?;
        profile.validate()?;
        Ok(profile)
    }

    pub fn icon_exe_path(&self, install_dir: &Path) -> Option<PathBuf> {
        self.version
            .exe
            .as_deref()
            .or_else(|| self.processes.first().map(String::as_str))
            .map(|rel| install_dir.join(rel))
    }

    fn validate(&self) -> Result<(), CoreError> {
        match self.schema {
            None => return Err(invalid("missing schema")),
            Some(1) => {}
            Some(n) => return Err(invalid(format!("unsupported schema: {n}"))),
        }

        if self.id.is_empty() {
            return Err(invalid("missing id"));
        }
        if !self
            .id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
        {
            return Err(invalid(
                "invalid id: only lowercase letters, numbers, hyphens, and underscores",
            ));
        }

        if self.name.trim().is_empty() {
            return Err(invalid("missing name"));
        }

        if self.source.repo.trim().is_empty() {
            return Err(invalid("missing source.repo"));
        }
        if !is_valid_repo(&self.source.repo) {
            return Err(invalid("source.repo must be in owner/name format"));
        }

        if self.source.asset.trim().is_empty() {
            return Err(invalid("missing source.asset"));
        }
        let asset_lower = self.source.asset.to_ascii_lowercase();
        if !asset_lower.ends_with(".zip") && !asset_lower.ends_with(".exe") {
            return Err(invalid("asset must end with .zip or .exe"));
        }
        if asset_lower.ends_with(".exe") && self.version.exe.is_none() {
            return Err(invalid(".exe asset requires version.exe"));
        }

        if self.version.source == VersionSource::Exe && self.version.exe.is_none() {
            return Err(invalid("missing version.exe"));
        }

        if self.install.method == InstallMethod::Installer {
            if !asset_lower.ends_with(".exe") {
                return Err(invalid("install.method \"installer\" requires an .exe asset"));
            }
            let args = self.install.installer.args.trim();
            if self.install.installer.kind == InstallerKind::Custom && args.is_empty() {
                return Err(invalid(
                    "install.installer.args is required when type is \"custom\"",
                ));
            }
            if !args.is_empty() && !args.contains("{folder}") {
                return Err(invalid(
                    "install.installer.args must include {folder} so the installer targets the app folder",
                ));
            }
            if self.install.installer.timeout_secs == 0
                || self.install.installer.timeout_secs > 86_400
            {
                return Err(invalid(
                    "install.installer.timeout_secs must be between 1 and 86400",
                ));
            }
        }

        for item in &self.install.exclude_from_package {
            validate_rel_path("install.exclude_from_package", item)?;
        }
        for item in &self.install.verify_unchanged {
            validate_rel_path("install.verify_unchanged", item)?;
        }
        if let Some(exe) = &self.version.exe {
            validate_rel_path("version.exe", exe)?;
        }

        for item in &self.install.preserve {
            validate_entry_name("install.preserve", item)?;
        }
        for item in &self.processes {
            validate_entry_name("processes", item)?;
        }

        if self.backups.keep == 0 {
            return Err(invalid("backups.keep must be at least 1"));
        }

        Ok(())
    }
}

fn invalid(motivo: impl std::fmt::Display) -> CoreError {
    CoreError::new(
        format!("Invalid profile: {motivo}."),
        format!("profile validation: {motivo}"),
    )
}

fn is_valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(owner), Some(name), None) if !owner.trim().is_empty() && !name.trim().is_empty()
    )
}

fn validate_rel_path(field: &str, raw: &str) -> Result<(), CoreError> {
    if !is_valid_relative_path(raw) {
        return Err(invalid(format!(
            "{field}: \"{raw}\" is not a valid relative path"
        )));
    }
    Ok(())
}

fn is_valid_relative_path(raw: &str) -> bool {
    if raw.trim().is_empty() || raw.starts_with('/') || raw.starts_with('\\') {
        return false;
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    if raw
        .split(['/', '\\'])
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return false;
    }
    Path::new(raw)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
}

fn validate_entry_name(field: &str, raw: &str) -> Result<(), CoreError> {
    if raw.trim().is_empty()
        || raw == "."
        || raw == ".."
        || raw.contains('/')
        || raw.contains('\\')
    {
        return Err(invalid(format!("{field}: \"{raw}\" is not a valid name")));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_profile() -> AppProfile {
    AppProfile::from_json(include_str!("../profiles/vectorcraft.json"))
        .expect("profiles/vectorcraft.json is embedded and must parse")
}

#[cfg(test)]
mod tests {
    use super::{
        AppProfile, DEFAULT_INSTALLER_TIMEOUT_SECS, InstallMethod, InstallerKind, InstallerMode,
        VersionSource, test_profile,
    };
    use serde_json::{Value, json};

    fn minimal_json() -> Value {
        json!({
            "schema": 1,
            "id": "demo-1_a",
            "name": "Demo",
            "source": {
                "repo": "acme/demo",
                "asset": "demo-{version}.zip"
            }
        })
    }

    fn assert_invalid(v: &Value, expected_fragment: &str) {
        let err = AppProfile::from_json(&v.to_string()).unwrap_err();
        assert!(
            err.user_message.contains(expected_fragment),
            "expected {expected_fragment:?} in {:?}",
            err.user_message
        );
    }

    #[test]
    fn embedded_profile_and_minimal_json_parse() {
        let p = test_profile();
        assert_eq!(p.schema, Some(1));
        assert_eq!(p.id, "vectorcraft");
        assert_eq!(p.source.repo, "storytold/vectorcraft");
        assert_eq!(p.source.tag_prefix, "v");
        assert_eq!(p.install.preserve, vec!["VectorCraftData"]);
        assert_eq!(p.version.source, VersionSource::Exe);
        assert_eq!(p.version.exe.as_deref(), Some("vectorcraft.exe"));
        assert_eq!(p.processes.len(), 2);
        assert_eq!(p.backups.keep, 5);

        let mut min_v = minimal_json();
        min_v["unknown_extra"] = json!("ignored");
        let min = AppProfile::from_json(&min_v.to_string()).unwrap();
        assert_eq!(min.backups.keep, 5);
        assert_eq!(min.version.source, VersionSource::Tag);
        assert_eq!(min.install.method, InstallMethod::Portable);
        assert_eq!(min.install.installer.kind, InstallerKind::Auto);
        assert_eq!(min.install.installer.mode, InstallerMode::Silent);
        assert_eq!(
            min.install.installer.timeout_secs,
            DEFAULT_INSTALLER_TIMEOUT_SECS
        );
        assert!(min.processes.is_empty());
        assert!(min.install.preserve.is_empty());
        assert_eq!(min.source.tag_prefix, "");
        assert!(!min.source.prerelease);
    }

    #[test]
    fn invalid_json_reports_parse_error() {
        let err = AppProfile::from_json("{bad json").unwrap_err();
        assert_eq!(err.user_message, "The profile is not valid JSON.");
    }

    #[test]
    fn rejects_missing_and_invalid_required_fields_in_order() {
        let mut v = minimal_json();
        v.as_object_mut().unwrap().remove("schema");
        v["id"] = json!("BAD");
        assert_invalid(&v, "Invalid profile: missing schema.");

        let mut v = minimal_json();
        v["schema"] = json!(2);
        assert_invalid(&v, "Invalid profile: unsupported schema: 2.");

        let mut v = minimal_json();
        v.as_object_mut().unwrap().remove("id");
        assert_invalid(&v, "Invalid profile: missing id.");

        for bad_id in ["MyApp", "a/b", "a b"] {
            let mut v = minimal_json();
            v["id"] = json!(bad_id);
            assert_invalid(
                &v,
                "Invalid profile: invalid id: only lowercase letters, numbers, hyphens, and underscores.",
            );
        }

        let mut v = minimal_json();
        v.as_object_mut().unwrap().remove("name");
        assert_invalid(&v, "Invalid profile: missing name.");
        v["name"] = json!("   ");
        assert_invalid(&v, "Invalid profile: missing name.");

        let mut v = minimal_json();
        v.as_object_mut().unwrap().remove("source");
        assert_invalid(&v, "Invalid profile: missing source.repo.");

        for bad_repo in ["acme", "a/b/c", "a/", "/b"] {
            let mut v = minimal_json();
            v["source"]["repo"] = json!(bad_repo);
            assert_invalid(
                &v,
                "Invalid profile: source.repo must be in owner/name format.",
            );
        }

        let mut v = minimal_json();
        v["source"].as_object_mut().unwrap().remove("asset");
        assert_invalid(&v, "Invalid profile: missing source.asset.");

        let mut v = minimal_json();
        v["source"]["asset"] = json!("demo-latest.zip");
        assert!(AppProfile::from_json(&v.to_string()).is_ok());

        let mut v = minimal_json();
        v["source"]["asset"] = json!("demo-{version}.tar.gz");
        assert_invalid(&v, "Invalid profile: asset must end with .zip or .exe.");

        let mut v = minimal_json();
        v["source"]["asset"] = json!("setup-{version}.EXE");
        assert_invalid(&v, "Invalid profile: .exe asset requires version.exe.");
        v["version"] = json!({ "exe": "tool.exe" });
        assert!(AppProfile::from_json(&v.to_string()).is_ok());

        let mut v = minimal_json();
        v["version"] = json!({ "source": "exe" });
        assert_invalid(&v, "Invalid profile: missing version.exe.");

        let mut v = minimal_json();
        v["backups"] = json!({ "keep": 0 });
        assert_invalid(&v, "Invalid profile: backups.keep must be at least 1.");
    }

    #[test]
    fn rejects_unsafe_paths_and_names() {
        for bad in ["", ".", "..", "../x", "C:\\x", "\\x", "/x", "a/../b"] {
            let mut v = minimal_json();
            v["install"] = json!({ "exclude_from_package": [bad] });
            assert_invalid(&v, &format!("install.exclude_from_package: \"{bad}\" is not a valid relative path."));

            let mut v = minimal_json();
            v["install"] = json!({ "verify_unchanged": [bad] });
            assert_invalid(&v, &format!("install.verify_unchanged: \"{bad}\" is not a valid relative path."));

            let mut v = minimal_json();
            v["version"] = json!({ "source": "exe", "exe": bad });
            assert_invalid(&v, &format!("version.exe: \"{bad}\" is not a valid relative path."));
        }

        for bad in ["a/b", "a\\b", "", ".", ".."] {
            let mut v = minimal_json();
            v["install"] = json!({ "preserve": [bad] });
            assert_invalid(&v, &format!("install.preserve: \"{bad}\" is not a valid name."));

            let mut v = minimal_json();
            v["processes"] = json!([bad]);
            assert_invalid(&v, &format!("processes: \"{bad}\" is not a valid name."));
        }
    }

    #[test]
    fn installer_profiles_parse_their_installer_settings() {
        let mut v = minimal_json();
        v["source"]["asset"] = json!("demo-{version}-setup.exe");
        v["version"] = json!({ "source": "exe", "exe": "demo.exe" });
        v["install"] = json!({
            "method": "installer",
            "installer": {
                "type": "nsis",
                "mode": "silent",
                "args": "/VERYSILENT /DIR=\"{folder}\"",
                "timeout_secs": 600
            }
        });
        let profile = AppProfile::from_json(&v.to_string()).unwrap();
        assert_eq!(profile.install.method, InstallMethod::Installer);
        assert_eq!(profile.install.installer.kind, InstallerKind::Nsis);
        assert_eq!(profile.install.installer.mode, InstallerMode::Silent);
        assert_eq!(profile.install.installer.args, "/VERYSILENT /DIR=\"{folder}\"");
        assert_eq!(profile.install.installer.timeout_secs, 600);
    }

    #[test]
    fn installer_profiles_reject_invalid_settings() {
        let base = |kind: &str, mode: &str, args: &str, timeout: u64| {
            let mut v = minimal_json();
            v["source"]["asset"] = json!("demo-{version}-setup.exe");
            v["version"] = json!({ "source": "exe", "exe": "demo.exe" });
            v["install"] = json!({
                "method": "installer",
                "installer": { "type": kind, "mode": mode, "args": args, "timeout_secs": timeout }
            });
            v
        };

        let auto_silent = base("auto", "silent", "", 900);
        let parsed = AppProfile::from_json(&auto_silent.to_string()).unwrap();
        assert_eq!(parsed.install.installer.kind, InstallerKind::Auto);
        assert_eq!(parsed.install.installer.mode, InstallerMode::Silent);

        assert_invalid(
            &base("auto", "silent", "/S", 900),
            "Invalid profile: install.installer.args must include {folder} so the installer targets the app folder.",
        );
        assert_invalid(
            &base("custom", "silent", "   ", 900),
            "Invalid profile: install.installer.args is required when type is \"custom\".",
        );
        let custom_ok = base("custom", "silent", "/S /D={folder}", 900);
        let parsed = AppProfile::from_json(&custom_ok.to_string()).unwrap();
        assert_eq!(parsed.install.installer.kind, InstallerKind::Custom);

        assert_invalid(
            &base("auto", "silent", "", 0),
            "Invalid profile: install.installer.timeout_secs must be between 1 and 86400.",
        );
        assert_invalid(
            &base("auto", "silent", "", 86_401),
            "Invalid profile: install.installer.timeout_secs must be between 1 and 86400.",
        );

        let mut zip = minimal_json();
        zip["install"] = json!({ "method": "installer" });
        assert_invalid(
            &zip,
            "Invalid profile: install.method \"installer\" requires an .exe asset.",
        );

        let mut exe_without_exe_version = base("auto", "silent", "", 900);
        exe_without_exe_version["version"] = json!({ "source": "tag" });
        assert_invalid(
            &exe_without_exe_version,
            "Invalid profile: .exe asset requires version.exe.",
        );
    }

    #[test]
    fn icon_exe_path_prefers_version_exe_then_first_process() {
        let root = std::path::Path::new(r"C:\apps\demo");
        let mut p = AppProfile::from_json(&minimal_json().to_string()).expect("valid");
        assert_eq!(p.icon_exe_path(root), None);

        p.processes = vec!["first.exe".into(), "second.exe".into()];
        assert_eq!(p.icon_exe_path(root), Some(root.join("first.exe")));

        p.version.exe = Some("bin/main.exe".into());
        assert_eq!(p.icon_exe_path(root), Some(root.join("bin/main.exe")));
    }
}