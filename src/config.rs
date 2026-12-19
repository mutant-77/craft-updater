use crate::apps::RegisteredApp;
use crate::core::events::CoreError;
use crate::profile::AppProfile;
use serde::Deserialize;
use std::fs;
use std::path::PathBuf;

pub const UPDATER_ITEMS: &[&str] = &[
    ".craft-updater-backups",
    "backups",
    "craft-updater.exe",
    "craft-updater.toml",
    "vc-updater.exe",
    "vc-updater.toml",
    "vc-updater",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreserveRules(Vec<String>);

impl PreserveRules {
    pub fn new(names: Vec<String>) -> Self {
        Self(names)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0.iter().any(|n| n.eq_ignore_ascii_case(name))
    }

    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        let mut names: Vec<String> = UPDATER_ITEMS.iter().map(|s| s.to_string()).collect();
        names.push("VectorCraftData".to_string());
        Self(names)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Globals {
    pub apps_dir: PathBuf,
    pub exe_name: Option<String>,
    pub github_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub root: PathBuf,
    pub app_dir: PathBuf,
    pub github_token: Option<String>,
    pub profile: AppProfile,
    pub current_exe_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct TomlConfig {
    github_token: Option<String>,
}

impl Globals {
    pub fn load() -> Result<Self, CoreError> {
        let exe_path = std::env::current_exe().map_err(|e| {
            CoreError::new(
                "Could not determine the executable location.",
                format!("current_exe failed: {e}"),
            )
        })?;
        let exe_dir = exe_path
            .parent()
            .map(PathBuf::from)
            .ok_or_else(|| {
                CoreError::new(
                    "Could not determine the executable folder.",
                    format!("current_exe has no parent: {}", exe_path.display()),
                )
            })?;
        let exe_name = exe_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToOwned::to_owned);
        let env_token = std::env::var("GITHUB_TOKEN").ok();

        Self::from_parts(exe_dir, exe_name, env_token)
    }

    pub fn from_parts(
        exe_dir: PathBuf,
        exe_name: Option<String>,
        env_token: Option<String>,
    ) -> Result<Self, CoreError> {
        let toml_path = exe_dir.join("craft-updater.toml");
        let toml_cfg = if toml_path.exists() {
            let content = fs::read_to_string(&toml_path).map_err(|e| {
                CoreError::new(
                    "Could not read the configuration file craft-updater.toml.",
                    format!("Failed to read {}: {e}", toml_path.display()),
                )
            })?;
            toml::from_str::<TomlConfig>(&content).map_err(|e| {
                CoreError::new(
                    "The craft-updater.toml file has an invalid format.",
                    format!("Failed to parse {}: {e}", toml_path.display()),
                )
            })?
        } else {
            TomlConfig::default()
        };

        let github_token = clean_non_empty(env_token)
            .or_else(|| clean_non_empty(toml_cfg.github_token));

        Ok(Self {
            apps_dir: exe_dir.join("apps"),
            exe_name: clean_non_empty(exe_name),
            github_token,
        })
    }
}

impl AppConfig {
    pub fn new(globals: &Globals, app: RegisteredApp) -> Self {
        Self {
            root: app.state.install_dir,
            app_dir: app.app_dir,
            github_token: globals.github_token.clone(),
            profile: app.profile,
            current_exe_name: globals.exe_name.clone(),
        }
    }

    pub fn preserve_rules(&self) -> PreserveRules {
        let mut names: Vec<String> = UPDATER_ITEMS.iter().map(|s| s.to_string()).collect();
        names.extend(self.profile.install.preserve.iter().cloned());
        names.extend(self.current_exe_name.iter().cloned());
        PreserveRules::new(names)
    }
}

fn clean_non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{AppConfig, Globals, PreserveRules};
    use crate::apps::{AppState, RegisteredApp};
    use crate::profile::test_profile;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    fn sample_app(install_dir: &Path, app_dir: &Path) -> RegisteredApp {
        RegisteredApp {
            app_dir: app_dir.to_path_buf(),
            profile: test_profile(),
            state: AppState {
                install_dir: install_dir.to_path_buf(),
                installed_tag: None,
                last_check: None,
            },
        }
    }

    #[test]
    fn legacy_toml_keys_are_ignored_and_root_comes_from_app_state() {
        let exe_dir = TempDir::new().unwrap();
        let install_dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        let ignored_root = exe_dir.path().join("legacy_root");

        fs::write(
            exe_dir.path().join("craft-updater.toml"),
            format!(
                "root = {:?}\nrepo = \"legacy/repo\"\ngithub_token = \"tok\"\n",
                ignored_root.to_string_lossy()
            ),
        )
        .unwrap();

        let globals = Globals::from_parts(
            exe_dir.path().to_path_buf(),
            Some("craft-updater.exe".to_string()),
            None,
        )
        .unwrap();
        assert_eq!(globals.apps_dir, exe_dir.path().join("apps"));
        assert_eq!(globals.exe_name.as_deref(), Some("craft-updater.exe"));
        assert_eq!(globals.github_token.as_deref(), Some("tok"));

        let cfg = AppConfig::new(&globals, sample_app(install_dir.path(), app_dir.path()));

        assert_eq!(cfg.root, install_dir.path());
        assert_eq!(cfg.app_dir, app_dir.path());
        assert_eq!(
            cfg.profile.source.repo,
            test_profile().source.repo
        );
        assert_eq!(cfg.github_token.as_deref(), Some("tok"));
        assert_eq!(cfg.current_exe_name.as_deref(), Some("craft-updater.exe"));
    }

    #[test]
    fn token_precedence_env_over_toml_over_none() {
        let dir = TempDir::new().unwrap();
        let install_dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("craft-updater.toml"),
            "github_token = \"  toml_tok  \"\nrepo = \"custom/repo\"\n",
        )
        .unwrap();

        let globals_env = Globals::from_parts(
            dir.path().to_path_buf(),
            None,
            Some("  env_tok ".to_string()),
        )
        .unwrap();
        let cfg_env = AppConfig::new(&globals_env, sample_app(install_dir.path(), app_dir.path()));
        assert_eq!(cfg_env.github_token.as_deref(), Some("env_tok"));
        assert_eq!(
            cfg_env.profile.source.repo,
            test_profile().source.repo
        );

        let globals_toml = Globals::from_parts(
            dir.path().to_path_buf(),
            None,
            Some("   ".to_string()),
        )
        .unwrap();
        let cfg_toml = AppConfig::new(&globals_toml, sample_app(install_dir.path(), app_dir.path()));
        assert_eq!(cfg_toml.github_token.as_deref(), Some("toml_tok"));

        let empty_dir = TempDir::new().unwrap();
        let globals_none = Globals::from_parts(
            empty_dir.path().to_path_buf(),
            None,
            None,
        )
        .unwrap();
        let cfg_none = AppConfig::new(&globals_none, sample_app(install_dir.path(), app_dir.path()));
        assert_eq!(cfg_none.github_token, None);
    }

    #[test]
    fn invalid_toml_returns_error() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("craft-updater.toml"), "root = [invalid").unwrap();

        let err = Globals::from_parts(dir.path().to_path_buf(), None, None).unwrap_err();
        assert!(!err.root_modified);
        assert!(err.user_message.contains("craft-updater.toml"));
    }

    #[test]
    fn preserved_names_are_case_insensitive_and_include_current_exe() {
        let dir = TempDir::new().unwrap();
        let install_dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        let globals = Globals::from_parts(
            dir.path().to_path_buf(),
            Some("MyCustomUpdater.exe".to_string()),
            None,
        )
        .unwrap();
        let cfg = AppConfig::new(&globals, sample_app(install_dir.path(), app_dir.path()));
        let rules: PreserveRules = cfg.preserve_rules();
        assert!(rules.contains("vectorcraftdata"));
        assert!(rules.contains(".CRAFT-UPDATER-BACKUPS"));
        assert!(rules.contains("BACKUPS"));
        assert!(rules.contains("VC-UPDATER.EXE"));
        assert!(rules.contains("mycustomupdater.exe"));
        assert!(!rules.contains("VectorCraft.exe"));
        assert!(!rules.contains("update.ps1"));
    }
}
