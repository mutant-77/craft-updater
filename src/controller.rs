use crate::form::{self, FormState};
use crate::{
    AppIndicator, AppStripItem, AppTab, AppViewMode, BackupItemData, LatestVersionTone,
    MainWindow, PillKind, ProcessItemData, ReleaseSummaryData, StepItemData, StepState,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use time::format_description::well_known::Rfc3339;
use time::{Month, OffsetDateTime, UtcOffset};
use craft_updater::config::{AppConfig, Globals, TokenSource};
use craft_updater::core::events::{
    BackupReason, BackupsState, CoreError, OperationKind, ProcessDecision, ProcessInfo,
    ReleaseInfo, StepId, StepStatus, UiEvent,
};
use craft_updater::core::github::GitHubClient;
use craft_updater::core::pipeline;
use craft_updater::core::store::BackupStore;
use craft_updater::core::version::Version;
use craft_updater::platform::windows::WindowsPlatform;
use craft_updater::profile::AppProfile;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Debug, Clone)]
pub enum WorkerCommand {
    Check {
        config: AppConfig,
    },
    Update {
        config: AppConfig,
        force: bool,
        cached_release: Option<ReleaseInfo>,
    },
    Restore {
        config: AppConfig,
        target_id: Option<String>,
    },
    TogglePin {
        config: AppConfig,
        id: String,
    },
    DeleteBackup {
        config: AppConfig,
        id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppPhase {
    Checking,
    Available,
    UpToDate,
    RunningCancelable,
    WaitingProcesses,
    CriticalInstalling,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StepEntry {
    pub id: Option<StepId>,
    pub title: String,
    pub subtitle: String,
    pub status: StepStatus,
    pub show_progress: bool,
    pub progress: f32,
    pub right_label: String,
    pub show_process_banner: bool,
    pub tech_detail: String,
}

impl StepEntry {
    fn pending(id: StepId, title: impl Into<String>) -> Self {
        Self {
            id: Some(id),
            title: title.into(),
            subtitle: String::new(),
            status: StepStatus::Pending,
            show_progress: false,
            progress: 0.0,
            right_label: String::new(),
            show_process_banner: false,
            tech_detail: String::new(),
        }
    }

    fn to_slint(&self) -> StepItemData {
        StepItemData {
            title: SharedString::from(&self.title),
            subtitle: SharedString::from(&self.subtitle),
            status: map_step_status(self.status),
            show_progress: self.show_progress,
            progress: self.progress,
            right_label: SharedString::from(&self.right_label),
            show_process_banner: self.show_process_banner,
            tech_detail: SharedString::from(&self.tech_detail),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppLabels {
    pub name: String,
    pub repo: String,
    pub preserve: Vec<String>,
    pub verify_unchanged: Vec<String>,
}

impl AppLabels {
    pub fn from_profile(profile: &AppProfile) -> Self {
        Self {
            name: profile.name.clone(),
            repo: profile.source.repo.clone(),
            preserve: profile.install.preserve.clone(),
            verify_unchanged: profile.install.verify_unchanged.clone(),
        }
    }
}

pub fn app_initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .flat_map(|c| c.to_uppercase())
        .collect()
}

#[derive(Debug, Clone)]
pub struct ControllerState {
    pub phase: AppPhase,
    pub active_tab: AppTab,
    pub view_mode: AppViewMode,
    pub busy: bool,
    pub labels: AppLabels,
    pub installed_version: String,
    pub cached_release: Option<ReleaseInfo>,
    pub update_available: bool,
    pub active_operation: Option<OperationKind>,
    pub last_failed_operation: Option<OperationKind>,
    pub fatal_startup_error: bool,
    pub close_warn_active: bool,
    pub steps: Vec<StepEntry>,
    pub processes: Vec<ProcessInfo>,
    pub backups: BackupsState,
}

impl ControllerState {
    pub fn new(labels: AppLabels) -> Self {
        Self {
            phase: AppPhase::Checking,
            active_tab: AppTab::Update,
            view_mode: AppViewMode::Steps,
            busy: true,
            labels,
            installed_version: "0.0.0".to_string(),
            cached_release: None,
            update_available: false,
            active_operation: Some(OperationKind::Check),
            last_failed_operation: None,
            fatal_startup_error: false,
            close_warn_active: false,
            steps: vec![StepEntry::pending(
                StepId::Check,
                "Checking latest version on GitHub",
            )],
            processes: Vec::new(),
            backups: BackupsState {
                items: Vec::new(),
                total_size_bytes: 0,
                max_unpinned: 5,
            },
        }
    }

    pub fn recompute_update_available(&mut self) {
        self.update_available = match &self.cached_release {
            Some(release) => {
                let latest = Version::parse_or_zero(&release.version);
                let installed = Version::parse_or_zero(&self.installed_version);
                latest > installed
            }
            None => false,
        };
    }

    pub fn apply_event(&mut self, event: UiEvent) {
        match event {
            UiEvent::LocalStateLoaded {
                installed_version,
                root: _,
                backups,
            } => {
                self.installed_version = installed_version;
                self.backups = backups;
                self.recompute_update_available();
            }
            UiEvent::OperationStarted { operation } => {
                self.busy = true;
                self.active_operation = Some(operation.clone());
                self.close_warn_active = false;
                self.processes.clear();
                match operation {
                    OperationKind::Check => {
                        self.phase = AppPhase::Checking;
                        self.view_mode = AppViewMode::Steps;
                        self.steps = vec![StepEntry::pending(
                            StepId::Check,
                            "Checking latest version on GitHub",
                        )];
                    }
                    OperationKind::Update | OperationKind::ForceReinstall => {
                        self.active_tab = AppTab::Update;
                        self.view_mode = AppViewMode::Steps;
                        self.phase = AppPhase::RunningCancelable;
                        self.steps = vec![
                            StepEntry::pending(StepId::Check, "Checking target version"),
                            StepEntry::pending(StepId::Download, "Downloading official package"),
                            StepEntry::pending(
                                StepId::VerifyAndExtract,
                                "Verifying integrity and extracting",
                            ),
                            StepEntry::pending(StepId::CreateBackup, "Creating pre-update backup"),
                            StepEntry::pending(
                                StepId::InstallAndVerify,
                                "Installing and verifying files",
                            ),
                        ];
                    }
                    OperationKind::RestoreLatest | OperationKind::RestoreById(_) => {
                        self.active_tab = AppTab::Update;
                        self.view_mode = AppViewMode::Steps;
                        self.phase = AppPhase::RunningCancelable;
                        self.steps = vec![
                            StepEntry::pending(
                                StepId::ValidateBackup,
                                "Validating selected backup",
                            ),
                            StepEntry::pending(
                                StepId::CreateBackup,
                                "Creating safety backup",
                            ),
                            StepEntry::pending(StepId::RestoreBackup, "Restoring version"),
                        ];
                    }
                }
            }
            UiEvent::CheckCompleted {
                installed_version,
                release,
                update_available,
            } => {
                self.installed_version = installed_version;
                self.cached_release = Some(release);
                self.update_available = update_available;
                if matches!(self.active_operation, Some(OperationKind::Check)) {
                    if update_available {
                        self.phase = AppPhase::Available;
                        self.view_mode = AppViewMode::Summary;
                    } else {
                        self.phase = AppPhase::UpToDate;
                        self.view_mode = AppViewMode::Steps;
                    }
                }
            }
            UiEvent::StepStarted { step, label } => {
                if self.phase == AppPhase::WaitingProcesses && step != StepId::CheckProcesses {
                    self.processes.clear();
                    self.phase = AppPhase::RunningCancelable;
                }
                let entry = self.ensure_step_mut(step);
                entry.title = label;
                entry.subtitle.clear();
                entry.status = StepStatus::Running;
                entry.show_progress = false;
                entry.progress = 0.0;
                entry.right_label.clear();
                entry.show_process_banner = false;
                entry.tech_detail.clear();
            }
            UiEvent::StepProgress {
                step,
                current_bytes,
                total_bytes,
                speed_bps,
                detail,
            } => {
                let entry = self.ensure_step_mut(step);
                if let Some(total) = total_bytes.filter(|t| *t > 0) {
                    let frac = (current_bytes as f32 / total as f32).clamp(0.0, 1.0);
                    let mut sub = format!(
                        "{} of {}",
                        format_size_mb(current_bytes),
                        format_size_mb(total)
                    );
                    if let Some(bps) = speed_bps {
                        sub.push_str(&format!(" · {}", format_speed_mbps(bps)));
                    }
                    entry.subtitle = sub;
                    entry.show_progress = true;
                    entry.progress = frac;
                    entry.right_label = format!("{:.0}%", frac * 100.0);
                } else {
                    entry.show_progress = false;
                    entry.subtitle = if detail.is_empty() {
                        format_size_mb(current_bytes)
                    } else {
                        detail
                    };
                }
            }
            UiEvent::StepCompleted {
                step,
                detail,
                elapsed_ms,
            } => {
                if step == StepId::CheckProcesses {
                    self.processes.clear();
                    if self.phase == AppPhase::WaitingProcesses {
                        self.phase = AppPhase::RunningCancelable;
                    }
                }
                let entry = self.ensure_step_mut(step);
                entry.status = StepStatus::Completed;
                entry.show_progress = false;
                entry.show_process_banner = false;
                entry.right_label = format_elapsed_ms(elapsed_ms);
                entry.subtitle = if step == StepId::Download {
                    if let Some(bytes) = detail
                        .split_whitespace()
                        .next()
                        .and_then(|n| n.parse::<u64>().ok())
                    {
                        format!("{} downloaded", format_size_mb(bytes))
                    } else {
                        detail
                    }
                } else {
                    detail
                };
            }
            UiEvent::StepWarning {
                step,
                message,
                elapsed_ms,
            } => {
                let entry = self.ensure_step_mut(step);
                entry.status = StepStatus::Warning;
                entry.show_progress = false;
                entry.subtitle = message;
                entry.right_label = format_elapsed_ms(elapsed_ms);
            }
            UiEvent::StepFailed {
                step,
                error,
                elapsed_ms,
            } => {
                let entry = self.ensure_step_mut(step);
                entry.status = StepStatus::Failed;
                entry.show_progress = false;
                entry.show_process_banner = false;
                entry.subtitle = error.user_message;
                entry.tech_detail = error.tech_detail;
                entry.right_label = format_elapsed_ms(elapsed_ms);

                self.busy = false;
                self.close_warn_active = false;
                self.processes.clear();
                self.phase = AppPhase::Error;
                self.view_mode = AppViewMode::Steps;
                if self.active_operation.is_some() {
                    self.last_failed_operation = self.active_operation.take();
                }
            }
            UiEvent::ProcessesDetected { processes } => {
                self.processes = processes;
                self.phase = AppPhase::WaitingProcesses;
                let entry = self.ensure_step_mut(StepId::CheckProcesses);
                entry.status = StepStatus::Warning;
                entry.show_progress = false;
                entry.show_process_banner = true;
            }
            UiEvent::CriticalPhaseEntered => {
                self.phase = AppPhase::CriticalInstalling;
            }
            UiEvent::CriticalPhaseExited => {
                self.close_warn_active = false;
                if self.phase == AppPhase::CriticalInstalling {
                    self.phase = AppPhase::RunningCancelable;
                }
            }
            UiEvent::BackupsUpdated { backups } => {
                self.backups = backups;
                if self.active_operation.is_none() {
                    self.busy = false;
                }
            }
            UiEvent::OperationCancelled { operation: _ } => {
                self.busy = false;
                self.active_operation = None;
                self.close_warn_active = false;
                self.processes.clear();
                self.recompute_update_available();
                if self.update_available {
                    self.phase = AppPhase::Available;
                    self.view_mode = AppViewMode::Summary;
                } else {
                    self.phase = AppPhase::UpToDate;
                    self.view_mode = AppViewMode::Steps;
                }
            }
            UiEvent::OperationFinished {
                operation,
                installed_version,
                elapsed_ms: _,
            } => {
                self.busy = false;
                self.active_operation = None;
                self.last_failed_operation = None;
                self.close_warn_active = false;
                self.processes.clear();
                self.steps.retain(|s| s.status != StepStatus::Pending);
                self.installed_version = installed_version;
                self.recompute_update_available();

                match operation {
                    OperationKind::Check => {
                        if self.update_available {
                            self.phase = AppPhase::Available;
                            self.view_mode = AppViewMode::Summary;
                        } else {
                            self.phase = AppPhase::UpToDate;
                            self.view_mode = AppViewMode::Steps;
                        }
                    }
                    OperationKind::Update | OperationKind::ForceReinstall => {
                        self.update_available = false;
                        self.phase = AppPhase::UpToDate;
                        self.view_mode = AppViewMode::Steps;
                    }
                    OperationKind::RestoreLatest | OperationKind::RestoreById(_) => {
                        self.phase = if self.update_available {
                            AppPhase::Available
                        } else {
                            AppPhase::UpToDate
                        };
                        self.view_mode = AppViewMode::Steps;
                    }
                }
            }
        }
    }

    pub fn apply_synthetic_error(&mut self, error: CoreError, switch_to_update_tab: bool) {
        self.busy = false;
        self.close_warn_active = false;
        self.processes.clear();
        if switch_to_update_tab {
            self.active_tab = AppTab::Update;
        }
        self.view_mode = AppViewMode::Steps;
        self.phase = AppPhase::Error;
        if self.active_operation.is_some() {
            self.last_failed_operation = self.active_operation.take();
        }
        self.steps.push(StepEntry {
            id: None,
            title: "Operation failed".to_string(),
            subtitle: error.user_message,
            status: StepStatus::Failed,
            show_progress: false,
            progress: 0.0,
            right_label: String::new(),
            show_process_banner: false,
            tech_detail: error.tech_detail,
        });
    }

    pub fn apply_startup_error(&mut self, error: CoreError) {
        self.fatal_startup_error = true;
        self.busy = false;
        self.active_operation = None;
        self.active_tab = AppTab::Update;
        self.view_mode = AppViewMode::Steps;
        self.phase = AppPhase::Error;
        self.steps = vec![StepEntry {
            id: None,
            title: "Startup configuration error".to_string(),
            subtitle: error.user_message,
            status: StepStatus::Failed,
            show_progress: false,
            progress: 0.0,
            right_label: String::new(),
            show_process_banner: false,
            tech_detail: error.tech_detail,
        }];
    }

    fn ensure_step_mut(&mut self, step: StepId) -> &mut StepEntry {
        if let Some(idx) = self.steps.iter().position(|s| s.id == Some(step)) {
            return &mut self.steps[idx];
        }
        let entry = StepEntry::pending(step, default_step_title(step));
        if step == StepId::CheckProcesses
            && let Some(idx) = self
                .steps
                .iter()
                .position(|s| s.id == Some(StepId::CreateBackup))
        {
            self.steps.insert(idx, entry);
            return &mut self.steps[idx];
        }
        self.steps.push(entry);
        let last = self.steps.len() - 1;
        &mut self.steps[last]
    }
}

pub fn format_size_mb(bytes: u64) -> String {
    if bytes == 0 {
        return "0 MB".to_string();
    }
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb < 1.0 {
        format!("{mb:.1} MB")
    } else {
        format!("{mb:.0} MB")
    }
}

pub fn format_speed_mbps(bps: u64) -> String {
    let mbps = bps as f64 / (1024.0 * 1024.0);
    format!("{mbps:.1} MB/s")
}

pub fn format_elapsed_ms(ms: u64) -> String {
    let secs = ms as f64 / 1000.0;
    format!("{secs:.1} s")
}

pub fn format_backup_date(rfc3339: &str) -> String {
    let offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let now_local = OffsetDateTime::now_utc().to_offset(offset);
    format_backup_date_with_now(rfc3339, now_local, offset)
}

fn format_backup_date_with_now(
    rfc3339: &str,
    now_local: OffsetDateTime,
    offset: UtcOffset,
) -> String {
    let Ok(dt) = OffsetDateTime::parse(rfc3339, &Rfc3339) else {
        return rfc3339.to_string();
    };
    let dt_local = dt.to_offset(offset);
    let today = now_local.date();
    let date = dt_local.date();

    if date == today {
        format!("Today, {:02}:{:02}", dt_local.hour(), dt_local.minute())
    } else if Some(date) == today.previous_day() {
        format!("Yesterday, {:02}:{:02}", dt_local.hour(), dt_local.minute())
    } else {
        let month = MONTHS[month_index(dt_local.month())];
        format!("{:02} {} {}", dt_local.day(), month, dt_local.year())
    }
}

fn month_index(month: Month) -> usize {
    match month {
        Month::January => 0,
        Month::February => 1,
        Month::March => 2,
        Month::April => 3,
        Month::May => 4,
        Month::June => 5,
        Month::July => 6,
        Month::August => 7,
        Month::September => 8,
        Month::October => 9,
        Month::November => 10,
        Month::December => 11,
    }
}

fn default_step_title(step: StepId) -> &'static str {
    match step {
        StepId::Check => "Checking latest version",
        StepId::Download => "Downloading official package",
        StepId::VerifyAndExtract => "Verifying integrity and extracting",
        StepId::CheckProcesses => "Checking running processes",
        StepId::CreateBackup => "Creating pre-update backup",
        StepId::InstallAndVerify => "Installing and verifying files",
        StepId::ValidateBackup => "Validating selected backup",
        StepId::RestoreBackup => "Restoring version",
    }
}

fn map_step_status(status: StepStatus) -> StepState {
    match status {
        StepStatus::Pending => StepState::Pending,
        StepStatus::Running => StepState::Running,
        StepStatus::Completed => StepState::Completed,
        StepStatus::Warning => StepState::Warning,
        StepStatus::Failed => StepState::Failed,
    }
}

fn is_restore_op(op: &Option<OperationKind>) -> bool {
    matches!(
        op,
        Some(OperationKind::RestoreLatest | OperationKind::RestoreById(_))
    )
}

fn is_unknown_version(ver: &str) -> bool {
    ver.is_empty() || ver == "0.0.0"
}

fn update_label(installed: &str, latest: &str) -> String {
    let verb = if is_unknown_version(installed) { "Install" } else { "Update to" };
    format!("{verb} v{latest}")
}

fn format_version_label(ver: &str) -> String {
    if is_unknown_version(ver) {
        "—".to_string()
    } else {
        format!("v{ver}")
    }
}

fn build_release_summary(state: &ControllerState) -> ReleaseSummaryData {
    let Some(rel) = &state.cached_release else {
        return ReleaseSummaryData::default();
    };
    let unknown_version = is_unknown_version(&state.installed_version);
    let backup_sentence =
        if unknown_version {
            "If the folder already contains files, a compressed backup will be saved automatically before replacing them.".to_string()
        } else {
            format!(
                "A compressed backup of v{} will be saved automatically before replacing the binaries.",
                state.installed_version
            )
        };
    let preserve_sentence = if state.labels.preserve.is_empty() {
        "The entire folder contents will be replaced.".to_string()
    } else {
        format!("Will not be modified: {}.", state.labels.preserve.join(", "))
    };
    let sha_part = if rel.sha256_digest.is_some() {
        "SHA-256"
    } else {
        "No SHA-256 digest"
    };
    let verification = if state.labels.verify_unchanged.is_empty() {
        sha_part.to_string()
    } else {
        format!(
            "{sha_part} + checks {}",
            state.labels.verify_unchanged.join(", ")
        )
    };

    ReleaseSummaryData {
        title: SharedString::from(format!(
            "{} v{} is ready to install",
            state.labels.name, rel.version
        )),
        description: SharedString::from(format!("{backup_sentence} {preserve_sentence}")),
        package_value: SharedString::from(format!(
            "{} · {}",
            rel.asset_name,
            format_size_mb(rel.asset_size_bytes)
        )),
        verification_value: SharedString::from(verification),
        backup_value: SharedString::from(if unknown_version {
            "Saved if the folder has files"
        } else {
            "Will be added to Saved backups"
        }),
        source_value: SharedString::from(if state.labels.repo.is_empty() {
            "—".to_string()
        } else {
            format!("github.com/{}", state.labels.repo)
        }),
    }
}

fn build_backup_items(backups: &BackupsState) -> Vec<BackupItemData> {
    backups
        .items
        .iter()
        .map(|b| {
            let reason_text = match (&b.reason, &b.target_version) {
                (BackupReason::PreUpdate, Some(target)) => {
                    format!("Before updating to v{target}")
                }
                (BackupReason::PreUpdate, None) => "Before updating".to_string(),
                (BackupReason::PreRestore, Some(target)) => {
                    format!("Before restoring v{target}")
                }
                (BackupReason::PreRestore, None) => "Before restoring".to_string(),
            };
            BackupItemData {
                id: SharedString::from(&b.id),
                version: SharedString::from(format!("v{}", b.version)),
                date_text: SharedString::from(format_backup_date(&b.saved_at)),
                reason_text: SharedString::from(reason_text),
                size_text: SharedString::from(format_size_mb(b.size_bytes)),
                is_latest: b.is_latest,
                is_pinned: b.pinned,
            }
        })
        .collect()
}

fn quick_restore_label(backups: &BackupsState) -> String {
    if let Some(latest) = backups.items.iter().find(|b| b.is_latest) {
        format!("Roll back to v{}", latest.version)
    } else if let Some(first) = backups.items.first() {
        format!("Roll back to v{}", first.version)
    } else {
        "No backups".to_string()
    }
}

pub(crate) fn apply_state_to_ui(
    ui: &MainWindow,
    entry: &AppEntry,
    steps_model: &Rc<VecModel<StepItemData>>,
    other_busy: bool,
) {
    ui.set_has_apps(true);
    let state = &entry.state;
    ui.set_app_id(SharedString::from(&entry.id));
    ui.set_app_manageable(entry.config.is_some());
    ui.set_app_busy(state.busy);
    ui.set_app_name(SharedString::from(&state.labels.name));
    let has_preserve = !state.labels.preserve.is_empty();
    ui.set_has_preserve(has_preserve);
    ui.set_protected_text(SharedString::from(if has_preserve {
        state.labels.preserve.join(", ")
    } else {
        "Nothing protected".to_string()
    }));
    ui.set_app_initials(SharedString::from(app_initials(&state.labels.name)));
    if let Some(icon) = &entry.icon {
        ui.set_app_icon(icon.clone());
        ui.set_has_app_icon(true);
    } else {
        ui.set_app_icon(slint::Image::default());
        ui.set_has_app_icon(false);
    }

    ui.set_installed_version(SharedString::from(format_version_label(
        &state.installed_version,
    )));

    let (latest_text, latest_tone) = match &state.cached_release {
        Some(rel) if state.update_available => (
            format!("v{}", rel.version),
            LatestVersionTone::Available,
        ),
        Some(rel) => (format!("v{}", rel.version), LatestVersionTone::UpToDate),
        None => ("—".to_string(), LatestVersionTone::Neutral),
    };
    ui.set_latest_version(SharedString::from(latest_text));
    ui.set_latest_version_tone(latest_tone);

    if ui.get_active_tab() != state.active_tab {
        ui.set_active_tab(state.active_tab);
    }
    ui.set_view_mode(state.view_mode);

    let (pill_kind, pill_text) = match state.phase {
        AppPhase::Checking => (PillKind::Info, "Checking…".to_string()),
        AppPhase::Available => {
            let label = state
                .cached_release
                .as_ref()
                .map(|r| format!("v{} available", r.version))
                .unwrap_or_else(|| "Update available".to_string());
            (PillKind::Info, label)
        }
        AppPhase::UpToDate => (PillKind::Ok, "Up to date".to_string()),
        AppPhase::RunningCancelable => {
            let label = if is_restore_op(&state.active_operation) {
                "Restoring…"
            } else {
                "Updating…"
            };
            (PillKind::Info, label.to_string())
        }
        AppPhase::WaitingProcesses => (PillKind::Warn, "Action required".to_string()),
        AppPhase::CriticalInstalling => {
            if state.close_warn_active {
                (PillKind::Warn, "Installation in progress…".to_string())
            } else if is_restore_op(&state.active_operation) {
                (PillKind::Info, "Restoring…".to_string())
            } else {
                (PillKind::Info, "Updating…".to_string())
            }
        }
        AppPhase::Error => {
            let label = if is_restore_op(&state.last_failed_operation) {
                "Restore failed"
            } else {
                "Update failed"
            };
            (PillKind::Err, label.to_string())
        }
    };
    ui.set_pill_kind(pill_kind);
    ui.set_pill_text(SharedString::from(pill_text));

    ui.set_release_summary(build_release_summary(state));
    sync_steps_model(steps_model, &state.steps);

    let proc_items: Vec<ProcessItemData> = state
        .processes
        .iter()
        .map(|p| ProcessItemData {
            name: SharedString::from(&p.name),
            pid: p.pid as i32,
        })
        .collect();
    ui.set_processes(ModelRc::from(Rc::new(VecModel::from(proc_items))));

    let backup_items = build_backup_items(&state.backups);
    ui.set_backups(ModelRc::from(Rc::new(VecModel::from(backup_items))));
    ui.set_backups_total_size_text(SharedString::from(format_size_mb(
        state.backups.total_size_bytes,
    )));
    ui.set_backups_max_unpinned(state.backups.max_unpinned as i32);

    let backups_enabled = !other_busy
        && !state.fatal_startup_error
        && matches!(
            state.phase,
            AppPhase::Available | AppPhase::UpToDate | AppPhase::Error
        );
    ui.set_backups_actions_enabled(backups_enabled);

    let has_backups = !state.backups.items.is_empty();
    ui.set_quick_restore_text(SharedString::from(quick_restore_label(&state.backups)));
    ui.set_quick_restore_enabled(backups_enabled && has_backups);

    let (sec_text, sec_enabled) = match state.phase {
        AppPhase::Available | AppPhase::UpToDate => ("Force reinstall", !other_busy),
        AppPhase::Error => ("Check", !other_busy && !state.fatal_startup_error),
        _ => ("Force reinstall", false),
    };
    ui.set_secondary_text(SharedString::from(sec_text));
    ui.set_secondary_enabled(sec_enabled);

    let (pri_text, pri_enabled) = match state.phase {
        AppPhase::Checking => ("Checking…".to_string(), false),
        AppPhase::Available => {
            let label = state
                .cached_release
                .as_ref()
                .map(|r| update_label(&state.installed_version, &r.version))
                .unwrap_or_else(|| "Update".to_string());
            (label, !other_busy)
        }
        AppPhase::UpToDate => ("Check again".to_string(), !other_busy),
        AppPhase::RunningCancelable => ("Cancel".to_string(), true),
        AppPhase::WaitingProcesses => ("Waiting…".to_string(), false),
        AppPhase::CriticalInstalling => {
            let label = if is_restore_op(&state.active_operation) {
                "Restoring…"
            } else {
                "Installing…"
            };
            (label.to_string(), false)
        }
        AppPhase::Error => ("Retry".to_string(), !other_busy && !state.fatal_startup_error),
    };
    ui.set_primary_text(SharedString::from(pri_text));
    ui.set_primary_enabled(pri_enabled);
}

pub(crate) fn apply_empty_apps_to_ui(ui: &MainWindow) {
    ui.set_has_apps(false);
    ui.set_app_id(SharedString::default());
    ui.set_app_manageable(false);
    ui.set_app_busy(false);
    ui.set_manage_error(SharedString::default());
    ui.set_app_name(SharedString::from("No apps"));
    ui.set_has_preserve(false);
    ui.set_protected_text(SharedString::from("Nothing protected"));
    ui.set_app_icon(slint::Image::default());
    ui.set_has_app_icon(false);
    ui.set_app_initials(SharedString::default());
    ui.set_installed_version(SharedString::from("—"));
    ui.set_latest_version(SharedString::from("—"));
    ui.set_latest_version_tone(LatestVersionTone::Neutral);
    ui.set_backups_actions_enabled(false);
    ui.set_quick_restore_text(SharedString::from("No backups"));
    ui.set_quick_restore_enabled(false);
    ui.set_secondary_text(SharedString::from("Force reinstall"));
    ui.set_secondary_enabled(false);
    ui.set_primary_text(SharedString::from("Check again"));
    ui.set_primary_enabled(false);
}

fn sync_steps_model(model: &VecModel<StepItemData>, steps: &[StepEntry]) {
    while model.row_count() > steps.len() {
        model.remove(model.row_count() - 1);
    }
    for (i, step) in steps.iter().enumerate() {
        let item = step.to_slint();
        if i < model.row_count() {
            model.set_row_data(i, item);
        } else {
            model.push(item);
        }
    }
}

struct ProcessSlotGuard {
    slot: Arc<Mutex<Option<mpsc::Sender<ProcessDecision>>>>,
}

impl Drop for ProcessSlotGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            *guard = None;
        }
    }
}

enum WorkerEnvelope {
    Event {
        app_id: String,
        event: UiEvent,
    },
    SyntheticError {
        app_id: String,
        error: CoreError,
        switch_to_update_tab: bool,
    },
}

impl WorkerEnvelope {
    fn app_id(&self) -> &str {
        match self {
            Self::Event { app_id, .. } | Self::SyntheticError { app_id, .. } => app_id,
        }
    }
}

pub struct AppEntry {
    pub(crate) id: String,
    pub(crate) config: Option<AppConfig>,
    pub(crate) state: ControllerState,
    pub(crate) icon: Option<slint::Image>,
}

pub(crate) fn load_app_icon(config: &AppConfig) -> Option<slint::Image> {
    #[cfg(windows)]
    {
        load_exe_icon(&config.profile.icon_exe_path(&config.root)?, 72)
    }
    #[cfg(not(windows))]
    {
        let _ = config;
        None
    }
}

#[cfg(windows)]
pub(crate) fn load_exe_icon(exe_path: &std::path::Path, size: u32) -> Option<slint::Image> {
    let (w, h, rgba) = craft_updater::platform::windows::extract_exe_icon(exe_path, size)?;
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&rgba, w, h);
    Some(slint::Image::from_rgba8(buffer))
}

