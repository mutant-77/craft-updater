#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

slint::include_modules!();

mod controller;
mod form;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewState {
    Available,
    Updating,
    Installing,
    Processes,
    Error,
    UpToDate,
    Empty,
    NoApps,
    Apps,
    Form,
    Installer,
    Warning,
    Remove,
}

impl PreviewState {
    fn from_args() -> Option<Self> {
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--preview"
                && let Some(val) = args.next()
            {
                let state = match val.to_ascii_lowercase().as_str() {
                    "available" => Self::Available,
                    "updating" => Self::Updating,
                    "installing" => Self::Installing,
                    "processes" => Self::Processes,
                    "error" => Self::Error,
                    "uptodate" => Self::UpToDate,
                    "empty" => Self::Empty,
                    "noapps" => Self::NoApps,
                    "apps" => Self::Apps,
                    "form" => Self::Form,
                    "installer" => Self::Installer,
                    "warning" => Self::Warning,
                    "remove" => Self::Remove,
                    _ => Self::Available,
                };
                return Some(state);
            }
        }
        None
    }
}

fn sample_backups() -> Vec<BackupItemData> {
    vec![
        BackupItemData {
            id: "20261212-2105".into(),
            version: "v1.4.2".into(),
            date_text: "Today, 21:05".into(),
            reason_text: "Before updating to v1.5.0".into(),
            size_text: "128 MB".into(),
            is_latest: true,
            is_pinned: false,
        },
        BackupItemData {
            id: "20261204-1840".into(),
            version: "v1.4.0".into(),
            date_text: "04 Dec 2026".into(),
            reason_text: "Before updating to v1.4.2".into(),
            size_text: "126 MB".into(),
            is_latest: false,
            is_pinned: true,
        },
        BackupItemData {
            id: "20261119-0915".into(),
            version: "v1.3.5".into(),
            date_text: "19 Nov 2026".into(),
            reason_text: "Before updating to v1.4.0".into(),
            size_text: "130 MB".into(),
            is_latest: false,
            is_pinned: false,
        },
    ]
}

fn step(
    title: &str,
    subtitle: &str,
    status: StepState,
    right_label: &str,
) -> StepItemData {
    StepItemData {
        title: title.into(),
        subtitle: subtitle.into(),
        status,
        show_progress: false,
        progress: 0.0,
        right_label: right_label.into(),
        show_process_banner: false,
        tech_detail: SharedString::default(),
    }
}

fn strip_item(id: &str, initials: &str, indicator: AppIndicator, active: bool) -> AppStripItem {
    AppStripItem {
        id: id.into(),
        initials: initials.into(),
        icon: slint::Image::default(),
        has_icon: false,
        indicator,
        active,
    }
}

fn str_model(items: &[&str]) -> ModelRc<SharedString> {
    let items: Vec<SharedString> = items.iter().map(|s| (*s).into()).collect();
    ModelRc::from(Rc::new(VecModel::from(items)))
}

fn fill_form(ui: &MainWindow, checked: &[&str]) {
    let form = ui.global::<FormBridge>();
    form.set_mode(AppFormMode::Manual);
    form.set_editing(false);
    form.set_repo_text("owner/demo".into());
    form.set_name_text("Demo App".into());
    form.set_id_text("demo".into());
    form.set_tag_text("v1.5.0".into());
    form.set_assets(str_model(&["demo-windows-x64.zip", "demo-setup.exe"]));
    form.set_selected_asset("demo-windows-x64.zip".into());
    form.set_fixed_name(true);
    form.set_folder_text(r"C:\Apps\Demo".into());
    form.set_has_folder(true);
    form.set_exes(str_model(&["demo.exe", "demo-cli.exe"]));
    form.set_selected_exe("demo.exe".into());
    form.set_exe_version_text("1.4.2".into());
    let items: Vec<FormCheckItem> = ["data", "config.json", "logs"]
        .into_iter()
        .map(|label| FormCheckItem {
            label: label.into(),
            checked: checked.contains(&label),
        })
        .collect();
    form.set_preserve_items(ModelRc::from(Rc::new(VecModel::from(items))));
    form.set_protected_text(checked.join(", ").into());
    form.set_can_save(true);
    ui.set_form_open(true);
}

