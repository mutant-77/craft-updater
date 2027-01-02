use crate::controller::{
    AppEntry, AppLabels, ControllerState, UI_CTX, UiContext, WorkerCommand, apply_empty_apps_to_ui,
    apply_state_to_ui, load_app_icon, sync_app_strip,
};
use crate::{AppFormMode, FormBridge, FormCheckItem, MainWindow};
use craft_updater::apps::{register, unregister};
use craft_updater::config::AppConfig;
use craft_updater::core::events::CoreError;
use craft_updater::core::github::{API_TIMEOUT, GitHubClient, LatestAssets};
use craft_updater::core::installer::{self, InstallerFlavor};
use craft_updater::core::version::Version;
use craft_updater::profile::{
    AppProfile, InstallMethod, InstallerKind, InstallerMode, SourceSpec, VersionSource,
    VersionSpec,
};
use craft_updater::profile_form::{
    FormFields, asset_pattern, build_profile_json, id_from_repo, list_exes, list_top_entries,
    package_exe_name,
};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

type LookupResult = Result<LatestAssets, CoreError>;

const LOOKUP_POLL: Duration = Duration::from_millis(100);

thread_local! {
    static LOOKUP_TIMER: Timer = Timer::default();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormMode {
    #[default]
    Manual,
    ImportJson,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreserveItem {
    pub label: String,
    pub checked: bool,
}

#[derive(Debug, Clone)]
pub struct ImportedProfile {
    pub raw: String,
    pub profile: AppProfile,
}

#[derive(Debug, Clone, Default)]
pub struct FormState {
    pub open: bool,
    /// Id de la app que se edita; `None` en un alta.
    pub editing: Option<String>,
    pub mode: FormMode,
    pub error: Option<String>,
    pub imported: Option<ImportedProfile>,
    pub repo: String,
    /// Repo para el que son válidos tag, assets y patrón elegidos.
    pub queried_repo: Option<String>,
    /// Repo de la consulta en curso.
    pub querying: Option<String>,
    pub tag: Option<String>,
    pub assets: Vec<String>,
    pub selected_asset: Option<String>,
    pub asset_pattern: Option<String>,
    pub tag_prefix: String,
    pub name: String,
    pub name_dirty: bool,
    pub folder: Option<PathBuf>,
    pub exes: Vec<String>,
    pub selected_exe: Option<String>,
    pub exe_version: Option<Version>,
    /// Versión del perfil editado; se conserva mientras no se elija otro `.exe`.
    pub original_version: Option<VersionSpec>,
    pub preserve_items: Vec<PreserveItem>,
    pub install_method: InstallMethod,
    pub installer_kind: InstallerKind,
    pub installer_mode: InstallerMode,
    pub installer_args: String,
}

fn has_extension(name: &str, ext: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

/// Pista a partir del nombre del archivo; nunca cambia la elección por sí sola.
pub fn looks_like_installer_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["setup", "installer", "-install", "_install"]
        .iter()
        .any(|needle| lower.contains(needle))
}

pub fn filter_release_assets(assets: &[String]) -> Vec<String> {
    assets
        .iter()
        .filter(|a| has_extension(a, "zip") || has_extension(a, "exe"))
        .cloned()
        .collect()
}

pub fn check_id_available(apps_dir: &Path, id: &str) -> Result<(), CoreError> {
    let dir = apps_dir.join(id);
    if dir.exists() {
        return Err(CoreError::new(
            format!("An app with id {id} already exists."),
            format!("app dir already exists: {}", dir.display()),
        ));
    }
    Ok(())
}

/// Admite `owner/name` o un enlace de GitHub.
fn repo_from_input(text: &str) -> String {
    let t = text.trim();
    let t = t.strip_prefix("https://").or_else(|| t.strip_prefix("http://")).unwrap_or(t);
    let t = t.strip_prefix("www.").unwrap_or(t);
    let Some(path) = t.strip_prefix("github.com/") else {
        return text.to_string();
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    let repo = path.split('/').take(2).collect::<Vec<_>>().join("/");
    repo.strip_suffix(".git").unwrap_or(&repo).to_string()
}

fn repo_name(repo: &str) -> String {
    repo.trim().rsplit('/').next().unwrap_or("").to_string()
}

impl FormState {
    pub fn opened() -> Self {
        Self {
            open: true,
            ..Default::default()
        }
    }

    /// Formulario de edición con los datos del perfil y su carpeta actual.
    pub fn for_edit(profile: &AppProfile, folder: PathBuf, own_exe: Option<&str>) -> Self {
        let mut form = Self {
            open: true,
            editing: Some(profile.id.clone()),
            mode: FormMode::Manual,
            repo: profile.source.repo.clone(),
            queried_repo: Some(profile.source.repo.trim().to_string()),
            name: profile.name.clone(),
            name_dirty: true,
            asset_pattern: Some(profile.source.asset.clone()),
            tag_prefix: profile.source.tag_prefix.clone(),
            original_version: Some(profile.version.clone()),
            install_method: profile.install.method,
            installer_kind: profile.install.installer.kind,
            installer_mode: profile.install.installer.mode,
            installer_args: profile.install.installer.args.clone(),
            preserve_items: profile
                .install
                .preserve
                .iter()
                .map(|label| PreserveItem {
                    label: label.clone(),
                    checked: true,
                })
                .collect(),
            ..Default::default()
        };
        form.set_folder(folder, own_exe);
        if let Some(exe) = &profile.version.exe {
            form.selected_exe = Some(exe.clone());
            form.exe_version = form.exe_path(exe).map(|p| exe_version_of(&p));
        }
        form.unmark_exe();
        form
    }

    pub fn id(&self) -> String {
        match (&self.editing, self.mode, &self.imported) {
            (Some(id), _, _) => id.clone(),
            (None, FormMode::ImportJson, Some(imp)) => imp.profile.id.clone(),
            _ => id_from_repo(&self.repo),
        }
    }

    pub fn is_exe_asset(&self) -> bool {
        self.selected_asset
            .as_deref()
            .or(self.asset_pattern.as_deref())
            .is_some_and(|a| has_extension(a, "exe"))
    }

    /// El paquete `.exe` seleccionado se ejecutará como instalador en vez de copiarse.
    pub fn is_installer(&self) -> bool {
        self.is_exe_asset() && self.install_method == InstallMethod::Installer
    }

    pub fn installer_suggested(&self) -> bool {
        !self.is_installer()
            && self.is_exe_asset()
            && self
                .selected_asset
                .as_deref()
                .or(self.asset_pattern.as_deref())
                .is_some_and(looks_like_installer_name)
    }

    pub fn set_install_method(&mut self, method: InstallMethod) {
        if self.install_method == method {
            return;
        }
        self.install_method = method;
        self.error = None;
        self.reconcile_selected_exe();
        self.select_only_exe();
    }

    pub fn set_installer_kind(&mut self, kind: InstallerKind) {
        self.installer_kind = kind;
        self.error = None;
    }

    pub fn set_installer_silent(&mut self, silent: bool) {
        self.installer_mode = if silent {
            InstallerMode::Silent
        } else {
            InstallerMode::Interactive
        };
        self.error = None;
    }

    pub fn set_installer_args(&mut self, text: &str) {
        self.installer_args = text.to_string();
        self.error = None;
    }

    fn installer_kind_name(&self) -> &'static str {
        match self.installer_kind {
            InstallerKind::Auto => "auto",
            InstallerKind::Inno => "inno",
            InstallerKind::Nsis => "nsis",
            InstallerKind::Custom => "custom",
        }
    }

    /// Command line that will be applied, with `{folder}` already resolved when possible.
    fn installer_preview(&self) -> String {
        if !self.is_installer() {
            return String::new();
        }
        let folder = self
            .folder
            .clone()
            .unwrap_or_else(|| PathBuf::from("{folder}"));
        let args = self.installer_args.trim();
        if !args.is_empty() {
            return installer::substitute_folder(args, &folder);
        }
        let silent = self.installer_mode == InstallerMode::Silent;
        match self.installer_kind {
            InstallerKind::Inno => installer::preset_args(InstallerFlavor::Inno, silent, &folder),
            InstallerKind::Nsis => installer::preset_args(InstallerFlavor::Nsis, silent, &folder),
            InstallerKind::Custom => "Enter custom arguments containing {folder}.".to_string(),
            InstallerKind::Auto => format!(
                "Detected when updating:\nInno Setup: {}\nNSIS: {}",
                installer::preset_args(InstallerFlavor::Inno, silent, &folder),
                installer::preset_args(InstallerFlavor::Nsis, silent, &folder)
            ),
        }
    }

    pub fn set_repo(&mut self, text: &str) {
        self.repo = repo_from_input(text);
        let repo = self.repo.trim();
        if self.queried_repo.as_deref() != Some(repo) {
            self.queried_repo = None;
            self.tag = None;
            self.assets.clear();
            self.selected_asset = None;
            self.asset_pattern = None;
            self.tag_prefix.clear();
        }
        if self.querying.as_deref() != Some(repo) {
            self.querying = None;
        }
        self.error = None;
        if !self.name_dirty {
            self.name = repo_name(&self.repo);
        }
    }

    pub fn set_name(&mut self, text: &str) {
        self.name = text.to_string();
        self.name_dirty = !text.trim().is_empty();
        self.error = None;
    }

    /// Aplica la respuesta de la consulta; `false` si se descarta.
    pub fn apply_query(&mut self, repo: &str, res: Result<LatestAssets, CoreError>) -> bool {
        if !self.open
            || self.mode != FormMode::Manual
            || self.querying.as_deref() != Some(repo)
            || self.repo.trim() != repo
        {
            return false;
        }
        self.querying = None;
        let keep_asset = self.editing.is_some() && self.asset_pattern.is_some();
        if !keep_asset {
            self.selected_asset = None;
            self.asset_pattern = None;
            self.tag_prefix.clear();
        }
        match res {
            Ok(latest) => {
                self.queried_repo = Some(repo.to_string());
                self.tag = Some(latest.tag_name);
                self.assets = filter_release_assets(&latest.assets);
                self.error = None;
            }
            Err(err) => {
                if !keep_asset {
                    self.queried_repo = None;
                }
                self.tag = None;
                self.assets.clear();
                self.error = Some(err.user_message);
            }
        }
        true
    }

    pub fn select_asset(&mut self, asset: &str) {
        let Some(tag) = self.tag.as_deref() else {
            return;
        };
        self.selected_asset = Some(asset.to_string());
        match asset_pattern(asset, tag) {
            Some((pattern, prefix)) => {
                self.asset_pattern = Some(pattern);
                self.tag_prefix = prefix;
                self.error = None;
            }
            None => {
                self.asset_pattern = None;
                self.tag_prefix.clear();
                self.error = Some(
                    "Neither the file name nor the release tag includes a version, so updates can't be detected; choose another one."
                        .to_string(),
                );
            }
        }
        self.reconcile_selected_exe();
        self.select_only_exe();
    }

    fn reconcile_selected_exe(&mut self) {
        let original = self.original_version.as_ref().and_then(|v| v.exe.as_deref());
        let choices = self.available_exes();
        let allow_original = !self.is_installer();
        let stale = self.selected_exe.as_deref().is_some_and(|sel| {
            !choices.iter().any(|c| c.eq_ignore_ascii_case(sel))
                && !(allow_original && original.is_some_and(|o| o.eq_ignore_ascii_case(sel)))
        });
        if stale {
            self.selected_exe = None;
            self.exe_version = None;
        }
    }

    /// Nombre estable del paquete `.exe` si aún no está en la carpeta.
    /// En modo instalador no se ofrece: el `.exe` descargado no es la app instalada.
    fn new_exe(&self) -> Option<String> {
        if !self.is_exe_asset() || self.is_installer() {
            return None;
        }
        let name = package_exe_name(self.asset_pattern.as_deref()?, &self.repo);
        (!self.exes.iter().any(|e| e.eq_ignore_ascii_case(&name))).then_some(name)
    }

    fn exe_choices(&self) -> Vec<String> {
        self.exes.iter().cloned().chain(self.new_exe()).collect()
    }

    fn available_exes(&self) -> Vec<String> {
        if self.is_installer() {
            self.exes.clone()
        } else {
            self.exe_choices()
        }
    }

    /// Con paquete `.exe` y una sola opción posible, queda elegida.
    fn select_only_exe(&mut self) {
        if !self.is_exe_asset() || self.selected_exe.is_some() {
            return;
        }
        if let [only] = self.available_exes().as_slice()
            && let Some(path) = self.exe_path(only)
        {
            self.exe_version = Some(exe_version_of(&path));
            self.selected_exe = Some(only.clone());
            self.unmark_exe();
        }
    }

    fn fixed_name(&self) -> bool {
        self.asset_pattern
            .as_deref()
            .is_some_and(|p| !p.contains("{version}"))
    }

    pub fn set_folder(&mut self, folder: PathBuf, own_exe: Option<&str>) {
        self.error = None;
        if self.mode == FormMode::Manual {
            let keep: Vec<String> = if self.editing.is_some() {
                self.preserve_items
                    .iter()
                    .filter(|i| i.checked)
                    .map(|i| i.label.clone())
                    .collect()
            } else {
                Vec::new()
            };
            let mut labels = list_top_entries(&folder);
            for k in &keep {
                if !labels.contains(k) {
                    labels.push(k.clone());
                }
            }
            self.preserve_items = labels
                .into_iter()
                .map(|label| PreserveItem {
                    checked: keep.contains(&label),
                    label,
                })
                .collect();
            self.exes = list_exes(&folder, own_exe);
            self.selected_exe = None;
            self.exe_version = None;
        }
        self.folder = Some(folder);
        self.select_only_exe();
    }

    pub fn exe_path(&self, exe: &str) -> Option<PathBuf> {
        self.folder.as_ref().map(|f| f.join(exe))
    }

    pub fn select_exe(&mut self, exe: &str, version: Version) {
        if self.selected_exe.as_deref() == Some(exe) && !self.is_exe_asset() {
            self.selected_exe = None;
            self.exe_version = None;
        } else {
            self.selected_exe = Some(exe.to_string());
            self.exe_version = Some(version);
            self.unmark_exe();
        }
        self.error = None;
    }

    fn is_selected_exe(&self, label: &str) -> bool {
        self.selected_exe.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(label))
    }

    /// El ejecutable elegido no se preserva: no se actualizaría.
    fn unmark_exe(&mut self) {
        let exe = self.selected_exe.clone().unwrap_or_default();
        for item in &mut self.preserve_items {
            if item.label.eq_ignore_ascii_case(&exe) {
                item.checked = false;
            }
        }
    }

    pub fn toggle_preserve(&mut self, label: &str) {
        if let Some(item) = self.preserve_items.iter_mut().find(|i| i.label == label) {
            item.checked = !item.checked;
        }
    }

    fn checked_preserve(&self) -> Vec<String> {
        self.preserve_items
            .iter()
            .filter(|i| i.checked)
            .map(|i| i.label.clone())
            .collect()
    }

    pub fn protected_list(&self) -> Vec<String> {
        match (self.mode, &self.imported) {
            (FormMode::ImportJson, Some(imp)) => imp.profile.install.preserve.clone(),
            (FormMode::Manual, _) => self.checked_preserve(),
            (FormMode::ImportJson, None) => Vec::new(),
        }
    }

    fn version_source_exe(&self) -> bool {
        match &self.original_version {
            Some(v) if v.exe == self.selected_exe => v.source == VersionSource::Exe,
            _ => {
                self.selected_exe.is_some()
                    && self.exe_version.is_some_and(|v| v != Version::ZERO)
            }
        }
    }

    pub fn to_fields(&self) -> Result<FormFields, CoreError> {
        let repo = self.repo.trim();
        if repo.is_empty() {
            return Err(CoreError::new("Enter the repository (owner/name).", "empty repo"));
        }
        if self.queried_repo.as_deref() != Some(repo) {
            return Err(CoreError::new(
                "Look up the repository before saving.",
                "repo changed after last query",
            ));
        }
        let Some(pattern) = self.asset_pattern.clone() else {
            return Err(CoreError::new("Choose a release package.", "no asset pattern"));
        };
        let name = self.name.trim();
        if name.is_empty() {
            return Err(CoreError::new("Enter a display name.", "empty name"));
        }
        if self.is_exe_asset() && self.selected_exe.is_none() {
            let message = if self.install_method == InstallMethod::Installer {
                "Choose the installed executable in the folder."
            } else {
                "The package is an .exe: choose the executable in the folder."
            };
            return Err(CoreError::new(message, "exe asset without version.exe"));
        }
        let installer = self.is_installer();
        if installer {
            let args = self.installer_args.trim();
            if self.installer_kind == InstallerKind::Custom && args.is_empty() {
                return Err(CoreError::new(
                    "Enter custom installer arguments containing {folder}.",
                    "custom installer type without args",
                ));
            }
            if !args.is_empty() && !args.contains("{folder}") {
                return Err(CoreError::new(
                    "The arguments must include {folder} so the installer targets the app folder.",
                    "installer args without {folder}",
                ));
            }
        }
        Ok(FormFields {
            repo: repo.to_string(),
            name: name.to_string(),
            asset_pattern: pattern,
            tag_prefix: self.tag_prefix.clone(),
            version_exe: self.selected_exe.clone(),
            version_source_exe: self.version_source_exe(),
            preserve: self.checked_preserve(),
            install_method: if installer {
                InstallMethod::Installer
            } else {
                InstallMethod::Portable
            },
            installer_kind: if installer {
                self.installer_kind
            } else {
                InstallerKind::Auto
            },
            installer_mode: if installer {
                self.installer_mode
            } else {
                InstallerMode::Silent
            },
            installer_args: if installer {
                self.installer_args.trim().to_string()
            } else {
                String::new()
            },
        })
    }

    pub fn can_save(&self) -> bool {
        if self.folder.is_none() {
            return false;
        }
        match self.mode {
            FormMode::ImportJson => self.imported.is_some(),
            FormMode::Manual => self.to_fields().is_ok(),
        }
    }

    /// Qué falta para poder guardar el formulario manual.
    fn missing(&self) -> Option<String> {
        match self.mode {
            FormMode::Manual => self.to_fields().err().map(|e| e.user_message),
            FormMode::ImportJson => None,
        }
    }

    /// `(id, json, carpeta)`; el id duplicado se detecta aquí, antes de `register`.
    pub fn prepare_save(&self, apps_dir: &Path) -> Result<(String, String, PathBuf), CoreError> {
        let folder = self.folder.clone().ok_or_else(|| {
            CoreError::new("Choose the installation folder.", "no install folder")
        })?;
        let id = self.id();
        if self.editing.is_none() {
            check_id_available(apps_dir, &id)?;
        }
        let json = match self.mode {
            FormMode::ImportJson => self
                .imported
                .as_ref()
                .map(|i| i.raw.clone())
                .ok_or_else(|| CoreError::new("Import a profile first.", "no import"))?,
            FormMode::Manual => {
                let base = if self.editing.is_some() {
                    let path = apps_dir.join(&id).join("profile.json");
                    Some(std::fs::read_to_string(&path).map_err(|e| {
                        CoreError::new(
                            "Could not read the app's current profile.",
                            format!("read {}: {e}", path.display()),
                        )
                    })?)
                } else {
                    None
                };
                build_profile_json(base.as_deref(), &id, &self.to_fields()?)?
            }
        };
        Ok((id, json, folder))
    }

    fn sync(&self, ui: &MainWindow, set_repo: bool, set_name: bool) {
        let b = ui.global::<FormBridge>();
        ui.set_form_open(self.open);
        b.set_mode(match self.mode {
            FormMode::ImportJson => AppFormMode::ImportJson,
            FormMode::Manual => AppFormMode::Manual,
        });
        b.set_editing(self.editing.is_some());
        b.set_error_text(self.error.as_deref().unwrap_or("").into());

        let (iname, irepo, iasset, ipres) = match &self.imported {
            Some(imp) => (
                imp.profile.name.clone(),
                imp.profile.source.repo.clone(),
                imp.profile.source.asset.clone(),
                list_or_nothing(&imp.profile.install.preserve),
            ),
            None => Default::default(),
        };
        b.set_import_name(iname.into());
        b.set_import_repo(irepo.into());
        b.set_import_asset(iasset.into());
        b.set_import_preserve(ipres.into());

        if set_repo {
            b.set_repo_text(self.repo.as_str().into());
        }
        if set_name {
            b.set_name_text(self.name.as_str().into());
        }
        b.set_id_text(self.id().into());
        b.set_querying(self.querying.is_some());
        b.set_tag_text(self.tag.as_deref().unwrap_or("").into());
        b.set_assets(string_model(&self.assets));
        b.set_selected_asset(self.selected_asset.as_deref().unwrap_or("").into());
        b.set_current_asset(
            match (&self.selected_asset, &self.asset_pattern) {
                (None, Some(p)) => p.as_str(),
                _ => "",
            }
            .into(),
        );
        b.set_exes(string_model(&self.available_exes()));
        b.set_new_exe(self.new_exe().unwrap_or_default().into());
        b.set_fixed_name(self.fixed_name());
        b.set_exe_package(self.is_exe_asset());
        b.set_installer(self.is_installer());
        b.set_installer_kind(self.installer_kind_name().into());
        b.set_installer_silent(self.installer_mode == InstallerMode::Silent);
        b.set_installer_args(self.installer_args.as_str().into());
        b.set_installer_preview(self.installer_preview().into());
        b.set_installer_suggested(self.installer_suggested());
        b.set_selected_exe(self.selected_exe.as_deref().unwrap_or("").into());
        let missing = self
            .selected_exe
            .as_deref()
            .and_then(|e| self.exe_path(e))
            .is_some_and(|p| !p.exists());
        b.set_exe_version_text(match self.exe_version {
            _ if missing => "not installed yet (the first update will install it)".to_string(),
            Some(v) if v != Version::ZERO => format!("v{v}"),
            Some(_) if self.version_source_exe() => "no version".to_string(),
            Some(_) => "no version (the tag will be used)".to_string(),
            None => String::new(),
        }
        .into());
        b.set_exe_required(self.is_exe_asset());
        let items: Vec<FormCheckItem> = self
            .preserve_items
            .iter()
            .filter(|i| !self.is_selected_exe(&i.label))
            .map(|i| FormCheckItem {
                label: SharedString::from(&i.label),
                checked: i.checked,
            })
            .collect();
        b.set_preserve_items(ModelRc::from(Rc::new(VecModel::from(items))));
        b.set_has_folder(self.folder.is_some());
        b.set_folder_text(
            self.folder
                .as_ref()
                .map(|f| f.display().to_string())
                .unwrap_or_default()
                .into(),
        );
        b.set_protected_text(list_or_nothing(&self.protected_list()).into());
        b.set_can_save(self.can_save());
        b.set_missing_text(self.missing().unwrap_or_default().into());
    }
}

fn list_or_nothing(items: &[String]) -> String {
    if items.is_empty() {
        "Nothing".to_string()
    } else {
        items.join(", ")
    }
}

fn string_model(items: &[String]) -> ModelRc<SharedString> {
    let v: Vec<SharedString> = items.iter().map(SharedString::from).collect();
    ModelRc::from(Rc::new(VecModel::from(v)))
}

fn with_form(f: impl FnOnce(&mut UiContext, &MainWindow)) {
    UI_CTX.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ctx) = borrow.as_mut() else {
            return;
        };
        let Some(ui) = ctx.ui_weak.upgrade() else {
            return;
        };
        f(ctx, &ui);
    });
}