pub(crate) struct Registry {
    apps: Vec<AppEntry>,
    active: usize,
}

impl Registry {
    fn from_apps(apps: Vec<(String, Result<AppConfig, CoreError>)>) -> Self {
        let entries = apps
            .into_iter()
            .map(|(id, res)| match res {
                Ok(config) => {
                    let labels = AppLabels::from_profile(&config.profile);
                    let icon = load_app_icon(&config);
                    let state = ControllerState::new(labels);
                    AppEntry {
                        id,
                        config: Some(config),
                        state,
                        icon,
                    }
                }
                Err(error) => {
                    let mut state = ControllerState::new(AppLabels {
                        name: id.clone(),
                        ..Default::default()
                    });
                    state.apply_startup_error(error);
                    AppEntry {
                        id,
                        config: None,
                        state,
                        icon: None,
                    }
                }
            })
            .collect();
        Self {
            apps: entries,
            active: 0,
        }
    }

    pub(crate) fn active_entry(&self) -> Option<&AppEntry> {
        self.apps.get(self.active)
    }

    fn active_entry_mut(&mut self) -> Option<&mut AppEntry> {
        self.apps.get_mut(self.active)
    }

    fn is_active_app(&self, app_id: &str) -> bool {
        self.active_entry().is_some_and(|e| e.id == app_id)
    }