fn fill_installer_form(ui: &MainWindow) {
    fill_form(ui, &["data"]);
    let form = ui.global::<FormBridge>();
    form.set_assets(str_model(&["demo-1.5.0-installer.exe"]));
    form.set_selected_asset("demo-1.5.0-installer.exe".into());
    form.set_exes(str_model(&["demo.exe"]));
    form.set_selected_exe("demo.exe".into());
    form.set_exe_version_text("v1.4.2".into());
    form.set_exe_package(true);
    form.set_fixed_name(false);
    form.set_installer(true);
    form.set_installer_kind("auto".into());
    form.set_installer_silent(true);
    form.set_installer_args("".into());
    form.set_installer_preview(
        "Detected when updating:\nInno Setup: /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=\"C:\\Apps\\Demo\" /MERGETASKS=\"!desktopicon\"\nNSIS: /S /D=C:\\Apps\\Demo"
            .into(),
    );
    form.set_installer_suggested(false);
}

fn apply_preview(ui: &MainWindow, state: PreviewState) {
    if state == PreviewState::NoApps {
        controller::apply_empty_apps_to_ui(ui);
        ui.set_app_strip_items(ModelRc::from(Rc::new(VecModel::<AppStripItem>::default())));
        ui.set_active_tab(AppTab::Update);
        ui.set_view_mode(AppViewMode::Steps);
        return;
    }

    ui.set_has_apps(true);
    ui.set_app_id("demo".into());
    ui.set_app_manageable(true);
    ui.set_app_busy(false);
    ui.set_app_name("Demo App".into());
    ui.set_app_initials("D".into());
    ui.set_has_app_icon(false);
    ui.set_protected_text("data".into());
    ui.set_has_preserve(true);

    let strip = if state == PreviewState::Apps {
        vec![
            strip_item("demo-ok", "O", AppIndicator::None, false),
            strip_item("demo", "D", AppIndicator::Available, true),
            strip_item("demo-err", "E", AppIndicator::Error, false),
        ]
    } else {
        vec![strip_item("demo", "D", AppIndicator::None, true)]
    };
    ui.set_app_strip_items(ModelRc::from(Rc::new(VecModel::from(strip))));

    let backups = if state == PreviewState::Empty {
        Vec::new()
    } else {
        sample_backups()
    };
    let has_backups = !backups.is_empty();
    ui.set_backups(ModelRc::from(Rc::new(VecModel::from(backups))));
    ui.set_backups_total_size_text(if has_backups { "384 MB" } else { "0 MB" }.into());
    ui.set_backups_max_unpinned(5);
    ui.set_quick_restore_text(if has_backups {
        "Roll back to v1.4.2".into()
    } else {
        "No backups".into()
    });

    ui.set_release_summary(ReleaseSummaryData {
        title: "Demo App v1.5.0 is ready to install".into(),
        description: "A compressed backup of v1.4.2 will be saved automatically before replacing the binaries. Will not be modified: data.".into(),
        package_value: "demo-windows-x64.zip · 145 MB".into(),
        verification_value: "SHA-256".into(),
        backup_value: "Will be added to Saved backups".into(),
        source_value: "github.com/owner/demo".into(),
    });

    match state {
        PreviewState::Available
        | PreviewState::Apps
        | PreviewState::Form
        | PreviewState::Installer
        | PreviewState::Warning
        | PreviewState::Remove => {
            ui.set_active_tab(AppTab::Update);
            ui.set_view_mode(AppViewMode::Summary);
            ui.set_installed_version("v1.4.2".into());
            ui.set_latest_version("v1.5.0".into());
            ui.set_latest_version_tone(LatestVersionTone::Available);
            ui.set_pill_kind(PillKind::Info);
            ui.set_pill_text("v1.5.0 available".into());
            ui.set_backups_actions_enabled(true);
            ui.set_quick_restore_enabled(has_backups);
            ui.set_secondary_text("Force reinstall".into());
            ui.set_secondary_enabled(true);
            ui.set_primary_text("Update to v1.5.0".into());
            ui.set_primary_enabled(true);
            match state {
                PreviewState::Form => fill_form(ui, &["data"]),
                PreviewState::Installer => fill_installer_form(ui),
                PreviewState::Warning => fill_form(ui, &["data", "config.json"]),
                PreviewState::Remove => {
                    // El cambio de `app-id` cierra la confirmación: se procesa antes de abrirla.
                    slint::platform::update_timers_and_animations();
                    ui.set_rail_confirm_remove(true);
                }
                _ => {}
            }
        }
        PreviewState::Updating => {
            ui.set_active_tab(AppTab::Update);
            ui.set_view_mode(AppViewMode::Steps);
            ui.set_installed_version("v1.4.2".into());
            ui.set_latest_version("v1.5.0".into());
            ui.set_latest_version_tone(LatestVersionTone::Available);
            ui.set_pill_kind(PillKind::Info);
            ui.set_pill_text("Updating…".into());
            ui.set_backups_actions_enabled(false);
            ui.set_quick_restore_enabled(false);
            ui.set_secondary_text("Force reinstall".into());
            ui.set_secondary_enabled(false);
            ui.set_primary_text("Cancel".into());
            ui.set_primary_enabled(true);

            let mut download_step = step(
                "Downloading Demo App v1.5.0",
                "118 MB of 145 MB · 14.2 MB/s",
                StepState::Running,
                "81%",
            );
            download_step.show_progress = true;
            download_step.progress = 0.81;

            let steps = vec![
                step(
                    "Check latest version",
                    "v1.4.2 installed · v1.5.0 found on GitHub",
                    StepState::Completed,
                    "0.4 s",
                ),
                download_step,
                step(
                    "Verify integrity (SHA-256) and extract",
                    "",
                    StepState::Pending,
                    "",
                ),
                step("Save backup of v1.4.2", "", StepState::Pending, ""),
                step(
                    "Install files and verify data",
                    "",
                    StepState::Pending,
                    "",
                ),
            ];
            ui.set_steps(ModelRc::from(Rc::new(VecModel::from(steps))));
        }
        PreviewState::Installing => {
            ui.set_active_tab(AppTab::Update);
            ui.set_view_mode(AppViewMode::Steps);
            ui.set_installed_version("v1.4.2".into());
            ui.set_latest_version("v1.5.0".into());
            ui.set_latest_version_tone(LatestVersionTone::Available);
            ui.set_pill_kind(PillKind::Info);
            ui.set_pill_text("Updating…".into());
            ui.set_backups_actions_enabled(false);
            ui.set_quick_restore_enabled(false);
            ui.set_secondary_text("Force reinstall".into());
            ui.set_secondary_enabled(false);
            ui.set_primary_text("Installing…".into());
            ui.set_primary_enabled(false);

            let steps = vec![
                step(
                    "Check latest version",
                    "v1.4.2 installed · v1.5.0 found on GitHub",
                    StepState::Completed,
                    "0.4 s",
                ),
                step(
                    "Downloading Demo App v1.5.0",
                    "145 MB of 145 MB · completed",
                    StepState::Completed,
                    "9.8 s",
                ),
                step(
                    "Verify integrity (SHA-256) and extract",
                    "Hash verified · files ready in staging",
                    StepState::Completed,
                    "1.4 s",
                ),
                step(
                    "Save backup of v1.4.2",
                    "Compressed backup saved (128 MB)",
                    StepState::Completed,
                    "2.1 s",
                ),
                step(
                    "Install files and verify data",
                    "Applying atomic update in the root folder…",
                    StepState::Running,
                    "",
                ),
            ];
            ui.set_steps(ModelRc::from(Rc::new(VecModel::from(steps))));
        }
        PreviewState::Processes => {
            ui.set_active_tab(AppTab::Update);
            ui.set_view_mode(AppViewMode::Steps);
            ui.set_installed_version("v1.4.2".into());
            ui.set_latest_version("v1.5.0".into());
            ui.set_latest_version_tone(LatestVersionTone::Available);
            ui.set_pill_kind(PillKind::Warn);
            ui.set_pill_text("Action required".into());
            ui.set_backups_actions_enabled(false);
            ui.set_quick_restore_enabled(false);
            ui.set_secondary_text("Force reinstall".into());
            ui.set_secondary_enabled(false);
            ui.set_primary_text("Waiting…".into());
            ui.set_primary_enabled(false);

            let mut proc_step = step(
                "Running Demo App processes",
                "They are locking the executables in this folder.",
                StepState::Warning,
                "",
            );
            proc_step.show_process_banner = true;

            let steps = vec![
                step(
                    "Download and verify v1.5.0 package",
                    "SHA-256 verified · files ready in staging",
                    StepState::Completed,
                    "11.2 s",
                ),
                proc_step,
                step(
                    "Save backup of v1.4.2 and install v1.5.0",
                    "",
                    StepState::Pending,
                    "",
                ),
            ];
            ui.set_steps(ModelRc::from(Rc::new(VecModel::from(steps))));
            ui.set_processes(ModelRc::from(Rc::new(VecModel::from(vec![
                ProcessItemData {
                    name: "demo.exe".into(),
                    pid: 14820,
                },
                ProcessItemData {
                    name: "demo-cli.exe".into(),
                    pid: 19204,
                },
            ]))));
        }
        PreviewState::Error => {
            ui.set_active_tab(AppTab::Update);
            ui.set_view_mode(AppViewMode::Steps);
            ui.set_installed_version("v1.4.2".into());
            ui.set_latest_version("v1.5.0".into());
            ui.set_latest_version_tone(LatestVersionTone::Available);
            ui.set_pill_kind(PillKind::Err);
            ui.set_pill_text("Update failed".into());
            ui.set_backups_actions_enabled(true);
            ui.set_quick_restore_enabled(has_backups);
            ui.set_secondary_text("Check".into());
            ui.set_secondary_enabled(true);
            ui.set_primary_text("Retry".into());
            ui.set_primary_enabled(true);

            let mut err_step = step(
                "SHA-256 verification mismatch",
                "Installation was cancelled to protect your current version (v1.4.2 remains intact).",
                StepState::Failed,
                "",
            );
            err_step.tech_detail = "Asset: demo-1.5.0-windows-x64.zip\nExpected: 9F4C2A8E10B4...D18A\nGot: 3A71E0C94B22...7F01".into();

            let steps = vec![
                step(
                    "Check latest version",
                    "v1.5.0 available",
                    StepState::Completed,
                    "",
                ),
                step(
                    "Download v1.5.0 package",
                    "145 MB downloaded",
                    StepState::Completed,
                    "",
                ),
                err_step,
            ];
            ui.set_steps(ModelRc::from(Rc::new(VecModel::from(steps))));
        }
        PreviewState::NoApps => {}
        PreviewState::UpToDate | PreviewState::Empty => {
            ui.set_active_tab(if state == PreviewState::Empty {
                AppTab::Backups
            } else {
                AppTab::Update
            });
            ui.set_view_mode(AppViewMode::Steps);
            ui.set_installed_version("v1.5.0".into());
            ui.set_latest_version("v1.5.0".into());
            ui.set_latest_version_tone(LatestVersionTone::UpToDate);
            ui.set_pill_kind(PillKind::Ok);
            ui.set_pill_text("Up to date".into());
            ui.set_backups_actions_enabled(true);
            ui.set_quick_restore_enabled(has_backups);
            ui.set_secondary_text("Force reinstall".into());
            ui.set_secondary_enabled(true);
            ui.set_primary_text("Check again".into());
            ui.set_primary_enabled(true);

            let steps = vec![
                step(
                    "You already have the latest version installed (v1.5.0)",
                    "Checked a few seconds ago against owner/demo",
                    StepState::Completed,
                    "",
                ),
                step(
                    "data intact",
                    "Protected folder verified unchanged",
                    StepState::Completed,
                    "",
                ),
            ];
            ui.set_steps(ModelRc::from(Rc::new(VecModel::from(steps))));
        }
    }
}