pub fn open_add() {
    with_form(|ctx, ui| {
        ctx.form = FormState::opened();
        ctx.form.sync(ui, true, true);
    });
}

pub fn close() {
    with_form(|ctx, ui| {
        ctx.form = FormState::default();
        ui.set_form_open(false);
    });
}

fn edit(f: impl FnOnce(&mut FormState, &UiContext)) {
    with_form(|ctx, ui| {
        let mut form = std::mem::take(&mut ctx.form);
        f(&mut form, ctx);
        form.sync(ui, false, !form.name_dirty);
        ctx.form = form;
    });
}

fn choose_json() {
    let Some(path) = rfd::FileDialog::new()
        .add_filter("JSON profile", &["json"])
        .pick_file()
    else {
        return;
    };
    let res = std::fs::read_to_string(&path)
        .map_err(|e| {
            CoreError::new(
                "Could not read the file.",
                format!("read {}: {e}", path.display()),
            )
        })
        .and_then(|raw| AppProfile::from_json(&raw).map(|profile| ImportedProfile { raw, profile }));
    edit(|form, _| {
        match res {
            Ok(imp) => {
                form.mode = FormMode::ImportJson;
                form.imported = Some(imp);
                form.folder = None;
                form.error = None;
            }
            Err(err) => form.error = Some(err.user_message),
        }
    });
}