    pub(crate) fn select(&mut self, id: &str, current_tab: AppTab) -> bool {
        let Some(idx) = self.apps.iter().position(|e| e.id == id) else {
            return false;
        };
        if let Some(outgoing) = self.apps.get_mut(self.active) {
            outgoing.state.active_tab = current_tab;
        }
        if idx == self.active {
            return false;
        }
        self.active = idx;
        true
    }

    pub(crate) fn add(&mut self, entry: AppEntry) {
        self.apps.push(entry);
    }

    pub(crate) fn replace(&mut self, entry: AppEntry) -> bool {
        let Some(slot) = self.apps.iter_mut().find(|e| e.id == entry.id) else {
            return false;
        };
        *slot = entry;
        true
    }

    pub(crate) fn is_busy(&self, id: &str) -> bool {
        self.apps.iter().any(|e| e.id == id && e.state.busy)
    }

    pub(crate) fn remove(&mut self, id: &str) -> bool {
        let Some(idx) = self.apps.iter().position(|e| e.id == id) else {
            return false;
        };
        self.apps.remove(idx);
        if self.apps.is_empty() {
            self.active = 0;
        } else if idx < self.active {
            self.active -= 1;
        } else if self.active >= self.apps.len() {
            self.active = self.apps.len() - 1;
        }
        true
    }