fn wire_preview_callbacks(ui: &MainWindow) {
    ui.on_primary_action(|| eprintln!("[preview] primary-action"));
    ui.on_secondary_action(|| eprintln!("[preview] secondary-action"));
    ui.on_quick_restore_action(|| eprintln!("[preview] quick-restore-action"));
    ui.on_close_processes_and_continue(|| eprintln!("[preview] close-processes-and-continue"));
    ui.on_cancel_processes_action(|| eprintln!("[preview] cancel-processes-action"));
    ui.on_restore_backup(|id| eprintln!("[preview] restore-backup: {id}"));
    ui.on_toggle_pin_backup(|id| eprintln!("[preview] toggle-pin-backup: {id}"));
    ui.on_delete_backup(|id| eprintln!("[preview] delete-backup: {id}"));
    ui.on_select_app(|id| eprintln!("[preview] select-app: {id}"));
    ui.on_add_app(|| eprintln!("[preview] add-app"));
    ui.on_edit_app(|| eprintln!("[preview] edit-app"));
    ui.on_export_app(|| eprintln!("[preview] export-app"));
    ui.on_remove_app(|| eprintln!("[preview] remove-app"));
    let form = ui.global::<FormBridge>();
    form.on_cancel(|| eprintln!("[preview] form-cancel"));
    form.on_back(|| eprintln!("[preview] form-back"));
    form.on_choose_import_json(|| eprintln!("[preview] form-choose-import-json"));
    form.on_repo_edited(|t| eprintln!("[preview] form-repo-edited: {t}"));
    form.on_name_edited(|t| eprintln!("[preview] form-name-edited: {t}"));
    form.on_query_repo(|| eprintln!("[preview] form-query-repo"));
    form.on_select_asset(|a| eprintln!("[preview] form-select-asset: {a}"));
    form.on_pick_folder(|| eprintln!("[preview] form-pick-folder"));
    form.on_select_exe(|e| eprintln!("[preview] form-select-exe: {e}"));
    form.on_toggle_preserve(|l| eprintln!("[preview] form-toggle-preserve: {l}"));
    form.on_use_portable(|| eprintln!("[preview] form-use-portable"));
    form.on_use_installer(|| eprintln!("[preview] form-use-installer"));
    form.on_set_installer_kind(|k| eprintln!("[preview] form-set-installer-kind: {k}"));
    form.on_set_installer_silent(|s| eprintln!("[preview] form-set-installer-silent: {s}"));
    form.on_installer_args_edited(|a| eprintln!("[preview] form-installer-args-edited: {a}"));
    form.on_save(|| eprintln!("[preview] form-save"));
}

fn load_startup_apps() -> Result<
    (
        craft_updater::config::Globals,
        Vec<(
            String,
            Result<craft_updater::config::AppConfig, craft_updater::core::events::CoreError>,
        )>,
    ),
    craft_updater::core::events::CoreError,
> {
    let globals = craft_updater::config::Globals::load()?;
    let slots = craft_updater::apps::list(&globals.apps_dir)?;
    let apps = slots
        .into_iter()
        .map(|slot| {
            let config = slot
                .app
                .map(|app| craft_updater::config::AppConfig::new(&globals, app));
            (slot.id, config)
        })
        .collect();
    Ok((globals, apps))
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = MainWindow::new()?;
    #[cfg(windows)]
    if let Some(icon) = std::env::current_exe()
        .ok()
        .and_then(|exe| controller::load_exe_icon(&exe, 256))
    {
        ui.set_window_icon(icon);
    }
    if let Some(preview_state) = PreviewState::from_args() {
        apply_preview(&ui, preview_state);
        wire_preview_callbacks(&ui);
    } else {
        match load_startup_apps() {
            Ok((globals, apps)) => controller::start(&ui, globals, apps),
            Err(err) => controller::show_startup_error(&ui, err),
        }
    }
    ui.run()
}