fn query_repo() {
    let mut job = None;
    edit(|form, ctx| {
        let repo = form.repo.trim().to_string();
        if form.querying.is_some() || repo.is_empty() {
            return;
        }
        form.querying = Some(repo.clone());
        form.error = None;
        job = Some((repo, ctx.globals.github_token.clone()));
    });
    let Some((repo, token)) = job else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let source = SourceSpec {
        repo: repo.clone(),
        ..Default::default()
    };
    std::thread::spawn(move || {
        let _ = tx.send(GitHubClient::new(source, token).fetch_latest_assets());
    });
    // La ventana recoge la respuesta: no depende de que le llegue un aviso.
    let started = Instant::now();
    LOOKUP_TIMER.with(|timer| {
        timer.start(TimerMode::Repeated, LOOKUP_POLL, move || {
            if let Some(res) = poll_lookup(&rx, started.elapsed()) {
                LOOKUP_TIMER.with(Timer::stop);
                edit(|form, _| {
                    form.apply_query(&repo, res);
                });
            }
        });
    });
}

/// `None` mientras haya que seguir esperando.
fn poll_lookup(rx: &Receiver<LookupResult>, elapsed: Duration) -> Option<LookupResult> {
    match rx.try_recv() {
        Ok(res) => Some(res),
        Err(TryRecvError::Empty) if elapsed < API_TIMEOUT + Duration::from_secs(5) => None,
        Err(e) => Some(Err(CoreError::new(
            "GitHub did not respond in time. Try again.",
            format!("lookup without result after {elapsed:?}: {e}"),
        ))),
    }
}