    pub(crate) fn any_busy(&self) -> bool {
        self.apps.iter().any(|e| e.state.busy)
    }

    pub(crate) fn other_busy(&self) -> bool {
        self.apps
            .iter()
            .enumerate()
            .any(|(i, e)| i != self.active && e.state.busy)
    }

    fn apply(&mut self, envelope: WorkerEnvelope) {
        let Some(entry) = self.apps.iter_mut().find(|e| e.id == envelope.app_id()) else {
            return;
        };
        let reload_icon = matches!(
            &envelope,
            WorkerEnvelope::Event {
                event: UiEvent::OperationFinished { operation, .. },
                ..
            } if *operation != OperationKind::Check
        );
        match envelope {
            WorkerEnvelope::Event { event, .. } => entry.state.apply_event(event),
            WorkerEnvelope::SyntheticError {
                error,
                switch_to_update_tab,
                ..
            } => entry.state.apply_synthetic_error(error, switch_to_update_tab),
        }
        if reload_icon && let Some(config) = &entry.config {
            entry.icon = load_app_icon(config);
        }
    }

    /// Aplica los sobres pendientes; `true` si hay que repintar la app activa.
    fn apply_all(
        &mut self,
        current_tab: AppTab,
        envelopes: impl Iterator<Item = WorkerEnvelope>,
    ) -> bool {
        if let Some(active) = self.active_entry_mut() {
            active.state.active_tab = current_tab;
        }
        let had_any_busy = self.any_busy();
        let mut active_updated = false;
        for env in envelopes {
            active_updated |= self.is_active_app(env.app_id());
            self.apply(env);
        }
        active_updated || had_any_busy != self.any_busy()
    }

    fn startup_checks(&self) -> Vec<WorkerCommand> {
        self.apps
            .iter()
            .filter_map(|entry| {
                entry.config.as_ref().map(|config| WorkerCommand::Check {
                    config: config.clone(),
                })
            })
            .collect()
    }
}

pub(crate) struct UiContext {
    pub(crate) ui_weak: Weak<MainWindow>,
    pub(crate) registry: Rc<RefCell<Registry>>,
    pub(crate) steps_model: Rc<VecModel<StepItemData>>,
    ui_rx: mpsc::Receiver<WorkerEnvelope>,
    pub(crate) globals: Globals,
    pub(crate) form: FormState,
    pub(crate) cmd_tx: mpsc::Sender<WorkerCommand>,
}

pub(crate) fn sync_app_strip(ui: &MainWindow, reg: &Registry) {
    let items: Vec<AppStripItem> = reg
        .apps
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            let indicator = if entry.state.phase == AppPhase::Error {
                AppIndicator::Error
            } else if entry.state.update_available {
                AppIndicator::Available
            } else {
                AppIndicator::None
            };
            let (icon, has_icon) = match &entry.icon {
                Some(img) => (img.clone(), true),
                None => (slint::Image::default(), false),
            };
            AppStripItem {
                id: SharedString::from(&entry.id),
                initials: SharedString::from(app_initials(&entry.state.labels.name)),
                icon,
                has_icon,
                indicator,
                active: i == reg.active,
            }
        })
        .collect();
    ui.set_app_strip_items(ModelRc::from(Rc::new(VecModel::from(items))));
}

thread_local! {
    pub(crate) static UI_CTX: RefCell<Option<UiContext>> = const { RefCell::new(None) };
}

fn send_envelope(ui_tx: &mpsc::Sender<WorkerEnvelope>, envelope: WorkerEnvelope) {
    if ui_tx.send(envelope).is_err() {
        return;
    }
    let _ = slint::invoke_from_event_loop(|| {
        UI_CTX.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(ctx) = borrow.as_mut() else {
                return;
            };
            let Some(ui) = ctx.ui_weak.upgrade() else {
                return;
            };
            let mut reg = ctx.registry.borrow_mut();
            let repaint = reg.apply_all(ui.get_active_tab(), ctx.ui_rx.try_iter());
            if repaint
                && let Some(active) = reg.active_entry()
            {
                apply_state_to_ui(&ui, active, &ctx.steps_model, reg.other_busy());
            }
            sync_app_strip(&ui, &reg);
        });
    });
}

fn send_backup_result(
    ui_tx: &mpsc::Sender<WorkerEnvelope>,
    app_id: String,
    res: Result<BackupsState, CoreError>,
) {
    let envelope = match res {
        Ok(backups) => WorkerEnvelope::Event {
            app_id,
            event: UiEvent::BackupsUpdated { backups },
        },
        Err(error) => WorkerEnvelope::SyntheticError {
            app_id,
            error,
            switch_to_update_tab: true,
        },
    };
    send_envelope(ui_tx, envelope);
}

fn spawn_worker(
    rx: mpsc::Receiver<WorkerCommand>,
    ui_tx: mpsc::Sender<WorkerEnvelope>,
    cancel_flag: Arc<AtomicBool>,
    in_critical_phase: Arc<AtomicBool>,
    process_decision_slot: Arc<Mutex<Option<mpsc::Sender<ProcessDecision>>>>,
) {
    std::thread::spawn(move || {
        let platform = WindowsPlatform;

        while let Ok(cmd) = rx.recv() {
            cancel_flag.store(false, Ordering::SeqCst);

            match cmd {
                WorkerCommand::Check { config } => {
                    let github = GitHubClient::new(
                        config.profile.source.clone(),
                        config.github_token.clone(),
                    );
                    run_pipeline_guarded(
                        &config.profile.id,
                        &in_critical_phase,
                        &ui_tx,
                        |emit| pipeline::run_check(&config, &github, &platform, emit).map(|_| ()),
                    );
                }
                WorkerCommand::Update {
                    config,
                    force,
                    cached_release,
                } => {
                    let github = GitHubClient::new(
                        config.profile.source.clone(),
                        config.github_token.clone(),
                    );
                    run_pipeline_guarded(
                        &config.profile.id,
                        &in_critical_phase,
                        &ui_tx,
                        |emit| {
                            pipeline::run_update(
                                &config,
                                &github,
                                &platform,
                                force,
                                cached_release,
                                &cancel_flag,
                                emit,
                                &mut |_processes| {
                                    wait_for_process_decision(&process_decision_slot)
                                },
                            )
                        },
                    );
                }
                WorkerCommand::Restore { config, target_id } => {
                    run_pipeline_guarded(
                        &config.profile.id,
                        &in_critical_phase,
                        &ui_tx,
                        |emit| {
                            pipeline::run_restore(
                                &config,
                                &platform,
                                target_id.as_deref(),
                                &cancel_flag,
                                emit,
                                &mut |_processes| {
                                    wait_for_process_decision(&process_decision_slot)
                                },
                            )
                        },
                    );
                }
                WorkerCommand::TogglePin { config, id } => {
                    let app_id = config.profile.id.clone();
                    let res = BackupStore::load_or_init(
                        &config.root,
                        &config.profile.id,
                        config.profile.backups.keep,
                    )
                    .and_then(|mut store| store.toggle_pin(&id));
                    send_backup_result(&ui_tx, app_id, res);
                }
                WorkerCommand::DeleteBackup { config, id } => {
                    let app_id = config.profile.id.clone();
                    let res = BackupStore::load_or_init(
                        &config.root,
                        &config.profile.id,
                        config.profile.backups.keep,
                    )
                    .and_then(|mut store| store.delete_snapshot(&id));
                    send_backup_result(&ui_tx, app_id, res);
                }
            }
        }
    });
}

fn wait_for_process_decision(
    slot: &Arc<Mutex<Option<mpsc::Sender<ProcessDecision>>>>,
) -> ProcessDecision {
    let (tx, rx) = mpsc::channel::<ProcessDecision>();
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(tx);
    }
    let _guard = ProcessSlotGuard {
        slot: Arc::clone(slot),
    };
    rx.recv().unwrap_or(ProcessDecision::Cancel)
}

fn run_pipeline_guarded<F>(
    app_id: &str,
    in_critical_phase: &Arc<AtomicBool>,
    ui_tx: &mpsc::Sender<WorkerEnvelope>,
    op: F,
) where
    F: FnOnce(&mut dyn FnMut(UiEvent)) -> Result<(), CoreError>,
{
    let mut terminal_emitted = false;
    let mut emit = |ev: UiEvent| {
        match &ev {
            UiEvent::CriticalPhaseEntered => {
                in_critical_phase.store(true, Ordering::SeqCst);
            }
            UiEvent::CriticalPhaseExited => {
                in_critical_phase.store(false, Ordering::SeqCst);
            }
            UiEvent::StepFailed { .. } | UiEvent::OperationCancelled { .. } => {
                terminal_emitted = true;
            }
            _ => {}
        }
        send_envelope(
            ui_tx,
            WorkerEnvelope::Event {
                app_id: app_id.to_string(),
                event: ev,
            },
        );
    };

    let res = op(&mut emit);
    in_critical_phase.store(false, Ordering::SeqCst);

    if let Err(err) = res
        && !terminal_emitted
        && !err.cancelled
    {
        send_envelope(
            ui_tx,
            WorkerEnvelope::SyntheticError {
                app_id: app_id.to_string(),
                error: err,
                switch_to_update_tab: false,
            },
        );
    }
}

fn dispatch_active_command(
    registry: &Rc<RefCell<Registry>>,
    cmd_tx: &mpsc::Sender<WorkerCommand>,
    build_cmd: impl FnOnce(AppConfig, &ControllerState) -> Option<WorkerCommand>,
) {
    let mut reg = registry.borrow_mut();
    if reg.any_busy() {
        return;
    }
    let Some(entry) = reg.active_entry_mut() else {
        return;
    };
    let Some(config) = entry.config.clone() else {
        return;
    };
    let st = &mut entry.state;
    if st.busy || st.fatal_startup_error {
        return;
    }
    let Some(cmd) = build_cmd(config, st) else {
        return;
    };
    st.busy = true;
    let _ = cmd_tx.send(cmd);
}

fn token_status(globals: &Globals) -> (bool, &'static str) {
    match globals.token_source {
        TokenSource::None => (false, "Not set"),
        TokenSource::Environment => (true, "From env"),
        TokenSource::ConfigFile => (true, "Saved"),
    }
}

fn apply_token_status_to_ui(ui: &MainWindow, globals: &Globals) {
    let (configured, status) = token_status(globals);
    ui.set_token_configured(configured);
    ui.set_token_status_text(SharedString::from(status));
}

fn open_token_dialog() {
    UI_CTX.with(|cell| {
        let borrow = cell.borrow();
        let Some(ctx) = borrow.as_ref() else {
            return;
        };
        let Some(ui) = ctx.ui_weak.upgrade() else {
            return;
        };
        ui.set_token_input(SharedString::default());
        ui.set_token_error(SharedString::default());
        ui.set_token_env_override(ctx.globals.token_source == TokenSource::Environment);
        ui.set_token_file_saved(ctx.globals.token_saved_in_file);
        ui.set_token_dialog_open(true);
    });
}

fn close_token_dialog() {
    UI_CTX.with(|cell| {
        let borrow = cell.borrow();
        let Some(ctx) = borrow.as_ref() else {
            return;
        };
        let Some(ui) = ctx.ui_weak.upgrade() else {
            return;
        };
        ui.set_token_dialog_open(false);
        ui.set_token_input(SharedString::default());
        ui.set_token_error(SharedString::default());
    });
}

fn save_github_token(token: SharedString) {
    UI_CTX.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ctx) = borrow.as_mut() else {
            return;
        };
        let Some(ui) = ctx.ui_weak.upgrade() else {
            return;
        };
        if let Err(err) = ctx.globals.save_token(Some(token.as_str())) {
            ui.set_token_error(SharedString::from(err.user_message));
            return;
        }
        ui.set_token_dialog_open(false);
        ui.set_token_input(SharedString::default());
        ui.set_token_error(SharedString::default());
        apply_token_status_to_ui(&ui, &ctx.globals);
        recheck_apps_with_current_token(ctx, &ui);
    });
}

fn clear_github_token() {
    UI_CTX.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ctx) = borrow.as_mut() else {
            return;
        };
        let Some(ui) = ctx.ui_weak.upgrade() else {
            return;
        };
        if let Err(err) = ctx.globals.save_token(None) {
            ui.set_token_error(SharedString::from(err.user_message));
            return;
        }
        ui.set_token_dialog_open(false);
        ui.set_token_input(SharedString::default());
        ui.set_token_error(SharedString::default());
        apply_token_status_to_ui(&ui, &ctx.globals);
        recheck_apps_with_current_token(ctx, &ui);
    });
}

/// Propaga el token vigente a todas las apps registradas y repite las comprobaciones ociosas.
fn recheck_apps_with_current_token(ctx: &UiContext, ui: &MainWindow) {
    let token = ctx.globals.github_token.clone();
    let registry = Rc::clone(&ctx.registry);
    let steps_model = Rc::clone(&ctx.steps_model);
    let mut commands = Vec::new();
    {
        let mut reg = registry.borrow_mut();
        for entry in reg.apps.iter_mut() {
            let Some(config) = entry.config.as_mut() else {
                continue;
            };
            config.github_token = token.clone();
            if entry.state.busy || entry.state.fatal_startup_error {
                continue;
            }
            entry.state.busy = true;
            commands.push(WorkerCommand::Check {
                config: config.clone(),
            });
        }
        let other_busy = reg.other_busy();
        if let Some(active) = reg.active_entry() {
            apply_state_to_ui(ui, active, &steps_model, other_busy);
        }
        sync_app_strip(ui, &reg);
    }
    for cmd in commands {
        let _ = ctx.cmd_tx.send(cmd);
    }
}