fn pick_folder() {
    let Some(folder) = rfd::FileDialog::new().pick_folder() else {
        return;
    };
    edit(|form, ctx| form.set_folder(folder, ctx.globals.exe_name.as_deref()));
}

fn select_exe(exe: &str) {
    edit(|form, _| {
        let Some(path) = form.exe_path(exe) else {
            return;
        };
        form.select_exe(exe, exe_version_of(&path));
    });
}

fn exe_version_of(path: &Path) -> Version {
    #[cfg(windows)]
    {
        craft_updater::platform::windows::read_exe_version(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Version::ZERO
    }
}

pub fn open_edit() {
    with_form(|ctx, ui| {
        ui.set_manage_error(SharedString::default());
        let config = {
            let reg = ctx.registry.borrow();
            match reg.active_entry() {
                Some(e) if !e.state.busy => e.config.clone(),
                _ => None,
            }
        };
        let Some(config) = config else {
            return;
        };
        ctx.form = FormState::for_edit(
            &config.profile,
            config.root.clone(),
            ctx.globals.exe_name.as_deref(),
        );
        ctx.form.sync(ui, true, true);
    });
}

fn manage_error(msg: impl Into<SharedString>) {
    let msg = msg.into();
    with_form(|_, ui| ui.set_manage_error(msg));
}

pub fn export_active() {
    let mut job = None;
    with_form(|ctx, ui| {
        ui.set_manage_error(SharedString::default());
        let reg = ctx.registry.borrow();
        if let Some(e) = reg.active_entry()
            && e.config.is_some()
            && !e.state.busy
        {
            job = Some((e.id.clone(), ctx.globals.apps_dir.join(&e.id).join("profile.json")));
        }
    });
    let Some((id, src)) = job else {
        return;
    };
    let Some(dst) = rfd::FileDialog::new()
        .add_filter("JSON profile", &["json"])
        .set_file_name(format!("{id}.json"))
        .save_file()
    else {
        return;
    };
    if let Err(e) = std::fs::copy(&src, &dst) {
        eprintln!("export {} -> {}: {e}", src.display(), dst.display());
        manage_error("Could not export the profile.");
    }
}

pub fn remove_active() {
    with_form(|ctx, ui| {
        ui.set_manage_error(SharedString::default());
        let id = {
            let reg = ctx.registry.borrow();
            match reg.active_entry() {
                Some(e) if !e.state.busy => e.id.clone(),
                Some(_) => {
                    ui.set_manage_error("The app is busy; wait for it to finish.".into());
                    return;
                }
                None => return,
            }
        };
        if let Err(err) = unregister(&ctx.globals.apps_dir, &id) {
            ui.set_manage_error(err.user_message.into());
            return;
        }
        let mut reg = ctx.registry.borrow_mut();
        reg.remove(&id);
        let other_busy = reg.other_busy();
        match reg.active_entry() {
            Some(active) => apply_state_to_ui(ui, active, &ctx.steps_model, other_busy),
            None => apply_empty_apps_to_ui(ui),
        }
        sync_app_strip(ui, &reg);
    });
}

fn save() {
    with_form(|ctx, ui| {
        let saved = (|| {
            if let Some(id) = &ctx.form.editing
                && ctx.registry.borrow().is_busy(id)
            {
                return Err(CoreError::new(
                    "The app is busy; wait for it to finish.",
                    "edit while busy",
                ));
            }
            let (id, json, folder) = ctx.form.prepare_save(&ctx.globals.apps_dir)?;
            let registered = register(&ctx.globals.apps_dir, &json, &folder)?;
            Ok::<_, CoreError>((id, AppConfig::new(&ctx.globals, registered)))
        })();
        let (id, config) = match saved {
            Ok(v) => v,
            Err(err) => {
                ctx.form.error = Some(err.user_message);
                ctx.form.sync(ui, false, false);
                return;
            }
        };
        let entry = AppEntry {
            id: id.clone(),
            icon: load_app_icon(&config),
            state: ControllerState::new(AppLabels::from_profile(&config.profile)),
            config: Some(config.clone()),
        };
        {
            let mut reg = ctx.registry.borrow_mut();
            if ctx.form.editing.is_some() {
                reg.replace(entry);
            } else {
                reg.add(entry);
            }
            reg.select(&id, ui.get_active_tab());
            let other_busy = reg.other_busy();
            if let Some(active) = reg.active_entry() {
                apply_state_to_ui(ui, active, &ctx.steps_model, other_busy);
            }
            sync_app_strip(ui, &reg);
        }
        let _ = ctx.cmd_tx.send(WorkerCommand::Check { config });
        ctx.form = FormState::default();
        ui.set_form_open(false);
    });
}

pub fn wire(ui: &MainWindow) {
    let b = ui.global::<FormBridge>();
    b.on_cancel(close);
    b.on_back(|| {
        with_form(|ctx, ui| {
            ctx.form = FormState::opened();
            ctx.form.sync(ui, true, true);
        });
    });
    b.on_choose_import_json(choose_json);
    b.on_repo_edited(|t| edit(|form, _| form.set_repo(t.as_str())));
    b.on_name_edited(|t| edit(|form, _| form.set_name(t.as_str())));
    b.on_query_repo(query_repo);
    b.on_select_asset(|a| edit(|form, _| form.select_asset(a.as_str())));
    b.on_pick_folder(pick_folder);
    b.on_select_exe(|e| select_exe(e.as_str()));
    b.on_toggle_preserve(|l| edit(|form, _| form.toggle_preserve(l.as_str())));
    b.on_use_portable(|| edit(|form, _| form.set_install_method(InstallMethod::Portable)));
    b.on_use_installer(|| edit(|form, _| form.set_install_method(InstallMethod::Installer)));
    b.on_set_installer_kind(|kind| {
        edit(|form, _| form.set_installer_kind(installer_kind_from_str(kind.as_str())))
    });
    b.on_set_installer_silent(|silent| edit(|form, _| form.set_installer_silent(silent)));
    b.on_installer_args_edited(|t| edit(|form, _| form.set_installer_args(t.as_str())));
    b.on_save(save);
}

fn installer_kind_from_str(value: &str) -> InstallerKind {
    match value {
        "inno" => InstallerKind::Inno,
        "nsis" => InstallerKind::Nsis,
        "custom" => InstallerKind::Custom,
        _ => InstallerKind::Auto,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn repo_form() -> FormState {
        FormState {
            open: true,
            mode: FormMode::Manual,
            repo: "owner/demo".into(),
            queried_repo: Some("owner/demo".into()),
            tag: Some("v1.2.3".into()),
            assets: vec!["demo-1.2.3.zip".into(), "demo-1.2.3.exe".into()],
            selected_asset: Some("demo-1.2.3.zip".into()),
            asset_pattern: Some("demo-{version}.zip".into()),
            tag_prefix: "v".into(),
            name: "demo".into(),
            folder: Some(PathBuf::from("C:\\Apps\\Demo")),
            ..Default::default()
        }
    }

    #[test]
    fn existing_app_is_added_starting_from_its_folder() {
        let apps = TempDir::new().unwrap();
        let folder = TempDir::new().unwrap();
        std::fs::write(folder.path().join("demo.exe"), b"").unwrap();
        std::fs::write(folder.path().join("settings.ini"), b"").unwrap();

        let mut form = FormState::opened();
        form.set_folder(folder.path().to_path_buf(), None);
        form.select_exe("demo.exe", Version([1, 0, 0, 0]));
        form.toggle_preserve("settings.ini");
        assert_eq!(form.missing().as_deref(), Some("Enter the repository (owner/name)."));

        form.set_repo("https://github.com/owner/demo/releases");
        form.querying = Some("owner/demo".into());
        assert!(form.apply_query(
            "owner/demo",
            Ok(LatestAssets {
                tag_name: "v1.2.3".into(),
                assets: vec!["demo-1.2.3.zip".into()],
            })
        ));
        form.select_asset("demo-1.2.3.zip");
        assert!(form.missing().is_none() && form.can_save());

        let (id, json, _) = form.prepare_save(apps.path()).unwrap();
        let saved = AppProfile::from_json(&json).unwrap();
        assert_eq!(id, "demo");
        assert_eq!(saved.source.repo, "owner/demo");
        assert_eq!(saved.version.exe.as_deref(), Some("demo.exe"));
        assert_eq!(saved.install.preserve, vec!["settings.ini"]);
    }

    #[test]
    fn selected_exe_is_never_preserved() {
        let folder = TempDir::new().unwrap();
        for f in ["demo.exe", "other.exe", "settings.ini"] {
            std::fs::write(folder.path().join(f), b"").unwrap();
        }
        let mut form = FormState::opened();
        form.set_folder(folder.path().to_path_buf(), None);
        form.toggle_preserve("demo.exe");
        form.toggle_preserve("settings.ini");
        form.select_exe("demo.exe", Version::ZERO);
        assert!(form.is_selected_exe("Demo.exe"));
        assert_eq!(form.protected_list(), vec!["settings.ini"]);

        form.select_exe("other.exe", Version::ZERO);
        assert_eq!(form.protected_list(), vec!["settings.ini"]);
    }

    #[test]
    fn lookup_always_ends_with_a_result() {
        let (tx, rx) = mpsc::channel();
        assert!(poll_lookup(&rx, Duration::ZERO).is_none());
        assert!(poll_lookup(&rx, Duration::from_secs(60)).unwrap().is_err());
        tx.send(Ok(LatestAssets { tag_name: "v1".into(), assets: vec![] })).unwrap();
        assert!(poll_lookup(&rx, Duration::from_secs(60)).unwrap().is_ok());
        drop(tx);
        assert!(poll_lookup(&rx, Duration::ZERO).unwrap().is_err());
    }

    #[test]
    fn repo_accepts_plain_name_or_github_link() {
        for text in [
            "owner/demo",
            "github.com/owner/demo",
            "https://github.com/owner/demo.git",
            "https://www.github.com/owner/demo/releases/tag/v1?x=1",
        ] {
            assert_eq!(repo_from_input(text), "owner/demo");
        }
    }

    #[test]
    fn exe_asset_requires_a_chosen_exe() {
        let mut form = repo_form();
        form.exes = vec!["other.exe".into()];
        form.select_asset("demo-1.2.3.exe");
        assert_eq!(form.asset_pattern.as_deref(), Some("demo-{version}.exe"));
        assert!(!form.can_save());
        assert!(form.to_fields().is_err());

        form.select_exe("demo.exe", Version::ZERO);
        assert!(form.can_save());
        assert_eq!(form.to_fields().unwrap().version_exe.as_deref(), Some("demo.exe"));
        form.select_exe("demo.exe", Version::ZERO);
        assert_eq!(form.selected_exe.as_deref(), Some("demo.exe"));
    }

    #[test]
    fn version_source_follows_exe_version() {
        let mut form = repo_form();
        assert!(!form.to_fields().unwrap().version_source_exe);

        form.select_exe("demo.exe", Version::ZERO);
        assert!(!form.to_fields().unwrap().version_source_exe);

        form.select_exe("other.exe", Version::parse("1.2.3").unwrap());
        let f = form.to_fields().unwrap();
        assert!(f.version_source_exe);
        assert_eq!(f.version_exe.as_deref(), Some("other.exe"));
    }

    #[test]
    fn changing_repo_invalidates_query_and_blocks_save() {
        let mut form = repo_form();
        form.set_repo("owner/other");
        assert!(form.tag.is_none() && form.assets.is_empty() && form.asset_pattern.is_none());
        assert!(!form.can_save());
        assert_eq!(form.name, "other");
    }

    #[test]
    fn stale_query_response_is_discarded() {
        let latest = || LatestAssets {
            tag_name: "v1.0.0".into(),
            assets: vec!["a-1.0.0.zip".into(), "notes.txt".into(), "a-1.0.0.EXE".into()],
        };
        let mut form = FormState::opened();
        form.mode = FormMode::Manual;
        form.set_repo("owner/demo");
        form.querying = Some("owner/demo".into());

        form.set_repo("owner/demo2");
        assert!(!form.apply_query("owner/demo", Ok(latest())));
        assert!(form.tag.is_none());

        form.set_repo("owner/demo");
        form.querying = Some("owner/demo".into());
        form.open = false;
        assert!(!form.apply_query("owner/demo", Ok(latest())));

        form.open = true;
        assert!(form.apply_query("owner/demo", Ok(latest())));
        assert_eq!(form.assets, vec!["a-1.0.0.zip", "a-1.0.0.EXE"]);
        assert!(form.querying.is_none());
    }

    #[test]
    fn duplicate_id_is_detected_before_register() {
        let tmp = TempDir::new().unwrap();
        let mut form = repo_form();
        form.folder = Some(tmp.path().to_path_buf());
        let (id, json, _) = form.prepare_save(tmp.path()).unwrap();
        assert_eq!(id, "demo");
        assert!(json.contains("demo-{version}.zip"));

        std::fs::create_dir(tmp.path().join("demo")).unwrap();
        let err = form.prepare_save(tmp.path()).unwrap_err();
        assert_eq!(err.user_message, "An app with id demo already exists.");
    }

    #[test]
    fn editing_keeps_marked_preserve_entries_missing_on_disk() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("data")).unwrap();
        let mut form = repo_form();
        form.editing = Some("demo".into());
        form.mode = FormMode::Manual;
        form.preserve_items = vec![PreserveItem {
            label: "gone".into(),
            checked: true,
        }];
        form.set_folder(tmp.path().to_path_buf(), None);
        let by_label = |l: &str| form.preserve_items.iter().find(|i| i.label == l).unwrap().checked;
        assert!(by_label("gone"));
        assert!(!by_label("data"));
        assert_eq!(form.id(), "demo");
    }

    const DISK_PROFILE: &str = r#"{
  "schema": 1,
  "id": "demo",
  "name": "Demo",
  "source": { "repo": "owner/demo", "asset": "demo-{version}.zip", "prerelease": true },
  "install": { "preserve": ["gone"], "verify_unchanged": ["keep.dat"] },
  "processes": ["demo.exe"],
  "backups": { "keep": 9 }
}"#;

    fn edit_setup() -> (TempDir, TempDir, AppProfile) {
        let apps = TempDir::new().unwrap();
        let folder = TempDir::new().unwrap();
        std::fs::create_dir(apps.path().join("demo")).unwrap();
        std::fs::write(apps.path().join("demo").join("profile.json"), DISK_PROFILE).unwrap();
        let profile = AppProfile::from_json(DISK_PROFILE).unwrap();
        (apps, folder, profile)
    }

    #[test]
    fn edit_uses_disk_profile_as_base_and_keeps_hidden_fields() {
        let (apps, folder, profile) = edit_setup();
        let mut form = FormState::for_edit(&profile, folder.path().to_path_buf(), None);
        form.set_name("Demo 2");
        let (id, json, _) = form.prepare_save(apps.path()).unwrap();
        assert_eq!(id, "demo");
        let saved = AppProfile::from_json(&json).unwrap();
        assert_eq!(saved.name, "Demo 2");
        assert!(saved.source.prerelease);
        assert_eq!(saved.install.verify_unchanged, vec!["keep.dat"]);
        assert_eq!(saved.processes, vec!["demo.exe"]);
        assert_eq!(saved.backups.keep, 9);
    }

    #[test]
    fn edit_keeps_id_and_preserve_entry_missing_in_folder() {
        let (apps, folder, profile) = edit_setup();
        let mut form = FormState::for_edit(&profile, folder.path().to_path_buf(), None);
        form.set_repo("owner/other");
        form.queried_repo = Some("owner/other".into());
        form.asset_pattern = Some("other-{version}.zip".into());
        let (id, json, _) = form.prepare_save(apps.path()).unwrap();
        assert_eq!(id, "demo");
        let saved = AppProfile::from_json(&json).unwrap();
        assert_eq!(saved.id, "demo");
        assert_eq!(saved.install.preserve, vec!["gone"]);
    }

    #[test]
    fn edit_keeps_current_asset_after_query_until_another_is_chosen() {
        let (_apps, folder, profile) = edit_setup();
        let mut form = FormState::for_edit(&profile, folder.path().to_path_buf(), None);
        assert!(form.can_save());
        form.querying = Some("owner/demo".into());
        let latest = LatestAssets {
            tag_name: "v2.0.0".into(),
            assets: vec!["demo-2.0.0.zip".into(), "demo-2.0.0.exe".into()],
        };
        assert!(form.apply_query("owner/demo", Ok(latest)));
        assert_eq!(form.asset_pattern.as_deref(), Some("demo-{version}.zip"));
        form.select_asset("demo-2.0.0.exe");
        assert_eq!(form.asset_pattern.as_deref(), Some("demo-{version}.exe"));
        form.set_repo("owner/other");
        assert!(!form.can_save());
    }

    #[test]
    fn edit_keeps_version_source_until_another_exe_is_chosen() {
        let v = Version::parse("10.0.1").unwrap();
        for (source, read, kept) in [
            ("tag", v, VersionSource::Tag),
            ("exe", Version::ZERO, VersionSource::Exe),
        ] {
            let apps = TempDir::new().unwrap();
            let folder = TempDir::new().unwrap();
            let raw = DISK_PROFILE.replace(
                r#""schema": 1,"#,
                &format!(r#""schema": 1, "version": {{ "source": "{source}", "exe": "demo.exe" }},"#),
            );
            std::fs::create_dir(apps.path().join("demo")).unwrap();
            std::fs::write(apps.path().join("demo").join("profile.json"), &raw).unwrap();
            let profile = AppProfile::from_json(&raw).unwrap();
            let mut form = FormState::for_edit(&profile, folder.path().to_path_buf(), None);
            form.exe_version = Some(read);

            let saved = |form: &FormState| {
                let (_, json, _) = form.prepare_save(apps.path()).unwrap();
                AppProfile::from_json(&json).unwrap().version
            };
            assert_eq!(saved(&form), profile.version);
            assert_eq!(saved(&form).source, kept);

            form.select_exe("other.exe", v);
            assert_eq!(saved(&form).source, VersionSource::Exe);
            form.select_exe("other.exe", v);
            assert_eq!(saved(&form).source, VersionSource::Tag);
            form.select_exe("demo.exe", read);
            assert_eq!(saved(&form), profile.version);
        }
    }

    #[test]
    fn fixed_name_exe_can_be_added_with_an_empty_folder() {
        let apps = TempDir::new().unwrap();
        let folder = TempDir::new().unwrap();
        let mut form = repo_form();
        form.set_folder(folder.path().to_path_buf(), None);
        form.select_asset("demo.exe");

        assert_eq!(form.asset_pattern.as_deref(), Some("demo.exe"));
        assert!(form.fixed_name());
        assert_eq!(form.exe_choices(), vec!["demo.exe"]);
        assert_eq!(form.new_exe().as_deref(), Some("demo.exe"));
        assert_eq!(form.selected_exe.as_deref(), Some("demo.exe"));
        assert!(form.can_save());
        let (_, json, _) = form.prepare_save(apps.path()).unwrap();
        let saved = AppProfile::from_json(&json).unwrap();
        assert_eq!(saved.source.asset, "demo.exe");
        assert_eq!(saved.version.exe.as_deref(), Some("demo.exe"));
        assert_eq!(saved.version.source, VersionSource::Tag);
    }

    #[test]
    fn exe_is_preselected_only_when_it_is_the_single_choice() {
        let empty = TempDir::new().unwrap();
        let used = TempDir::new().unwrap();
        std::fs::write(used.path().join("other.exe"), b"").unwrap();
        let mut form = repo_form();
        form.folder = None;
        form.select_asset("demo.exe");
        assert!(form.selected_exe.is_none());

        form.set_folder(empty.path().to_path_buf(), None);
        assert_eq!(form.selected_exe.as_deref(), Some("demo.exe"));
        form.select_asset("demo-cli.exe");
        assert_eq!(form.selected_exe.as_deref(), Some("demo-cli.exe"));

        form.set_folder(used.path().to_path_buf(), None);
        assert!(form.selected_exe.is_none());

        form.select_asset("demo.zip");
        assert!(form.new_exe().is_none() && form.selected_exe.is_none());
    }

    #[test]
    fn changing_package_clears_exe_choice_that_is_no_longer_offered() {
        let folder = TempDir::new().unwrap();
        std::fs::write(folder.path().join("Other.exe"), b"").unwrap();
        let mut form = repo_form();
        form.set_folder(folder.path().to_path_buf(), None);

        form.select_asset("demo-1.2.3.exe");
        assert_eq!(form.exe_choices(), vec!["Other.exe", "demo.exe"]);
        form.select_exe("demo.exe", Version::ZERO);
        form.select_asset("demo-1.2.3.exe");
        assert_eq!(form.selected_exe.as_deref(), Some("demo.exe"));

        form.select_asset("demo-1.2.3.zip");
        assert_eq!(form.exe_choices(), vec!["Other.exe"]);
        assert!(form.selected_exe.is_none() && form.exe_version.is_none());

        form.select_exe("Other.exe", Version::ZERO);
        form.select_asset("demo-1.2.3.exe");
        assert_eq!(form.selected_exe.as_deref(), Some("Other.exe"));

        form.tag = Some("latest".into());
        form.select_asset("demo.zip");
        assert!(form.asset_pattern.is_none());
        assert_eq!(
            form.error.as_deref(),
            Some("Neither the file name nor the release tag includes a version, so updates can't be detected; choose another one.")
        );
    }

    #[test]
    fn edit_keeps_nested_exe_when_package_changes() {
        let apps = TempDir::new().unwrap();
        let folder = TempDir::new().unwrap();
        let raw = DISK_PROFILE
            .replace("demo-{version}.zip", "tool-{version}.exe")
            .replace(
                r#""schema": 1,"#,
                r#""schema": 1, "version": { "source": "tag", "exe": "bin/tool.exe" },"#,
            );
        std::fs::create_dir(apps.path().join("demo")).unwrap();
        std::fs::write(apps.path().join("demo").join("profile.json"), &raw).unwrap();
        let profile = AppProfile::from_json(&raw).unwrap();
        let mut form = FormState::for_edit(&profile, folder.path().to_path_buf(), None);
        form.tag = Some("v2.0.0".into());

        for asset in ["tool-2.0.0.exe", "tool-2.0.0.zip", "tool-2.0.0.exe"] {
            form.select_asset(asset);
            assert_eq!(form.selected_exe.as_deref(), Some("bin/tool.exe"));
        }
        let (_, json, _) = form.prepare_save(apps.path()).unwrap();
        let saved = AppProfile::from_json(&json).unwrap();
        assert_eq!(saved.version.exe.as_deref(), Some("bin/tool.exe"));
    }

    #[test]
    fn edit_fails_when_profile_is_missing_on_disk() {
        let (_apps, folder, profile) = edit_setup();
        let empty = TempDir::new().unwrap();
        let form = FormState::for_edit(&profile, folder.path().to_path_buf(), None);
        assert!(form.prepare_save(empty.path()).is_err());
    }

    #[test]
    fn installer_mode_uses_the_installed_exe_and_requires_silent_args() {
        let apps = TempDir::new().unwrap();
        let folder = TempDir::new().unwrap();
        std::fs::write(folder.path().join("demo.exe"), b"").unwrap();
        std::fs::write(folder.path().join("settings.ini"), b"").unwrap();
        let mut form = FormState::opened();
        form.set_folder(folder.path().to_path_buf(), None);
        form.set_repo("owner/demo");
        form.querying = Some("owner/demo".into());
        assert!(form.apply_query(
            "owner/demo",
            Ok(LatestAssets {
                tag_name: "v1.2.3".into(),
                assets: vec!["demo-1.2.3-setup.exe".into()],
            })
        ));
        form.select_asset("demo-1.2.3-setup.exe");
        assert_eq!(form.asset_pattern.as_deref(), Some("demo-{version}-setup.exe"));
        assert!(!form.is_installer());
        assert!(form.installer_suggested());
        assert!(form.selected_exe.is_none());

        form.set_install_method(InstallMethod::Installer);
        assert!(form.is_installer());
        assert!(!form.installer_suggested());
        assert_eq!(form.selected_exe.as_deref(), Some("demo.exe"));
        assert!(form.new_exe().is_none());
        assert_eq!(form.available_exes(), vec!["demo.exe"]);
        assert_eq!(form.installer_mode, InstallerMode::Silent);
        assert_eq!(form.installer_kind, InstallerKind::Auto);
        assert_eq!(
            form.to_fields().unwrap().installer_args,
            "",
            "automatic presets need no manual arguments"
        );

        form.set_installer_kind(InstallerKind::Custom);
        assert_eq!(
            form.to_fields().unwrap_err().user_message,
            "Enter custom installer arguments containing {folder}."
        );
        form.set_installer_args("  /S  ");
        assert_eq!(
            form.to_fields().unwrap_err().user_message,
            "The arguments must include {folder} so the installer targets the app folder."
        );
        form.set_installer_args("  /S /DIR=\"{folder}\"  ");
        let fields = form.to_fields().unwrap();
        assert_eq!(fields.install_method, InstallMethod::Installer);
        assert_eq!(fields.installer_kind, InstallerKind::Custom);
        assert_eq!(fields.installer_mode, InstallerMode::Silent);
        assert_eq!(fields.installer_args, "/S /DIR=\"{folder}\"");
        assert_eq!(fields.version_exe.as_deref(), Some("demo.exe"));

        let (id, json, _) = form.prepare_save(apps.path()).unwrap();
        assert_eq!(id, "demo");
        let saved = AppProfile::from_json(&json).unwrap();
        assert_eq!(saved.install.method, InstallMethod::Installer);
        assert_eq!(saved.install.installer.kind, InstallerKind::Custom);
        assert_eq!(saved.install.installer.mode, InstallerMode::Silent);
        assert_eq!(saved.install.installer.args, "/S /DIR=\"{folder}\"");
        assert_eq!(saved.version.exe.as_deref(), Some("demo.exe"));
    }

    #[test]
    fn installer_defaults_to_silent_with_automatic_arguments_preview() {
        let folder = TempDir::new().unwrap();
        std::fs::write(folder.path().join("demo.exe"), b"").unwrap();
        let mut form = repo_form();
        form.set_folder(folder.path().to_path_buf(), None);
        form.select_asset("demo-1.2.3-setup.exe");
        form.set_install_method(InstallMethod::Installer);

        assert_eq!(form.installer_mode, InstallerMode::Silent);
        assert_eq!(form.installer_kind, InstallerKind::Auto);
        let preview = form.installer_preview();
        assert!(preview.contains("Inno Setup: /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=\""), "{preview}");
        assert!(preview.contains("NSIS: /S /D="), "{preview}");

        form.set_installer_kind(InstallerKind::Inno);
        assert!(form.installer_preview().starts_with("/VERYSILENT"));
        form.set_installer_kind(InstallerKind::Nsis);
        assert!(form.installer_preview().starts_with("/S /D="));
        form.set_installer_silent(false);
        assert_eq!(
            form.installer_preview(),
            format!("/D={}", folder.path().display())
        );
    }

    #[test]
    fn installer_mode_requires_an_installed_exe_and_switches_back_cleanly() {
        let folder = TempDir::new().unwrap();
        let mut form = repo_form();
        form.set_folder(folder.path().to_path_buf(), None);
        form.select_asset("demo-1.2.3-setup.exe");
        assert_eq!(form.new_exe().as_deref(), Some("demo-setup.exe"));

        form.set_install_method(InstallMethod::Installer);
        assert!(form.selected_exe.is_none());
        assert!(form.new_exe().is_none());
        assert!(!form.can_save());
        assert_eq!(
            form.to_fields().unwrap_err().user_message,
            "Choose the installed executable in the folder."
        );

        form.set_install_method(InstallMethod::Portable);
        assert_eq!(form.new_exe().as_deref(), Some("demo-setup.exe"));
    }

    #[test]
    fn edit_preserves_installer_settings_and_unknown_timeout() {
        let apps = TempDir::new().unwrap();
        let folder = TempDir::new().unwrap();
        std::fs::write(folder.path().join("demo.exe"), b"").unwrap();
        let raw = DISK_PROFILE
            .replace("demo-{version}.zip", "demo-{version}-setup.exe")
            .replace(
                r#""install": { "preserve": ["gone"], "verify_unchanged": ["keep.dat"] },"#,
                r#""install": { "preserve": ["gone"], "verify_unchanged": ["keep.dat"], "method": "installer", "installer": { "type": "inno", "mode": "silent", "args": "/DIR=\"{folder}\"", "timeout_secs": 120 } }, "version": { "source": "exe", "exe": "demo.exe" },"#,
            );
        std::fs::create_dir(apps.path().join("demo")).unwrap();
        std::fs::write(apps.path().join("demo").join("profile.json"), &raw).unwrap();
        let profile = AppProfile::from_json(&raw).unwrap();
        let mut form = FormState::for_edit(&profile, folder.path().to_path_buf(), None);
        assert!(form.is_installer());
        assert_eq!(form.installer_kind, InstallerKind::Inno);
        assert_eq!(form.installer_mode, InstallerMode::Silent);
        assert_eq!(form.installer_args, "/DIR=\"{folder}\"");
        assert_eq!(form.selected_exe.as_deref(), Some("demo.exe"));

        form.set_installer_args("/S /DIR=\"{folder}\" /NORESTART");
        let (_, json, _) = form.prepare_save(apps.path()).unwrap();
        let saved = AppProfile::from_json(&json).unwrap();
        assert_eq!(saved.install.method, InstallMethod::Installer);
        assert_eq!(saved.install.installer.kind, InstallerKind::Inno);
        assert_eq!(saved.install.installer.mode, InstallerMode::Silent);
        assert_eq!(saved.install.installer.args, "/S /DIR=\"{folder}\" /NORESTART");
        assert_eq!(saved.install.installer.timeout_secs, 120);
    }
}