pub fn start(
    ui: &MainWindow,
    globals: Globals,
    apps: Vec<(String, Result<AppConfig, CoreError>)>,
) {
    let registry = Rc::new(RefCell::new(Registry::from_apps(apps)));
    let steps_model = Rc::new(VecModel::<StepItemData>::default());
    ui.set_steps(ModelRc::from(Rc::clone(&steps_model) as Rc<dyn Model<Data = StepItemData>>));
    apply_token_status_to_ui(ui, &globals);

    {
        let reg = registry.borrow();
        if let Some(active) = reg.active_entry() {
            apply_state_to_ui(ui, active, &steps_model, reg.other_busy());
        } else {
            apply_empty_apps_to_ui(ui);
        }
        sync_app_strip(ui, &reg);
    }

    let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCommand>();
    let (ui_tx, ui_rx) = mpsc::channel::<WorkerEnvelope>();
    UI_CTX.with(|cell| {
        *cell.borrow_mut() = Some(UiContext {
            ui_weak: ui.as_weak(),
            registry: Rc::clone(&registry),
            steps_model: Rc::clone(&steps_model),
            ui_rx,
            globals,
            form: FormState::default(),
            cmd_tx: cmd_tx.clone(),
        });
    });

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let in_critical_phase = Arc::new(AtomicBool::new(false));
    let process_decision_slot: Arc<Mutex<Option<mpsc::Sender<ProcessDecision>>>> =
        Arc::new(Mutex::new(None));

    spawn_worker(
        cmd_rx,
        ui_tx,
        Arc::clone(&cancel_flag),
        Arc::clone(&in_critical_phase),
        Arc::clone(&process_decision_slot),
    );

    // Dispara Check inicial en segundo plano para cada app con config, en orden
    for cmd in registry.borrow().startup_checks() {
        let _ = cmd_tx.send(cmd);
    }

    // 1. primary-action
    {
        let registry = Rc::clone(&registry);
        let cmd_tx = cmd_tx.clone();
        let cancel_flag = Arc::clone(&cancel_flag);
        ui.on_primary_action(move || {
            let mut reg = registry.borrow_mut();
            let other_busy = reg.other_busy();
            let Some(entry) = reg.active_entry_mut() else {
                return;
            };
            let Some(config) = entry.config.clone() else {
                return;
            };
            let st = &mut entry.state;
            if st.fatal_startup_error {
                return;
            }
            if st.phase == AppPhase::RunningCancelable {
                cancel_flag.store(true, Ordering::SeqCst);
                return;
            }
            if st.busy || other_busy {
                return;
            }
            let cmd = match st.phase {
                AppPhase::Available => WorkerCommand::Update {
                    config,
                    force: false,
                    cached_release: st.cached_release.clone(),
                },
                AppPhase::UpToDate => WorkerCommand::Check { config },
                AppPhase::Error => match st.last_failed_operation.clone() {
                    Some(OperationKind::Update) => WorkerCommand::Update {
                        config,
                        force: false,
                        cached_release: st.cached_release.clone(),
                    },
                    Some(OperationKind::ForceReinstall) => WorkerCommand::Update {
                        config,
                        force: true,
                        cached_release: st.cached_release.clone(),
                    },
                    Some(OperationKind::RestoreLatest) => WorkerCommand::Restore {
                        config,
                        target_id: None,
                    },
                    Some(OperationKind::RestoreById(id)) => WorkerCommand::Restore {
                        config,
                        target_id: Some(id),
                    },
                    Some(OperationKind::Check) | None => WorkerCommand::Check { config },
                },
                _ => return,
            };
            st.busy = true;
            let _ = cmd_tx.send(cmd);
        });
    }

    // 2. secondary-action
    {
        let registry = Rc::clone(&registry);
        let cmd_tx = cmd_tx.clone();
        ui.on_secondary_action(move || {
            dispatch_active_command(&registry, &cmd_tx, |config, st| match st.phase {
                AppPhase::Available | AppPhase::UpToDate => Some(WorkerCommand::Update {
                    config,
                    force: true,
                    cached_release: st.cached_release.clone(),
                }),
                AppPhase::Error => Some(WorkerCommand::Check { config }),
                _ => None,
            });
        });
    }

    // 3. quick-restore-action
    {
        let registry = Rc::clone(&registry);
        let cmd_tx = cmd_tx.clone();
        ui.on_quick_restore_action(move || {
            dispatch_active_command(&registry, &cmd_tx, |config, st| {
                (!st.backups.items.is_empty()).then_some(WorkerCommand::Restore {
                    config,
                    target_id: None,
                })
            });
        });
    }

    // 4. close-processes-and-continue
    {
        let slot = Arc::clone(&process_decision_slot);
        ui.on_close_processes_and_continue(move || {
            if let Ok(mut guard) = slot.lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(ProcessDecision::CloseAndContinue);
            }
        });
    }

    // 5. cancel-processes-action
    {
        let slot = Arc::clone(&process_decision_slot);
        ui.on_cancel_processes_action(move || {
            if let Ok(mut guard) = slot.lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(ProcessDecision::Cancel);
            }
        });
    }

    // 6. restore-backup
    {
        let registry = Rc::clone(&registry);
        let cmd_tx = cmd_tx.clone();
        ui.on_restore_backup(move |id| {
            dispatch_active_command(&registry, &cmd_tx, |config, _| {
                Some(WorkerCommand::Restore {
                    config,
                    target_id: Some(id.to_string()),
                })
            });
        });
    }

    // 7. toggle-pin-backup
    {
        let registry = Rc::clone(&registry);
        let cmd_tx = cmd_tx.clone();
        ui.on_toggle_pin_backup(move |id| {
            dispatch_active_command(&registry, &cmd_tx, |config, _| {
                Some(WorkerCommand::TogglePin {
                    config,
                    id: id.to_string(),
                })
            });
        });
    }

    // 8. delete-backup
    {
        let registry = Rc::clone(&registry);
        let cmd_tx = cmd_tx.clone();
        ui.on_delete_backup(move |id| {
            dispatch_active_command(&registry, &cmd_tx, |config, _| {
                Some(WorkerCommand::DeleteBackup {
                    config,
                    id: id.to_string(),
                })
            });
        });
    }

    // 9. select-app
    {
        let ui_weak = ui.as_weak();
        let registry = Rc::clone(&registry);
        let steps_model = Rc::clone(&steps_model);
        ui.on_select_app(move |id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut reg = registry.borrow_mut();
            let current_tab = ui.get_active_tab();
            if !reg.select(id.as_str(), current_tab) {
                return;
            }
            form::close();
            ui.set_manage_error(SharedString::default());
            let other_busy = reg.other_busy();
            if let Some(active) = reg.active_entry() {
                apply_state_to_ui(&ui, active, &steps_model, other_busy);
            }
            sync_app_strip(&ui, &reg);
        });
    }

    // 10. add-app, edit-app, export-app, remove-app
    form::wire(ui);
    ui.on_add_app(form::open_add);
    ui.on_edit_app(form::open_edit);
    ui.on_export_app(form::export_active);
    ui.on_remove_app(form::remove_active);

    // 11. GitHub token
    ui.on_open_token_dialog(open_token_dialog);
    ui.on_close_token_dialog(close_token_dialog);
    ui.on_save_token(save_github_token);
    ui.on_clear_token(clear_github_token);

    // Protección de cierre de ventana
    {
        let ui_weak = ui.as_weak();
        let registry = Rc::clone(&registry);
        let steps_model = Rc::clone(&steps_model);
        let in_critical = Arc::clone(&in_critical_phase);
        let cancel_flag = Arc::clone(&cancel_flag);
        let slot = Arc::clone(&process_decision_slot);
        ui.window().on_close_requested(move || {
            if in_critical.load(Ordering::SeqCst) {
                if let Some(ui) = ui_weak.upgrade() {
                    form::close();
                    let mut reg = registry.borrow_mut();
                    let current_tab = ui.get_active_tab();
                    let crit_id = reg
                        .apps
                        .iter()
                        .find(|e| {
                            e.state.phase == AppPhase::CriticalInstalling && e.config.is_some()
                        })
                        .map(|e| e.id.clone());
                    if let Some(id) = crit_id {
                        reg.select(&id, current_tab);
                        if let Some(entry) = reg.active_entry_mut() {
                            entry.state.close_warn_active = true;
                        }
                        let other_busy = reg.other_busy();
                        if let Some(entry) = reg.active_entry() {
                            apply_state_to_ui(&ui, entry, &steps_model, other_busy);
                        }
                        sync_app_strip(&ui, &reg);
                    }
                }
                slint::CloseRequestResponse::KeepWindowShown
            } else {
                cancel_flag.store(true, Ordering::SeqCst);
                if let Ok(mut guard) = slot.lock()
                    && let Some(tx) = guard.take()
                {
                    let _ = tx.send(ProcessDecision::Cancel);
                }
                exit_after_close(Arc::clone(&in_critical));
                slint::CloseRequestResponse::HideWindow
            }
        });
    }
}

/// Termina el proceso si sigue vivo tras cerrar la ventana.
fn exit_after_close(in_critical: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        while in_critical.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        std::process::exit(0);
    });
}

pub fn show_startup_error(ui: &MainWindow, error: CoreError) {
    let mut state = ControllerState::new(AppLabels::default());
    state.apply_startup_error(error);
    let entry = AppEntry {
        id: String::new(),
        config: None,
        state,
        icon: None,
    };
    let steps_model = Rc::new(VecModel::<StepItemData>::default());
    ui.set_steps(ModelRc::from(Rc::clone(&steps_model) as Rc<dyn Model<Data = StepItemData>>));
    apply_state_to_ui(ui, &entry, &steps_model, false);
    sync_app_strip(
        ui,
        &Registry {
            apps: Vec::new(),
            active: 0,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::{datetime, offset};

    fn sample_release(version: &str) -> ReleaseInfo {
        ReleaseInfo {
            version: version.to_string(),
            tag_name: format!("v{version}"),
            asset_name: format!("VectorCraft-v{version}-win64.zip"),
            asset_size_bytes: 145 * 1024 * 1024,
            download_url: "https://example.com/vc.zip".to_string(),
            sha256_digest: Some("abc123".to_string()),
            checked_at: "2026-12-13T10:00:00Z".to_string(),
        }
    }

    #[test]
    fn formatters_produce_expected_english_strings() {
        assert_eq!(format_size_mb(0), "0 MB");
        assert_eq!(format_size_mb(512 * 1024), "0.5 MB");
        assert_eq!(format_size_mb(145 * 1024 * 1024), "145 MB");
        assert_eq!(format_speed_mbps(14_889_779), "14.2 MB/s");
        assert_eq!(format_elapsed_ms(420), "0.4 s");

        let now = datetime!(2026-12-13 15:30:00 -04:00);
        let tz = offset!(-04:00);
        assert_eq!(
            format_backup_date_with_now("2026-12-13T18:05:00Z", now, tz),
            "Today, 14:05"
        );
        assert_eq!(
            format_backup_date_with_now("2026-12-12T20:15:00Z", now, tz),
            "Yesterday, 16:15"
        );
        assert_eq!(
            format_backup_date_with_now("2026-12-04T12:00:00Z", now, tz),
            "04 Dec 2026"
        );
    }

    fn sample_labels() -> AppLabels {
        AppLabels {
            name: "DemoApp".to_string(),
            repo: "owner/demo".to_string(),
            preserve: vec!["data".to_string()],
            verify_unchanged: vec!["data/ui.json".to_string()],
        }
    }

    #[test]
    fn check_transitions_to_available_or_uptodate() {
        let mut st = ControllerState::new(sample_labels());
        assert_eq!(st.phase, AppPhase::Checking);
        assert!(st.busy);

        st.apply_event(UiEvent::CheckCompleted {
            installed_version: "1.4.2".to_string(),
            release: sample_release("1.5.0"),
            update_available: true,
        });
        st.apply_event(UiEvent::OperationFinished {
            operation: OperationKind::Check,
            installed_version: "1.4.2".to_string(),
            elapsed_ms: 350,
        });

        assert_eq!(st.phase, AppPhase::Available);
        assert_eq!(st.view_mode, AppViewMode::Summary);
        assert!(!st.busy);
        assert!(st.update_available);

        // Now simulate UpToDate check
        st.apply_event(UiEvent::OperationStarted {
            operation: OperationKind::Check,
        });
        st.apply_event(UiEvent::CheckCompleted {
            installed_version: "1.5.0".to_string(),
            release: sample_release("1.5.0"),
            update_available: false,
        });
        st.apply_event(UiEvent::OperationFinished {
            operation: OperationKind::Check,
            installed_version: "1.5.0".to_string(),
            elapsed_ms: 210,
        });

        assert_eq!(st.phase, AppPhase::UpToDate);
        assert_eq!(st.view_mode, AppViewMode::Steps);
        assert!(!st.busy);
        assert!(!st.update_available);
    }

    #[test]
    fn update_prepopulates_steps_inserts_processes_and_keeps_steps_on_finish() {
        let mut st = ControllerState::new(sample_labels());
        st.active_tab = AppTab::Backups;

        st.apply_event(UiEvent::OperationStarted {
            operation: OperationKind::Update,
        });
        assert_eq!(st.active_tab, AppTab::Update);
        assert_eq!(st.view_mode, AppViewMode::Steps);
        assert_eq!(st.phase, AppPhase::RunningCancelable);
        assert_eq!(st.steps.len(), 5);
        assert!(st.steps.iter().all(|s| s.status == StepStatus::Pending));

        st.apply_event(UiEvent::StepCompleted {
            step: StepId::Download,
            detail: format!("{} bytes downloaded", 145 * 1024 * 1024),
            elapsed_ms: 3200,
        });
        let dl = st.steps.iter().find(|s| s.id == Some(StepId::Download)).unwrap();
        assert_eq!(dl.subtitle, "145 MB downloaded");
        assert_eq!(dl.right_label, "3.2 s");

        st.apply_event(UiEvent::ProcessesDetected {
            processes: vec![ProcessInfo {
                name: "vectorcraft.exe".to_string(),
                pid: 4242,
                path: "C:\\vc\\vectorcraft.exe".to_string(),
            }],
        });
        assert_eq!(st.phase, AppPhase::WaitingProcesses);
        let proc_idx = st
            .steps
            .iter()
            .position(|s| s.id == Some(StepId::CheckProcesses))
            .unwrap();
        let bak_idx = st
            .steps
            .iter()
            .position(|s| s.id == Some(StepId::CreateBackup))
            .unwrap();
        assert_eq!(proc_idx + 1, bak_idx);
        assert!(st.steps[proc_idx].show_process_banner);

        st.apply_event(UiEvent::CriticalPhaseEntered);
        assert_eq!(st.phase, AppPhase::CriticalInstalling);
        st.apply_event(UiEvent::CriticalPhaseExited);
        st.apply_event(UiEvent::OperationFinished {
            operation: OperationKind::Update,
            installed_version: "1.5.0".to_string(),
            elapsed_ms: 5000,
        });

        assert_eq!(st.phase, AppPhase::UpToDate);
        assert_eq!(st.view_mode, AppViewMode::Steps);
        assert_eq!(st.installed_version, "1.5.0");
        assert!(!st.busy);
    }

    #[test]
    fn primary_label_says_install_when_version_is_unknown() {
        assert_eq!(update_label("0.0.0", "1.8.2"), "Install v1.8.2");
        assert_eq!(update_label("", "1.8.2"), "Install v1.8.2");
        assert_eq!(update_label("1.7.0", "1.8.2"), "Update to v1.8.2");
    }

    #[test]
    fn finishing_an_operation_drops_pending_steps() {
        let mut st = ControllerState::new(sample_labels());
        st.apply_event(UiEvent::OperationStarted {
            operation: OperationKind::Update,
        });
        st.apply_event(UiEvent::StepCompleted {
            step: StepId::Download,
            detail: String::new(),
            elapsed_ms: 10,
        });
        st.apply_event(UiEvent::OperationFinished {
            operation: OperationKind::Update,
            installed_version: "1.5.0".to_string(),
            elapsed_ms: 100,
        });

        assert!(!st.steps.is_empty());
        assert!(st.steps.iter().all(|s| s.status != StepStatus::Pending));
        assert!(st.steps.iter().any(|s| s.id == Some(StepId::Download)));
    }

    #[test]
    fn release_summary_does_not_promise_backup_when_version_is_unknown() {
        let mut st = ControllerState::new(sample_labels());
        st.cached_release = Some(sample_release("1.5.0"));
        for unknown in ["", "0.0.0"] {
            st.installed_version = unknown.to_string();
            let s = build_release_summary(&st);
            assert!(s.description.as_str().starts_with(
                "If the folder already contains files, a compressed backup will be saved automatically before replacing them."
            ));
            assert_eq!(s.backup_value.as_str(), "Saved if the folder has files");
        }
        st.installed_version = "1.2.0".to_string();
        assert_eq!(
            build_release_summary(&st).backup_value.as_str(),
            "Will be added to Saved backups"
        );
    }

    #[test]
    fn restore_recomputes_update_available_keeping_steps_view() {
        let mut st = ControllerState::new(sample_labels());
        st.cached_release = Some(sample_release("1.5.0"));
        st.installed_version = "1.5.0".to_string();

        st.apply_event(UiEvent::OperationStarted {
            operation: OperationKind::RestoreById("snap-1".to_string()),
        });
        assert_eq!(st.steps.len(), 3);

        st.apply_event(UiEvent::OperationFinished {
            operation: OperationKind::RestoreById("snap-1".to_string()),
            installed_version: "1.4.2".to_string(),
            elapsed_ms: 1500,
        });

        assert_eq!(st.phase, AppPhase::Available);
        assert!(st.update_available);
        assert_eq!(st.view_mode, AppViewMode::Steps);
        assert!(!st.busy);
    }

    #[test]
    fn cancel_restores_previous_known_state_and_error_tracks_failed_op() {
        let mut st = ControllerState::new(sample_labels());
        st.installed_version = "1.4.2".to_string();
        st.cached_release = Some(sample_release("1.5.0"));
        st.recompute_update_available();

        st.apply_event(UiEvent::OperationStarted {
            operation: OperationKind::Update,
        });
        st.apply_event(UiEvent::OperationCancelled {
            operation: OperationKind::Update,
        });
        assert_eq!(st.phase, AppPhase::Available);
        assert_eq!(st.view_mode, AppViewMode::Summary);
        assert!(!st.busy);

        st.apply_event(UiEvent::OperationStarted {
            operation: OperationKind::ForceReinstall,
        });
        st.apply_event(UiEvent::StepFailed {
            step: StepId::Download,
            error: CoreError::new("Network error", "HTTP 503"),
            elapsed_ms: 900,
        });
        assert_eq!(st.phase, AppPhase::Error);
        assert_eq!(st.last_failed_operation, Some(OperationKind::ForceReinstall));
        assert!(!st.busy);
    }

    fn sample_config(id: &str, repo: &str) -> AppConfig {
        AppConfig {
            root: std::path::PathBuf::from(format!("C:\\apps\\{id}")),
            app_dir: std::path::PathBuf::from(format!("C:\\updater\\apps\\{id}")),
            github_token: None,
            profile: craft_updater::profile::AppProfile {
                schema: Some(1),
                id: id.to_string(),
                name: id.to_string(),
                source: craft_updater::profile::SourceSpec {
                    repo: repo.to_string(),
                    asset: "app-{version}.zip".to_string(),
                    tag_prefix: "v".to_string(),
                    prerelease: false,
                },
                install: Default::default(),
                version: Default::default(),
                processes: Vec::new(),
                backups: Default::default(),
            },
            current_exe_name: None,
        }
    }

    #[test]
    fn pipeline_guard_resets_critical_phase_and_emits_synthetic_error_on_early_err() {
        let in_critical = Arc::new(AtomicBool::new(false));
        let (ui_tx, ui_rx) = mpsc::channel::<WorkerEnvelope>();

        run_pipeline_guarded("demo-app", &in_critical, &ui_tx, |emit| {
            emit(UiEvent::CriticalPhaseEntered);
            assert!(in_critical.load(Ordering::SeqCst));
            Err(CoreError::new("Early failure", "early ? return"))
        });

        assert!(!in_critical.load(Ordering::SeqCst));
        let events: Vec<WorkerEnvelope> = ui_rx.try_iter().collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].app_id(), "demo-app");
        assert!(matches!(
            events[1],
            WorkerEnvelope::SyntheticError {
                ref app_id,
                switch_to_update_tab: false,
                ..
            } if app_id == "demo-app"
        ));
    }

    #[test]
    fn registry_apply_isolates_state_between_apps() {
        let mut reg = Registry::from_apps(vec![
            ("app-a".to_string(), Ok(sample_config("app-a", "org/a"))),
            ("app-b".to_string(), Ok(sample_config("app-b", "org/b"))),
        ]);

        reg.apply(WorkerEnvelope::Event {
            app_id: "app-b".to_string(),
            event: UiEvent::CheckCompleted {
                installed_version: "1.0.0".to_string(),
                release: sample_release("1.5.0"),
                update_available: true,
            },
        });
        reg.apply(WorkerEnvelope::Event {
            app_id: "app-b".to_string(),
            event: UiEvent::OperationFinished {
                operation: OperationKind::Check,
                installed_version: "1.0.0".to_string(),
                elapsed_ms: 120,
            },
        });

        assert_eq!(reg.apps[0].state.phase, AppPhase::Checking);
        assert!(reg.apps[0].state.busy);
        assert_eq!(reg.apps[0].state.installed_version, "0.0.0");
        assert!(reg.apps[0].state.cached_release.is_none());

        assert_eq!(reg.apps[1].state.phase, AppPhase::Available);
        assert!(!reg.apps[1].state.busy);
        assert_eq!(reg.apps[1].state.installed_version, "1.0.0");
        assert!(reg.apps[1].state.update_available);

        reg.apply(WorkerEnvelope::SyntheticError {
            app_id: "app-b".to_string(),
            error: CoreError::new("Error in B", "detail"),
            switch_to_update_tab: true,
        });
        assert_eq!(reg.apps[1].state.phase, AppPhase::Error);
        assert_eq!(reg.apps[0].state.phase, AppPhase::Checking);
    }

    #[test]
    fn registry_error_slot_stays_in_error_and_skipped_by_startup_checks() {
        let reg = Registry::from_apps(vec![
            (
                "broken".to_string(),
                Err(CoreError::new("Damaged profile", "invalid json")),
            ),
            ("good".to_string(), Ok(sample_config("good", "org/good"))),
        ]);

        assert!(reg.apps[0].config.is_none());
        assert!(reg.apps[0].state.fatal_startup_error);
        assert_eq!(reg.apps[0].state.phase, AppPhase::Error);

        let checks = reg.startup_checks();
        assert_eq!(checks.len(), 1);
        assert!(matches!(
            &checks[0],
            WorkerCommand::Check { config } if config.profile.id == "good"
        ));
    }

    #[test]
    fn registry_startup_checks_follow_slot_order() {
        let reg = Registry::from_apps(vec![
            ("zeta".to_string(), Ok(sample_config("zeta", "org/zeta"))),
            (
                "broken".to_string(),
                Err(CoreError::new("Damaged profile", "invalid json")),
            ),
            ("alpha".to_string(), Ok(sample_config("alpha", "org/alpha"))),
            ("mid".to_string(), Ok(sample_config("mid", "org/mid"))),
        ]);

        let ids: Vec<String> = reg
            .startup_checks()
            .into_iter()
            .map(|cmd| match cmd {
                WorkerCommand::Check { config } => config.profile.id,
                _ => panic!("expected Check command"),
            })
            .collect();
        assert_eq!(ids, vec!["zeta", "alpha", "mid"]);
    }

    #[test]
    fn release_summary_uses_dash_when_repo_is_empty() {
        let mut st = ControllerState::new(AppLabels::default());
        st.cached_release = Some(sample_release("1.5.0"));
        assert_eq!(build_release_summary(&st).source_value.as_str(), "—");

        st.labels.repo = "acme/demo".to_string();
        assert_eq!(
            build_release_summary(&st).source_value.as_str(),
            "github.com/acme/demo"
        );
    }

    #[test]
    fn release_summary_uses_profile_labels_and_handles_empty_or_multiple_preserve() {
        let mut st = ControllerState::new(AppLabels {
            name: "My App".to_string(),
            repo: "acme/my-app".to_string(),
            preserve: Vec::new(),
            verify_unchanged: Vec::new(),
        });
        st.installed_version = "1.2.0".to_string();
        st.cached_release = Some(sample_release("1.5.0"));

        let empty_summary = build_release_summary(&st);
        assert_eq!(
            empty_summary.title.as_str(),
            "My App v1.5.0 is ready to install"
        );
        assert_eq!(
            empty_summary.description.as_str(),
            "A compressed backup of v1.2.0 will be saved automatically before replacing the binaries. The entire folder contents will be replaced."
        );
        assert_eq!(empty_summary.verification_value.as_str(), "SHA-256");
        assert!(!empty_summary.title.as_str().contains("VectorCraft"));
        assert!(!empty_summary.description.as_str().contains("VectorCraft"));

        st.labels.preserve = vec!["data".to_string(), "config.toml".to_string()];
        st.labels.verify_unchanged = vec!["data/settings.json".to_string()];
        let two_summary = build_release_summary(&st);
        assert_eq!(
            two_summary.description.as_str(),
            "A compressed backup of v1.2.0 will be saved automatically before replacing the binaries. Will not be modified: data, config.toml."
        );
        assert_eq!(
            two_summary.verification_value.as_str(),
            "SHA-256 + checks data/settings.json"
        );
        assert!(!two_summary.description.as_str().contains("VectorCraft"));
    }

    #[test]
    fn app_initials_extracts_up_to_two_uppercase_letters() {
        assert_eq!(app_initials("VectorCraft"), "V");
        assert_eq!(app_initials("Demo App"), "DA");
        assert_eq!(app_initials("My Cool App"), "MC");
        assert_eq!(app_initials("  "), "");
    }

    #[test]
    fn registry_select_switches_active_and_preserves_each_app_tab() {
        let mut reg = Registry::from_apps(vec![
            ("app-a".to_string(), Ok(sample_config("app-a", "org/a"))),
            ("app-b".to_string(), Ok(sample_config("app-b", "org/b"))),
        ]);

        assert!(reg.select("app-b", AppTab::Backups));
        assert_eq!(reg.active_entry().map(|e| e.id.as_str()), Some("app-b"));
        assert_eq!(reg.apps[0].state.active_tab, AppTab::Backups);

        assert!(!reg.select("missing", AppTab::Update));
        assert!(reg.select("app-a", AppTab::Update));
        assert_eq!(reg.active_entry().map(|e| e.id.as_str()), Some("app-a"));
        assert_eq!(reg.apps[0].state.active_tab, AppTab::Backups);
        assert_eq!(reg.apps[1].state.active_tab, AppTab::Update);
    }

    #[test]
    fn other_app_finishing_repaints_without_moving_the_visible_tab() {
        let mut reg = Registry::from_apps(vec![
            ("app-a".to_string(), Ok(sample_config("app-a", "org/a"))),
            ("app-b".to_string(), Ok(sample_config("app-b", "org/b"))),
        ]);
        reg.apps[0].state.busy = false;
        assert_eq!(reg.apps[0].state.active_tab, AppTab::Update);

        let finished = WorkerEnvelope::SyntheticError {
            app_id: "app-b".to_string(),
            error: CoreError::new("failure", "detail"),
            switch_to_update_tab: true,
        };
        assert!(reg.apply_all(AppTab::Backups, std::iter::once(finished)));
        assert_eq!(reg.apps[0].state.active_tab, AppTab::Backups);
    }

    #[test]
    fn registry_any_busy_reflects_whether_any_app_is_busy() {
        let mut reg = Registry::from_apps(vec![
            ("app-a".to_string(), Ok(sample_config("app-a", "org/a"))),
            ("app-b".to_string(), Ok(sample_config("app-b", "org/b"))),
        ]);
        assert!(reg.any_busy());

        reg.apps[0].state.busy = false;
        assert!(reg.any_busy());

        reg.apps[1].state.busy = false;
        assert!(!reg.any_busy());
    }

    #[test]
    fn registry_remove_active_at_end_selects_valid_entry() {
        let mut reg = Registry::from_apps(vec![
            ("app-a".to_string(), Ok(sample_config("app-a", "org/a"))),
            ("app-b".to_string(), Ok(sample_config("app-b", "org/b"))),
        ]);
        reg.select("app-b", AppTab::Update);
        assert!(reg.remove("app-b"));
        assert_eq!(reg.apps.len(), 1);
        assert_eq!(reg.active_entry().map(|e| e.id.as_str()), Some("app-a"));
    }

    #[test]
    fn registry_remove_only_app_leaves_registry_empty() {
        let mut reg = Registry::from_apps(vec![
            ("app-a".to_string(), Ok(sample_config("app-a", "org/a"))),
        ]);
        assert!(reg.remove("app-a"));
        assert!(reg.apps.is_empty());
        assert!(reg.active_entry().is_none());
    }
}
