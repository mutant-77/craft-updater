use crate::apps::AppState;
use crate::config::{AppConfig, PreserveRules};
use crate::core::archive::{extract_zip_to_staging, sha256_file};
use crate::core::events::{
    BackupReason, CoreError, OperationKind, ProcessDecision, ProcessInfo, ReleaseInfo, StepId,
    UiEvent,
};
use crate::core::github::{ReleaseSource, strip_tag_prefix};
use crate::core::installer::{self, InstallerExit, InstallerFlavor, InstallerOutcome};
use crate::core::store::BackupStore;
use crate::core::version::Version;
use crate::profile::{InstallMethod, InstallerKind, InstallerMode, VersionSource};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub trait PlatformOps {
    fn read_exe_version(&self, exe_path: &Path) -> Version;
    fn find_running_in_root(
        &self,
        root: &Path,
        names: &[String],
    ) -> Result<Vec<ProcessInfo>, CoreError>;
    fn stop_processes(&self, pids: &[u32], timeout: Duration) -> Result<(), CoreError>;

    fn run_installer(
        &self,
        setup_path: &Path,
        args: &str,
        timeout: Option<Duration>,
        on_wait: &mut dyn FnMut(),
    ) -> Result<InstallerOutcome, CoreError> {
        let _ = (setup_path, args, timeout, on_wait);
        Err(CoreError::new(
            "Running installers is not supported on this platform.",
            "PlatformOps::run_installer is not implemented",
        ))
    }
}

pub struct TempGuard {
    dir: PathBuf,
}

impl TempGuard {
    pub fn new() -> Result<Self, CoreError> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("craft-updater-{ts}-{seq}"));
        fs::create_dir_all(&dir).map_err(|e| {
            CoreError::new(
                "Could not create the temporary working folder.",
                format!("create_dir_all {}: {e}", dir.display()),
            )
        })?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn download_file(&self) -> PathBuf {
        self.dir.join("download.bin")
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.dir.join("staging")
    }

    pub fn verify_dir(&self) -> PathBuf {
        self.dir.join("verify")
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn installed_version(config: &AppConfig, platform: &dyn PlatformOps) -> Version {
    match config.profile.version.source {
        VersionSource::Exe => match &config.profile.version.exe {
            Some(exe) => platform.read_exe_version(&config.root.join(exe)),
            None => Version::ZERO,
        },
        VersionSource::Tag => AppState::load(&config.app_dir)
            .ok()
            .and_then(|state| state.installed_tag)
            .map(|tag| {
                Version::parse_or_zero(strip_tag_prefix(&tag, &config.profile.source.tag_prefix))
            })
            .unwrap_or(Version::ZERO),
    }
}

fn save_installed_tag(
    app_state: &mut AppState,
    app_dir: &Path,
    tag: String,
) -> Result<(), CoreError> {
    app_state.installed_tag = Some(tag);
    app_state.save(app_dir).map_err(|e| {
        CoreError::new(
            "The app was installed, but its state could not be saved.",
            e.tech_detail,
        )
        .with_root_modified(true)
    })
}

pub fn run_check(
    config: &AppConfig,
    source: &dyn ReleaseSource,
    platform: &dyn PlatformOps,
    on_event: &mut dyn FnMut(UiEvent),
) -> Result<(ReleaseInfo, bool), CoreError> {
    let op_start = Instant::now();
    let installed = installed_version(config, platform);
    let store = BackupStore::load_or_init(
        &config.root,
        &config.profile.id,
        config.profile.backups.keep,
    )?;

    on_event(UiEvent::LocalStateLoaded {
        installed_version: installed.to_string(),
        root: config.root.display().to_string(),
        backups: store.to_state(),
    });
    on_event(UiEvent::OperationStarted {
        operation: OperationKind::Check,
    });
    on_event(UiEvent::StepStarted {
        step: StepId::Check,
        label: "Checking latest version on GitHub".to_string(),
    });

    let t0 = Instant::now();
    let release = match source.fetch_latest() {
        Ok(r) => r,
        Err(err) => {
            on_event(UiEvent::StepFailed {
                step: StepId::Check,
                error: err.clone(),
                elapsed_ms: t0.elapsed().as_millis() as u64,
            });
            return Err(err);
        }
    };

    let latest = Version::parse_or_zero(&release.version);
    let update_available = latest > installed;

    on_event(UiEvent::StepCompleted {
        step: StepId::Check,
        detail: format!("Latest available version: {}", release.version),
        elapsed_ms: t0.elapsed().as_millis() as u64,
    });
    on_event(UiEvent::CheckCompleted {
        installed_version: installed.to_string(),
        release: release.clone(),
        update_available,
    });
    on_event(UiEvent::OperationFinished {
        operation: OperationKind::Check,
        installed_version: installed.to_string(),
        elapsed_ms: op_start.elapsed().as_millis() as u64,
    });

    if let Ok(mut state) = AppState::load(&config.app_dir)
        && let Ok(now) = OffsetDateTime::now_utc().format(&Rfc3339)
    {
        state.last_check = Some(now);
        let _ = state.save(&config.app_dir);
    }

    Ok((release, update_available))
}

#[allow(clippy::too_many_arguments)]
pub fn run_update(
    config: &AppConfig,
    source: &dyn ReleaseSource,
    platform: &dyn PlatformOps,
    force: bool,
    cached_release: Option<ReleaseInfo>,
    cancel_flag: &AtomicBool,
    on_event: &mut dyn FnMut(UiEvent),
    ask_process_decision: &mut dyn FnMut(&[ProcessInfo]) -> ProcessDecision,
) -> Result<(), CoreError> {
    let op = if force {
        OperationKind::ForceReinstall
    } else {
        OperationKind::Update
    };
    let is_installer = config.profile.install.method == InstallMethod::Installer;
    let op_start = Instant::now();
    let mut app_state = AppState::load(&config.app_dir)?;
    let installed = installed_version(config, platform);
    let mut store = BackupStore::load_or_init(
        &config.root,
        &config.profile.id,
        config.profile.backups.keep,
    )?;

    on_event(UiEvent::OperationStarted {
        operation: op.clone(),
    });

    // Paso 1: Check
    on_event(UiEvent::StepStarted {
        step: StepId::Check,
        label: "Checking available version".to_string(),
    });
    let t_check = Instant::now();
    let release = match cached_release {
        Some(r) => r,
        None => match source.fetch_latest() {
            Ok(r) => r,
            Err(err) => {
                on_event(UiEvent::StepFailed {
                    step: StepId::Check,
                    error: err.clone(),
                    elapsed_ms: t_check.elapsed().as_millis() as u64,
                });
                return Err(err);
            }
        },
    };
    let latest = Version::parse_or_zero(&release.version);
    on_event(UiEvent::StepCompleted {
        step: StepId::Check,
        detail: format!("Target version: {}", release.version),
        elapsed_ms: t_check.elapsed().as_millis() as u64,
    });

    if latest <= installed && !force {
        on_event(UiEvent::CheckCompleted {
            installed_version: installed.to_string(),
            release,
            update_available: false,
        });
        on_event(UiEvent::OperationFinished {
            operation: op,
            installed_version: installed.to_string(),
            elapsed_ms: op_start.elapsed().as_millis() as u64,
        });
        return Ok(());
    }

    let temp = TempGuard::new()?;

    // Paso 2: Download
    on_event(UiEvent::StepStarted {
        step: StepId::Download,
        label: format!("Downloading {}", release.asset_name),
    });
    let t_dl = Instant::now();
    let dl_res = match source.download_asset(
        &release,
        &temp.download_file(),
        cancel_flag,
        &mut |progress| {
            on_event(UiEvent::StepProgress {
                step: StepId::Download,
                current_bytes: progress.downloaded_bytes,
                total_bytes: progress.total_bytes,
                speed_bps: progress.speed_bps,
                detail: "Downloading package".to_string(),
            });
        },
    ) {
        Ok(res) => res,
        Err(err) => {
            return handle_pre_critical_error(&op, StepId::Download, err, t_dl, on_event);
        }
    };
    on_event(UiEvent::StepCompleted {
        step: StepId::Download,
        detail: format!("{} bytes downloaded", dl_res.bytes_written),
        elapsed_ms: t_dl.elapsed().as_millis() as u64,
    });

    // Paso 3: VerifyAndExtract (en modo instalador solo se verifica)
    on_event(UiEvent::StepStarted {
        step: StepId::VerifyAndExtract,
        label: if is_installer {
            "Verifying integrity".to_string()
        } else {
            "Verifying integrity and extracting".to_string()
        },
    });
    let t_ext = Instant::now();
    match &release.sha256_digest {
        Some(expected) => {
            if !expected.eq_ignore_ascii_case(&dl_res.sha256) {
                let err = CoreError::new(
                    "SHA-256 verification of the downloaded package failed.",
                    format!("Expected SHA-256 {expected}, got {}", dl_res.sha256),
                );
                on_event(UiEvent::StepFailed {
                    step: StepId::VerifyAndExtract,
                    error: err.clone(),
                    elapsed_ms: t_ext.elapsed().as_millis() as u64,
                });
                return Err(err);
            }
        }
        None => {
            on_event(UiEvent::StepWarning {
                step: StepId::VerifyAndExtract,
                message: "GitHub did not publish a SHA-256 digest; continuing without remote signature."
                    .to_string(),
                elapsed_ms: t_ext.elapsed().as_millis() as u64,
            });
        }
    }

    let mut setup_path: Option<PathBuf> = None;
    let content_root = if is_installer {
        match stage_setup_exe(
            &temp.dir().join("setup"),
            &temp.download_file(),
            &release.asset_name,
        ) {
            Ok(path) => {
                setup_path = Some(path);
                None
            }
            Err(err) => {
                return handle_pre_critical_error(&op, StepId::VerifyAndExtract, err, t_ext, on_event);
            }
        }
    } else {
        let root = match if release.asset_name.to_ascii_lowercase().ends_with(".exe") {
            stage_single_exe(
                &temp.download_file(),
                &temp.staging_dir(),
                config.profile.version.exe.as_deref(),
            )
        } else {
            extract_zip_to_staging(
                &temp.download_file(),
                &temp.staging_dir(),
                cancel_flag,
                &mut |cur, tot| {
                    on_event(UiEvent::StepProgress {
                        step: StepId::VerifyAndExtract,
                        current_bytes: cur,
                        total_bytes: tot,
                        speed_bps: None,
                        detail: "Extracting files".to_string(),
                    });
                },
            )
        } {
            Ok(path) => path,
            Err(err) => {
                return handle_pre_critical_error(&op, StepId::VerifyAndExtract, err, t_ext, on_event);
            }
        };

        if let Err(err) =
            exclude_from_staging(&root, &config.profile.install.exclude_from_package)
        {
            return handle_pre_critical_error(&op, StepId::VerifyAndExtract, err, t_ext, on_event);
        }
        Some(root)
    };

    on_event(UiEvent::StepCompleted {
        step: StepId::VerifyAndExtract,
        detail: if is_installer {
            "Package verified"
        } else {
            "Package verified and extracted"
        }
        .to_string(),
        elapsed_ms: t_ext.elapsed().as_millis() as u64,
    });

    // Paso condicional: CheckProcesses
    handle_blocking_processes(
        platform,
        &config.root,
        &config.profile.processes,
        &op,
        cancel_flag,
        on_event,
        ask_process_decision,
    )?;

    // Paso 4: CreateBackup (solo si hay archivos de app instalados)
    let preserve = config.preserve_rules();
    if has_installed_app_files(&config.root, &preserve)? {
        on_event(UiEvent::StepStarted {
            step: StepId::CreateBackup,
            label: "Backing up current version".to_string(),
        });
        let t_bak = Instant::now();
        let snap = match store.create_snapshot(
            &installed.to_string(),
            BackupReason::PreUpdate,
            Some(release.version.clone()),
            &preserve,
            cancel_flag,
            &mut |cur, tot| {
                on_event(UiEvent::StepProgress {
                    step: StepId::CreateBackup,
                    current_bytes: cur,
                    total_bytes: tot,
                    speed_bps: None,
                    detail: "Compressing backup".to_string(),
                });
            },
        ) {
            Ok(s) => s,
            Err(err) => {
                return handle_pre_critical_error(&op, StepId::CreateBackup, err, t_bak, on_event);
            }
        };
        on_event(UiEvent::StepCompleted {
            step: StepId::CreateBackup,
            detail: format!("Backup {} created", snap.id),
            elapsed_ms: t_bak.elapsed().as_millis() as u64,
        });
        if is_installer {
            on_event(UiEvent::BackupsUpdated {
                backups: store.to_state(),
            });
        }
    }

    if is_installer {
        let setup = setup_path.as_deref().ok_or_else(|| {
            CoreError::new(
                "The installer package was not prepared.",
                "installer mode without a staged setup file",
            )
        })?;
        on_event(UiEvent::StepStarted {
            step: StepId::RunInstaller,
            label: "Running the installer".to_string(),
        });
        let t_inst = Instant::now();
        on_event(UiEvent::CriticalPhaseEntered);
        let result = execute_installer_update(
            config,
            platform,
            &mut store,
            &mut app_state,
            &release,
            setup,
            on_event,
        );
        on_event(UiEvent::CriticalPhaseExited);
        match result {
            Ok(detail) => {
                on_event(UiEvent::BackupsUpdated {
                    backups: store.to_state(),
                });
                on_event(UiEvent::StepCompleted {
                    step: StepId::RunInstaller,
                    detail,
                    elapsed_ms: t_inst.elapsed().as_millis() as u64,
                });
            }
            Err(err) => {
                on_event(UiEvent::StepFailed {
                    step: StepId::RunInstaller,
                    error: err.clone(),
                    elapsed_ms: t_inst.elapsed().as_millis() as u64,
                });
                return Err(err);
            }
        }
    } else {
        let content_root = content_root.as_deref().ok_or_else(|| {
            CoreError::new(
                "The package was not prepared for installation.",
                "portable mode without staged content",
            )
        })?;

        // Paso 5: InstallAndVerify (Fase Crítica)
        on_event(UiEvent::StepStarted {
            step: StepId::InstallAndVerify,
            label: "Installing update".to_string(),
        });
        let t_inst = Instant::now();
        on_event(UiEvent::CriticalPhaseEntered);

        let verified = backup_verified_files(
            &config.root,
            &config.profile.install.verify_unchanged,
            &temp.verify_dir(),
        )?;
        let install_res = (|| -> Result<(), CoreError> {
            clean_root_for_install(&config.root, &preserve)
                .map_err(|e| e.with_root_modified(true))?;
            copy_dir_contents(content_root, &config.root, &preserve, true)
                .map_err(|e| e.with_root_modified(true))?;
            verify_or_restore_files(&config.root, &verified)
                .map_err(|e| e.with_root_modified(true))?;
            store
                .enforce_retention()
                .map_err(|e| e.with_root_modified(true))?;
            save_installed_tag(&mut app_state, &config.app_dir, release.tag_name.clone())?;
            Ok(())
        })();

        if let Err(err) = install_res {
            on_event(UiEvent::CriticalPhaseExited);
            on_event(UiEvent::StepFailed {
                step: StepId::InstallAndVerify,
                error: err.clone(),
                elapsed_ms: t_inst.elapsed().as_millis() as u64,
            });
            return Err(err);
        }

        on_event(UiEvent::BackupsUpdated {
            backups: store.to_state(),
        });
        on_event(UiEvent::CriticalPhaseExited);
        on_event(UiEvent::StepCompleted {
            step: StepId::InstallAndVerify,
            detail: "Installation completed and verified".to_string(),
            elapsed_ms: t_inst.elapsed().as_millis() as u64,
        });
    }

    let new_installed = installed_version(config, platform);
    let final_version = if new_installed.is_zero() {
        release.version
    } else {
        new_installed.to_string()
    };

    on_event(UiEvent::OperationFinished {
        operation: op,
        installed_version: final_version,
        elapsed_ms: op_start.elapsed().as_millis() as u64,
    });

    Ok(())
}

pub fn run_restore(
    config: &AppConfig,
    platform: &dyn PlatformOps,
    target_id: Option<&str>,
    cancel_flag: &AtomicBool,
    on_event: &mut dyn FnMut(UiEvent),
    ask_process_decision: &mut dyn FnMut(&[ProcessInfo]) -> ProcessDecision,
) -> Result<(), CoreError> {
    let op = match target_id {
        Some(id) => OperationKind::RestoreById(id.to_string()),
        None => OperationKind::RestoreLatest,
    };
    let op_start = Instant::now();
    let mut app_state = AppState::load(&config.app_dir)?;
    let mut store = BackupStore::load_or_init(
        &config.root,
        &config.profile.id,
        config.profile.backups.keep,
    )?;

    on_event(UiEvent::OperationStarted {
        operation: op.clone(),
    });

    // Paso 1: ValidateBackup
    on_event(UiEvent::StepStarted {
        step: StepId::ValidateBackup,
        label: "Validating selected backup".to_string(),
    });
    let t_val = Instant::now();
    let resolved_id = match target_id {
        Some(id) => id.to_string(),
        None => match store.latest_snapshot_id() {
            Some(id) => id,
            None => {
                let err = CoreError::new(
                    "No backups are available to restore.",
                    "BackupStore has no snapshots",
                );
                on_event(UiEvent::StepFailed {
                    step: StepId::ValidateBackup,
                    error: err.clone(),
                    elapsed_ms: t_val.elapsed().as_millis() as u64,
                });
                return Err(err);
            }
        },
    };

    let zip_path = match store.validate_snapshot(&resolved_id) {
        Ok(p) => p,
        Err(err) => {
            on_event(UiEvent::StepFailed {
                step: StepId::ValidateBackup,
                error: err.clone(),
                elapsed_ms: t_val.elapsed().as_millis() as u64,
            });
            return Err(err);
        }
    };
    let snapshot_version = store
        .get_record(&resolved_id)
        .map(|r| r.version.clone())
        .unwrap_or_else(|| "0.0.0".to_string());

    on_event(UiEvent::StepCompleted {
        step: StepId::ValidateBackup,
        detail: format!("Backup {resolved_id} validated"),
        elapsed_ms: t_val.elapsed().as_millis() as u64,
    });

    // Paso condicional: CheckProcesses
    handle_blocking_processes(
        platform,
        &config.root,
        &config.profile.processes,
        &op,
        cancel_flag,
        on_event,
        ask_process_decision,
    )?;

    // Paso 2: CreateBackup pre-restauración (con deduplicación por versión)
    let installed = installed_version(config, platform);
    let preserve = config.preserve_rules();
    let installed_str = installed.to_string();

    if !installed.is_zero() && store.find_duplicate_by_version(&installed_str).is_some() {
        on_event(UiEvent::StepStarted {
            step: StepId::CreateBackup,
            label: "Checking backup of current version".to_string(),
        });
        on_event(UiEvent::StepCompleted {
            step: StepId::CreateBackup,
            detail: format!("Reused existing backup for v{installed_str}"),
            elapsed_ms: 0,
        });
    } else if has_installed_app_files(&config.root, &preserve)? {
        on_event(UiEvent::StepStarted {
            step: StepId::CreateBackup,
            label: "Backing up current version before restoring".to_string(),
        });
        let t_bak = Instant::now();
        let snap = match store.create_snapshot(
            &installed_str,
            BackupReason::PreRestore,
            Some(snapshot_version.clone()),
            &preserve,
            cancel_flag,
            &mut |cur, tot| {
                on_event(UiEvent::StepProgress {
                    step: StepId::CreateBackup,
                    current_bytes: cur,
                    total_bytes: tot,
                    speed_bps: None,
                    detail: "Compressing previous backup".to_string(),
                });
            },
        ) {
            Ok(s) => s,
            Err(err) => {
                return handle_pre_critical_error(&op, StepId::CreateBackup, err, t_bak, on_event);
            }
        };
        on_event(UiEvent::StepCompleted {
            step: StepId::CreateBackup,
            detail: format!("Backup {} created", snap.id),
            elapsed_ms: t_bak.elapsed().as_millis() as u64,
        });
    }

    // Paso 3: RestoreBackup
    on_event(UiEvent::StepStarted {
        step: StepId::RestoreBackup,
        label: format!("Restoring version {snapshot_version}"),
    });
    let t_rest = Instant::now();
    let temp = TempGuard::new()?;

    let content_root = match extract_zip_to_staging(
        &zip_path,
        &temp.staging_dir(),
        cancel_flag,
        &mut |cur, tot| {
            on_event(UiEvent::StepProgress {
                step: StepId::RestoreBackup,
                current_bytes: cur,
                total_bytes: tot,
                speed_bps: None,
                detail: "Extracting backup".to_string(),
            });
        },
    ) {
        Ok(path) => path,
        Err(err) => {
            return handle_pre_critical_error(&op, StepId::RestoreBackup, err, t_rest, on_event);
        }
    };

    on_event(UiEvent::CriticalPhaseEntered);
    let verified = backup_verified_files(
        &config.root,
        &config.profile.install.verify_unchanged,
        &temp.verify_dir(),
    )?;
    let restore_res = (|| -> Result<(), CoreError> {
        clean_root_for_install(&config.root, &preserve).map_err(|e| e.with_root_modified(true))?;
        copy_dir_contents(&content_root, &config.root, &preserve, true)
            .map_err(|e| e.with_root_modified(true))?;
        verify_or_restore_files(&config.root, &verified)
            .map_err(|e| e.with_root_modified(true))?;
        let tag = format!("{}{}", config.profile.source.tag_prefix, snapshot_version);
        save_installed_tag(&mut app_state, &config.app_dir, tag)?;
        Ok(())
    })();

    if let Err(err) = restore_res {
        on_event(UiEvent::CriticalPhaseExited);
        on_event(UiEvent::StepFailed {
            step: StepId::RestoreBackup,
            error: err.clone(),
            elapsed_ms: t_rest.elapsed().as_millis() as u64,
        });
        return Err(err);
    }

    on_event(UiEvent::BackupsUpdated {
        backups: store.to_state(),
    });
    on_event(UiEvent::CriticalPhaseExited);
    on_event(UiEvent::StepCompleted {
        step: StepId::RestoreBackup,
        detail: format!("Version {snapshot_version} restored"),
        elapsed_ms: t_rest.elapsed().as_millis() as u64,
    });

    let restored_ver = installed_version(config, platform);
    let final_version = if restored_ver.is_zero() {
        snapshot_version
    } else {
        restored_ver.to_string()
    };

    on_event(UiEvent::OperationFinished {
        operation: op,
        installed_version: final_version,
        elapsed_ms: op_start.elapsed().as_millis() as u64,
    });

    Ok(())
}

fn handle_pre_critical_error<T>(
    op: &OperationKind,
    step: StepId,
    err: CoreError,
    started_at: Instant,
    on_event: &mut dyn FnMut(UiEvent),
) -> Result<T, CoreError> {
    if err.cancelled {
        on_event(UiEvent::OperationCancelled {
            operation: op.clone(),
        });
    } else {
        on_event(UiEvent::StepFailed {
            step,
            error: err.clone(),
            elapsed_ms: started_at.elapsed().as_millis() as u64,
        });
    }
    Err(err)
}

fn handle_blocking_processes(
    platform: &dyn PlatformOps,
    root: &Path,
    names: &[String],
    op: &OperationKind,
    cancel_flag: &AtomicBool,
    on_event: &mut dyn FnMut(UiEvent),
    ask_process_decision: &mut dyn FnMut(&[ProcessInfo]) -> ProcessDecision,
) -> Result<(), CoreError> {
    if cancel_flag.load(Ordering::Relaxed) {
        on_event(UiEvent::OperationCancelled {
            operation: op.clone(),
        });
        return Err(CoreError::cancelled());
    }

    let procs = platform.find_running_in_root(root, names)?;
    if procs.is_empty() {
        return Ok(());
    }

    on_event(UiEvent::StepStarted {
        step: StepId::CheckProcesses,
        label: "Checking open processes in the folder".to_string(),
    });
    let t0 = Instant::now();
    on_event(UiEvent::ProcessesDetected {
        processes: procs.clone(),
    });

    match ask_process_decision(&procs) {
        ProcessDecision::Cancel => {
            on_event(UiEvent::OperationCancelled {
                operation: op.clone(),
            });
            Err(CoreError::cancelled())
        }
        ProcessDecision::CloseAndContinue => {
            let pids: Vec<u32> = procs.iter().map(|p| p.pid).collect();
            if let Err(err) = platform.stop_processes(&pids, Duration::from_secs(15)) {
                on_event(UiEvent::StepFailed {
                    step: StepId::CheckProcesses,
                    error: err.clone(),
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                });
                return Err(err);
            }
            on_event(UiEvent::StepCompleted {
                step: StepId::CheckProcesses,
                detail: "Processes closed successfully".to_string(),
                elapsed_ms: t0.elapsed().as_millis() as u64,
            });
            Ok(())
        }
    }
}

fn stage_setup_exe(
    setup_dir: &Path,
    download_path: &Path,
    asset_name: &str,
) -> Result<PathBuf, CoreError> {
    fs::create_dir_all(setup_dir).map_err(|e| {
        CoreError::new(
            "Could not prepare the temporary folder for the installer.",
            format!("create_dir_all {}: {e}", setup_dir.display()),
        )
    })?;
    let file_name = Path::new(asset_name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("setup.exe");
    let dest = setup_dir.join(file_name);
    fs::copy(download_path, &dest).map_err(|e| {
        CoreError::new(
            "Could not prepare the downloaded installer.",
            format!("copy {} -> {}: {e}", download_path.display(), dest.display()),
        )
    })?;
    Ok(dest)
}

fn execute_installer_update(
    config: &AppConfig,
    platform: &dyn PlatformOps,
    store: &mut BackupStore,
    app_state: &mut AppState,
    release: &ReleaseInfo,
    setup_path: &Path,
    on_event: &mut dyn FnMut(UiEvent),
) -> Result<String, CoreError> {
    let mode = config.profile.install.installer.mode;
    let silent = mode == InstallerMode::Silent;
    let override_args = config.profile.install.installer.args.trim();
    let args = if override_args.is_empty() {
        let flavor = match config.profile.install.installer.kind {
            InstallerKind::Inno => InstallerFlavor::Inno,
            InstallerKind::Nsis => InstallerFlavor::Nsis,
            InstallerKind::Custom => {
                return Err(CoreError::new(
                    "Enter custom installer arguments containing {folder} in Edit.",
                    "custom installer type without arguments",
                ));
            }
            InstallerKind::Auto => match installer::detect_flavor(setup_path)? {
                Some(flavor) => flavor,
                None => {
                    return Err(CoreError::new(
                        "Could not detect the installer type, so it cannot be directed to the app folder. Open Edit and choose Inno Setup or NSIS, or enter custom arguments containing {folder}.",
                        format!(
                            "installer auto-detection failed for {}",
                            setup_path.display()
                        ),
                    ));
                }
            },
        };
        installer::preset_args(flavor, silent, &config.root)
    } else {
        if !override_args.contains("{folder}") {
            return Err(CoreError::new(
                "The installer arguments must include {folder} so the installer targets the app folder.",
                "installer args override without {folder}",
            ));
        }
        installer::substitute_folder(override_args, &config.root)
    };
    let timeout = silent.then(|| {
        Duration::from_secs(config.profile.install.installer.timeout_secs)
    });

    let mut on_wait = || {
        on_event(UiEvent::StepProgress {
            step: StepId::RunInstaller,
            current_bytes: 0,
            total_bytes: None,
            speed_bps: None,
            detail: match mode {
                InstallerMode::Silent => "Running the installer silently".to_string(),
                InstallerMode::Interactive => {
                    "Complete the installer window; waiting for it to close".to_string()
                }
            },
        });
    };
    let outcome = platform.run_installer(setup_path, &args, timeout, &mut on_wait)?;

    if outcome.timed_out {
        let secs = config.profile.install.installer.timeout_secs;
        return Err(CoreError::new(
            format!("The installer did not finish within {secs} seconds."),
            format!(
                "installer timed out after {secs}s: {}",
                setup_path.display()
            ),
        ));
    }
    let code = outcome.exit_code.ok_or_else(|| {
        CoreError::new(
            "The installer finished without reporting an exit code.",
            format!("missing exit code for {}", setup_path.display()),
        )
    })?;
    let restart = match installer::classify_exit_code(code) {
        InstallerExit::Success => false,
        InstallerExit::SuccessRestartRequired => true,
        InstallerExit::Failure => {
            return Err(CoreError::new(
                format!("The installer failed with exit code {code}."),
                format!("installer exit code {code}: {}", setup_path.display()),
            ));
        }
    };

    verify_installed_version(config, platform, &release.version)?;
    store
        .enforce_retention()
        .map_err(|e| e.with_root_modified(true))?;
    save_installed_tag(app_state, &config.app_dir, release.tag_name.clone())?;

    Ok(if restart {
        "Installer completed; restart the computer to finish the update".to_string()
    } else {
        "Installer completed and installed version verified".to_string()
    })
}

fn verify_installed_version(
    config: &AppConfig,
    platform: &dyn PlatformOps,
    target: &str,
) -> Result<(), CoreError> {
    let Some(exe) = &config.profile.version.exe else {
        return Ok(());
    };
    let path = config.root.join(exe);
    if !path.exists() {
        return Err(CoreError::new(
            format!(
                "Installation could not be verified: {exe} was not found in the app folder ({}). The installer may have ignored the target folder or installed somewhere else.",
                config.root.display()
            ),
            format!("missing {} after the installer finished", path.display()),
        ));
    }
    let installed = platform.read_exe_version(&path);
    let target_version = Version::parse_or_zero(target);
    if !installed.is_zero() && target_version > installed {
        return Err(CoreError::new(
            format!(
                "Installation could not be verified: {} is still v{installed}, expected v{target}. The installer may have ignored the target folder or installed somewhere else.",
                path.display()
            ),
            format!(
                "post-install version mismatch for {}: expected {target}, got {installed}",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn stage_single_exe(
    download_path: &Path,
    staging_dir: &Path,
    exe_rel: Option<&str>,
) -> Result<PathBuf, CoreError> {
    let exe_rel = exe_rel.ok_or_else(|| {
        CoreError::new(
            "The profile does not specify version.exe to install the .exe package.",
            "stage_single_exe: profile.version.exe is None",
        )
    })?;
    let dest = staging_dir.join(exe_rel);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            CoreError::new(
                "Could not prepare the temporary folder for the executable.",
                format!("create_dir_all {}: {e}", parent.display()),
            )
        })?;
    }
    fs::copy(download_path, &dest).map_err(|e| {
        CoreError::new(
            "Could not copy the downloaded executable to the temporary folder.",
            format!("copy {} -> {}: {e}", download_path.display(), dest.display()),
        )
    })?;
    Ok(staging_dir.to_path_buf())
}

fn exclude_from_staging(content_root: &Path, paths: &[String]) -> Result<(), CoreError> {
    for rel in paths {
        let rel = rel.trim();
        if rel.is_empty() || rel == "." {
            continue;
        }
        let path = content_root.join(rel);
        if !path.exists() {
            continue;
        }
        let res = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        res.map_err(|e| {
            CoreError::new(
                format!("Could not exclude {rel} from the temporary package."),
                format!("remove {}: {e}", path.display()),
            )
        })?;
    }
    Ok(())
}

fn has_installed_app_files(root: &Path, preserve: &PreserveRules) -> Result<bool, CoreError> {
    if !root.exists() {
        return Ok(false);
    }
    let entries = fs::read_dir(root).map_err(|e| {
        CoreError::new(
            "Could not read the installation folder.",
            format!("read_dir {}: {e}", root.display()),
        )
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| {
            CoreError::new(
                "Error inspecting the installation folder.",
                format!("read_dir entry: {e}"),
            )
        })?;
        let name = entry.file_name();
        if !preserve.contains(&name.to_string_lossy()) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn clean_root_for_install(root: &Path, preserve: &PreserveRules) -> Result<(), CoreError> {
    let entries = fs::read_dir(root).map_err(|e| {
        CoreError::new(
            "Could not clean the installation folder.",
            format!("read_dir {}: {e}", root.display()),
        )
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|e| {
            CoreError::new(
                "Error listing files during cleanup.",
                format!("read_dir entry: {e}"),
            )
        })?;
        let name = entry.file_name();
        if preserve.contains(&name.to_string_lossy()) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            fs::remove_dir_all(&path).map_err(|e| {
                CoreError::new(
                    "Could not delete an old folder during installation.",
                    format!("remove_dir_all {}: {e}", path.display()),
                )
            })?;
        } else {
            fs::remove_file(&path).map_err(|e| {
                CoreError::new(
                    "Could not delete an old file during installation.",
                    format!("remove_file {}: {e}", path.display()),
                )
            })?;
        }
    }
    Ok(())
}

fn copy_dir_contents(
    src: &Path,
    dst: &Path,
    preserve: &PreserveRules,
    is_root: bool,
) -> Result<(), CoreError> {
    fs::create_dir_all(dst).map_err(|e| {
        CoreError::new(
            "Could not create the destination installation folder.",
            format!("create_dir_all {}: {e}", dst.display()),
        )
    })?;

    let entries = fs::read_dir(src).map_err(|e| {
        CoreError::new(
            "Could not read the new files to install.",
            format!("read_dir {}: {e}", src.display()),
        )
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|e| {
            CoreError::new(
                "Error reading a new file.",
                format!("read_dir entry: {e}"),
            )
        })?;
        let name = entry.file_name();
        if is_root && preserve.contains(&name.to_string_lossy()) {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        if src_path.is_dir() {
            copy_dir_contents(&src_path, &dst_path, preserve, false)?;
        } else {
            fs::copy(&src_path, &dst_path).map_err(|e| {
                CoreError::new(
                    "Could not copy a file to the installation folder.",
                    format!("copy {} -> {}: {e}", src_path.display(), dst_path.display()),
                )
            })?;
        }
    }
    Ok(())
}

type VerifiedFile = (PathBuf, PathBuf, String);

fn backup_verified_files(
    root: &Path,
    rels: &[String],
    temp_dir: &Path,
) -> Result<Vec<VerifiedFile>, CoreError> {
    let mut out = Vec::new();
    for rel in rels {
        let rel = rel.trim();
        if rel.is_empty() || rel == "." {
            continue;
        }
        let src = root.join(rel);
        if !src.is_file() {
            continue;
        }
        if out.is_empty() {
            fs::create_dir_all(temp_dir).map_err(|e| {
                CoreError::new(
                    "Could not create the temporary verification folder.",
                    format!("create_dir_all {}: {e}", temp_dir.display()),
                )
            })?;
        }
        let sha = sha256_file(&src)?;
        let bak = temp_dir.join(format!("{}.bak", out.len()));
        fs::copy(&src, &bak).map_err(|e| {
            CoreError::new(
                format!("Could not back up {rel} before installing."),
                format!("copy {} -> {}: {e}", src.display(), bak.display()),
            )
        })?;
        out.push((PathBuf::from(rel), bak, sha));
    }
    Ok(out)
}

fn verify_or_restore_files(root: &Path, files: &[VerifiedFile]) -> Result<(), CoreError> {
    for (rel, bak, expected_sha) in files {
        let target = root.join(rel);
        let intact = target.is_file()
            && sha256_file(&target)
                .ok()
                .is_some_and(|s| s.eq_ignore_ascii_case(expected_sha));
        if intact {
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CoreError::new(
                    format!("Could not recreate the folder for {}.", rel.display()),
                    format!("create_dir_all {}: {e}", parent.display()),
                )
            })?;
        }
        fs::copy(bak, &target).map_err(|e| {
            CoreError::new(
                format!("Could not restore {} after installation.", rel.display()),
                format!("copy {} -> {}: {e}", bak.display(), target.display()),
            )
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        PlatformOps, TempGuard, backup_verified_files, run_check, run_restore, run_update,
        verify_or_restore_files,
    };
    use crate::apps::AppState;
    use crate::config::AppConfig;
    use crate::profile::{
        InstallMethod, InstallerKind, InstallerMode, VersionSource, test_profile,
    };
    use crate::core::archive::sha256_file;
    use crate::core::events::{
        CoreError, ProcessDecision, ProcessInfo, ReleaseInfo, StepId, UiEvent,
    };
    use crate::core::github::{DownloadProgress, DownloadResult, ReleaseSource};
    use crate::core::installer::InstallerOutcome;
    use crate::core::store::BackupStore;
    use crate::core::version::Version;
    use std::cell::{Cell, RefCell};
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tempfile::TempDir;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    struct FakeReleaseSource {
        release: ReleaseInfo,
        zip_bytes: Vec<u8>,
        fetch_calls: Cell<usize>,
        cancel_on_download: bool,
    }

    impl ReleaseSource for FakeReleaseSource {
        fn fetch_latest(&self) -> Result<ReleaseInfo, CoreError> {
            self.fetch_calls.set(self.fetch_calls.get() + 1);
            Ok(self.release.clone())
        }

        fn download_asset(
            &self,
            _release: &ReleaseInfo,
            dest: &Path,
            cancel_flag: &AtomicBool,
            on_progress: &mut dyn FnMut(DownloadProgress),
        ) -> Result<DownloadResult, CoreError> {
            if self.cancel_on_download {
                cancel_flag.store(true, Ordering::Relaxed);
            }
            if cancel_flag.load(Ordering::Relaxed) {
                return Err(CoreError::cancelled());
            }
            fs::write(dest, &self.zip_bytes).unwrap();
            on_progress(DownloadProgress {
                downloaded_bytes: self.zip_bytes.len() as u64,
                total_bytes: Some(self.zip_bytes.len() as u64),
                speed_bps: Some(1_000_000),
            });
            let sha256 = sha256_file(dest)?;
            Ok(DownloadResult {
                bytes_written: self.zip_bytes.len() as u64,
                sha256,
            })
        }
    }

    struct FakeInstallerCall {
        setup_name: String,
        setup_bytes: Vec<u8>,
        args: String,
        timeout: Option<Duration>,
    }

    struct FakeInstallerScript {
        exit_code: u32,
        timed_out: bool,
        new_version: Option<String>,
    }

    struct FakePlatform {
        processes: RefCell<Vec<ProcessInfo>>,
        stopped_pids: RefCell<Vec<u32>>,
        installer_root: RefCell<Option<PathBuf>>,
        installer_script: RefCell<Option<FakeInstallerScript>>,
        installer_calls: RefCell<Vec<FakeInstallerCall>>,
    }

    impl FakePlatform {
        fn new(processes: Vec<ProcessInfo>) -> Self {
            Self {
                processes: RefCell::new(processes),
                stopped_pids: RefCell::new(Vec::new()),
                installer_root: RefCell::new(None),
                installer_script: RefCell::new(None),
                installer_calls: RefCell::new(Vec::new()),
            }
        }

        fn with_installer(
            self,
            root: &Path,
            exit_code: u32,
            timed_out: bool,
            new_version: Option<&str>,
        ) -> Self {
            *self.installer_root.borrow_mut() = Some(root.to_path_buf());
            *self.installer_script.borrow_mut() = Some(FakeInstallerScript {
                exit_code,
                timed_out,
                new_version: new_version.map(str::to_string),
            });
            self
        }
    }

    impl PlatformOps for FakePlatform {
        fn read_exe_version(&self, exe_path: &Path) -> Version {
            let ver_file = exe_path.parent().unwrap().join("VERSION.txt");
            if let Ok(raw) = fs::read_to_string(ver_file) {
                Version::parse_or_zero(&raw)
            } else {
                Version::ZERO
            }
        }

        fn find_running_in_root(
            &self,
            _root: &Path,
            _names: &[String],
        ) -> Result<Vec<ProcessInfo>, CoreError> {
            Ok(self.processes.borrow().clone())
        }

        fn stop_processes(&self, pids: &[u32], _timeout: Duration) -> Result<(), CoreError> {
            self.stopped_pids.borrow_mut().extend_from_slice(pids);
            self.processes.borrow_mut().clear();
            Ok(())
        }

        fn run_installer(
            &self,
            setup_path: &Path,
            args: &str,
            timeout: Option<Duration>,
            on_wait: &mut dyn FnMut(),
        ) -> Result<InstallerOutcome, CoreError> {
            let script = self.installer_script.borrow_mut().take().ok_or_else(|| {
                CoreError::new("No fake installer script configured.", "FakePlatform")
            })?;
            self.installer_calls.borrow_mut().push(FakeInstallerCall {
                setup_name: setup_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_string(),
                setup_bytes: fs::read(setup_path).unwrap_or_default(),
                args: args.to_string(),
                timeout,
            });
            on_wait();
            if script.timed_out {
                return Ok(InstallerOutcome {
                    exit_code: None,
                    timed_out: true,
                });
            }
            if matches!(script.exit_code, 0 | 3010 | 1641)
                && let Some(version) = script.new_version
                && let Some(root) = self.installer_root.borrow().as_ref()
            {
                fs::write(root.join("VERSION.txt"), version).unwrap();
            }
            Ok(InstallerOutcome {
                exit_code: Some(script.exit_code),
                timed_out: false,
            })
        }
    }

    fn build_package_zip(version: &str, include_user_data: bool) -> (Vec<u8>, String) {
        let tmp = TempDir::new().unwrap();
        let zip_path = tmp.path().join("pkg.zip");
        {
            let file = File::create(&zip_path).unwrap();
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default();
            let prefix = format!("vectorcraft-{version}/");
            zip.add_directory(&prefix, opts).unwrap();
            zip.start_file(format!("{prefix}VectorCraft.exe"), opts).unwrap();
            zip.write_all(format!("exe-{version}").as_bytes()).unwrap();
            zip.start_file(format!("{prefix}VERSION.txt"), opts).unwrap();
            zip.write_all(version.as_bytes()).unwrap();
            if include_user_data {
                zip.add_directory(format!("{prefix}VectorCraftData/"), opts).unwrap();
                zip.start_file(format!("{prefix}VectorCraftData/ui.json"), opts)
                    .unwrap();
                zip.write_all(b"{\"corrupted_by_zip\":true}").unwrap();
            }
            zip.finish().unwrap();
        }
        let sha = sha256_file(&zip_path).unwrap();
        let bytes = fs::read(&zip_path).unwrap();
        (bytes, sha)
    }

    fn make_config(root: &Path, app_dir: &Path) -> AppConfig {
        AppState {
            install_dir: root.to_path_buf(),
            installed_tag: None,
            last_check: None,
        }
        .save(app_dir)
        .unwrap();
        AppConfig {
            root: root.to_path_buf(),
            app_dir: app_dir.to_path_buf(),
            github_token: None,
            profile: test_profile(),
            current_exe_name: Some("vc-updater.exe".to_string()),
        }
    }

    fn make_tag_config(root: &Path, app_dir: &Path, tag_prefix: &str) -> AppConfig {
        let mut config = make_config(root, app_dir);
        config.profile.version.source = VersionSource::Tag;
        config.profile.version.exe = None;
        config.profile.source.tag_prefix = tag_prefix.to_string();
        config
    }

    fn seed_root(root: &Path, version: &str) {
        fs::create_dir_all(root.join("VectorCraftData")).unwrap();
        fs::write(root.join("VectorCraftData/ui.json"), b"{\"theme\":\"dark\"}").unwrap();
        fs::write(root.join("VectorCraft.exe"), format!("exe-{version}")).unwrap();
        fs::write(root.join("VERSION.txt"), version).unwrap();
        fs::write(root.join("vc-updater.exe"), b"updater-bin").unwrap();
    }

    #[test]
    fn normal_update_reuses_cached_release_and_preserves_user_data() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_config(dir.path(), app_dir.path());
        let (zip_bytes, sha) = build_package_zip("1.1.0", true);

        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-windows-x64-portable.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/pkg.zip".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-12T00:00:00Z".to_string(),
        };

        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();

        run_update(
            &config,
            &source,
            &platform,
            false,
            Some(release),
            &cancel,
            &mut |ev| events.push(ev),
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();

        assert_eq!(source.fetch_calls.get(), 0);
        assert_eq!(fs::read_to_string(dir.path().join("VERSION.txt")).unwrap(), "1.1.0");
        assert_eq!(
            fs::read_to_string(dir.path().join("VectorCraftData/ui.json")).unwrap(),
            "{\"theme\":\"dark\"}"
        );
        assert_eq!(
            BackupStore::load_or_init(
                dir.path(),
                &config.profile.id,
                config.profile.backups.keep
            )
            .unwrap()
            .to_state()
            .items
            .len(),
            1
        );
        assert!(events.iter().any(|e| matches!(e, UiEvent::CriticalPhaseEntered)));
        assert!(events.iter().any(|e| matches!(e, UiEvent::CriticalPhaseExited)));
    }

    #[test]
    fn force_reinstall_runs_when_already_up_to_date() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.1.0");
        let config = make_config(dir.path(), app_dir.path());
        let (zip_bytes, sha) = build_package_zip("1.1.0", false);

        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-windows-x64-portable.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/pkg.zip".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-12T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release,
            zip_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();

        let (_rel, avail) = run_check(&config, &source, &platform, &mut |_| {}).unwrap();
        assert!(!avail);

        run_update(
            &config,
            &source,
            &platform,
            true,
            None,
            &cancel,
            &mut |ev| events.push(ev),
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();

        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::StepCompleted {
                step: StepId::InstallAndVerify,
                ..
            }
        )));
    }

    #[test]
    fn invalid_sha256_aborts_with_root_modified_false_and_missing_digest_warns() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_config(dir.path(), app_dir.path());
        let (zip_bytes, _) = build_package_zip("1.1.0", false);

        let bad_release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-windows-x64-portable.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/pkg.zip".to_string(),
            sha256_digest: Some("0000deadbeef".to_string()),
            checked_at: "2026-12-12T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: bad_release.clone(),
            zip_bytes: zip_bytes.clone(),
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        let err = run_update(
            &config,
            &source,
            &platform,
            false,
            Some(bad_release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap_err();
        assert!(!err.root_modified);
        assert_eq!(fs::read_to_string(dir.path().join("VERSION.txt")).unwrap(), "1.0.0");

        let no_digest_release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-windows-x64-portable.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/pkg.zip".to_string(),
            sha256_digest: None,
            checked_at: "2026-12-12T00:00:00Z".to_string(),
        };
        let mut events = Vec::new();
        run_update(
            &config,
            &source,
            &platform,
            false,
            Some(no_digest_release),
            &cancel,
            &mut |ev| events.push(ev),
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::StepWarning {
                step: StepId::VerifyAndExtract,
                ..
            }
        )));
        assert_eq!(fs::read_to_string(dir.path().join("VERSION.txt")).unwrap(), "1.1.0");
    }

    #[test]
    fn blocking_processes_can_be_closed_or_cancelled() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_config(dir.path(), app_dir.path());
        let (zip_bytes, sha) = build_package_zip("1.1.0", false);
        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-windows-x64-portable.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/pkg.zip".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-12T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let proc_info = ProcessInfo {
            name: "VectorCraft.exe".to_string(),
            pid: 4242,
            path: dir.path().join("VectorCraft.exe").display().to_string(),
        };

        let platform_cancel = FakePlatform::new(vec![proc_info.clone()]);
        let cancel = AtomicBool::new(false);
        let err = run_update(
            &config,
            &source,
            &platform_cancel,
            false,
            Some(release.clone()),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::Cancel,
        )
        .unwrap_err();
        assert!(err.cancelled);
        assert!(!err.root_modified);

        let platform_close = FakePlatform::new(vec![proc_info]);
        run_update(
            &config,
            &source,
            &platform_close,
            false,
            Some(release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();
        assert_eq!(*platform_close.stopped_pids.borrow(), vec![4242]);
        assert_eq!(fs::read_to_string(dir.path().join("VERSION.txt")).unwrap(), "1.1.0");
    }

    #[test]
    fn cancel_during_download_cleans_temp_guard() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_config(dir.path(), app_dir.path());
        let (zip_bytes, sha) = build_package_zip("1.1.0", false);
        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-windows-x64-portable.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/pkg.zip".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-12T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: true,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        let err = run_update(
            &config,
            &source,
            &platform,
            false,
            Some(release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap_err();
        assert!(err.cancelled);
        assert!(!err.root_modified);

        let guard_dir: PathBuf;
        {
            let guard = TempGuard::new().unwrap();
            guard_dir = guard.dir().to_path_buf();
            assert!(guard_dir.exists());
        }
        assert!(!guard_dir.exists());
    }

    #[test]
    fn restore_roundtrip_deduplicates_snapshots_and_skips_retention() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_config(dir.path(), app_dir.path());
        let (zip_bytes, sha) = build_package_zip("1.1.0", false);
        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-windows-x64-portable.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/pkg.zip".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-12T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        run_update(
            &config,
            &source,
            &platform,
            false,
            Some(release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("VERSION.txt")).unwrap(), "1.1.0");

        run_restore(
            &config,
            &platform,
            None,
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("VERSION.txt")).unwrap(), "1.0.0");
        let store_after_first = BackupStore::load_or_init(
            dir.path(),
            &config.profile.id,
            config.profile.backups.keep,
        )
        .unwrap();
        assert_eq!(store_after_first.to_state().items.len(), 2);

        run_restore(
            &config,
            &platform,
            None,
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("VERSION.txt")).unwrap(), "1.1.0");
        let store_after_second = BackupStore::load_or_init(
            dir.path(),
            &config.profile.id,
            config.profile.backups.keep,
        )
        .unwrap();
        assert_eq!(store_after_second.to_state().items.len(), 2);
    }

    #[test]
    fn restores_ui_json_if_altered_during_copy_phase() {
        let dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let temp = TempGuard::new().unwrap();
        let verify = vec!["VectorCraftData/ui.json".to_string()];
        let backup = backup_verified_files(dir.path(), &verify, &temp.verify_dir()).unwrap();

        fs::write(dir.path().join("VectorCraftData/ui.json"), b"tampered").unwrap();
        verify_or_restore_files(dir.path(), &backup).unwrap();

        assert_eq!(
            fs::read_to_string(dir.path().join("VectorCraftData/ui.json")).unwrap(),
            "{\"theme\":\"dark\"}"
        );
    }

    #[test]
    fn generic_profile_update_respects_its_own_rules() {
        use crate::profile::{AppProfile, InstallSpec, SourceSpec, VersionSource, VersionSpec};

        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("profiles")).unwrap();
        fs::create_dir_all(root.join("VectorCraftData")).unwrap();
        fs::write(root.join("profiles/user.cfg"), b"user").unwrap();
        fs::write(root.join("VectorCraftData/ui.json"), b"{}").unwrap();
        fs::write(root.join("settings.ini"), b"mine").unwrap();
        fs::write(root.join("old.txt"), b"old").unwrap();
        fs::write(root.join("demo.exe"), b"exe-1.0.0").unwrap();
        fs::write(root.join("VERSION.txt"), b"1.0.0").unwrap();

        let pkg_dir = TempDir::new().unwrap();
        let zip_path = pkg_dir.path().join("demo.zip");
        {
            let mut zip = ZipWriter::new(File::create(&zip_path).unwrap());
            let opts = SimpleFileOptions::default();
            for (name, data) in [
                ("demo-1.1.0/demo.exe", "exe-1.1.0"),
                ("demo-1.1.0/VERSION.txt", "1.1.0"),
                ("demo-1.1.0/settings.ini", "shipped"),
                ("demo-1.1.0/profiles/default.cfg", "shipped"),
                ("demo-1.1.0/bundled-extra/x.txt", "shipped"),
            ] {
                zip.start_file(name, opts).unwrap();
                zip.write_all(data.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        let zip_bytes = fs::read(&zip_path).unwrap();
        let sha = sha256_file(&zip_path).unwrap();

        let app_dir = TempDir::new().unwrap();
        let mut config = make_config(root, app_dir.path());
        config.profile = AppProfile {
            schema: Some(1),
            id: "demo".to_string(),
            name: "Demo".to_string(),
            source: SourceSpec {
                repo: "acme/demo".to_string(),
                asset: "demo-{version}.zip".to_string(),
                tag_prefix: "v".to_string(),
                prerelease: false,
            },
            install: InstallSpec {
                preserve: vec!["profiles".to_string()],
                exclude_from_package: vec!["profiles".to_string(), "bundled-extra".to_string()],
                verify_unchanged: vec!["settings.ini".to_string()],
                ..Default::default()
            },
            version: VersionSpec {
                source: VersionSource::Exe,
                exe: Some("demo.exe".to_string()),
            },
            processes: vec![],
            backups: Default::default(),
        };

        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "demo-1.1.0.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/demo.zip".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        run_update(
            &config,
            &source,
            &platform,
            false,
            Some(release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();

        assert_eq!(fs::read_to_string(root.join("VERSION.txt")).unwrap(), "1.1.0");
        assert_eq!(fs::read_to_string(root.join("profiles/user.cfg")).unwrap(), "user");
        assert!(!root.join("profiles/default.cfg").exists());
        assert!(!root.join("bundled-extra").exists());
        assert_eq!(fs::read_to_string(root.join("settings.ini")).unwrap(), "mine");
        assert!(!root.join("VectorCraftData").exists());
        assert!(!root.join("old.txt").exists());
    }

    #[test]
    fn tag_profile_starts_at_zero_updates_state_and_check_becomes_up_to_date() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        let config = make_tag_config(dir.path(), app_dir.path(), "v");
        let (zip_bytes, sha) = build_package_zip("1.1.0", false);

        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-windows-x64-portable.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/pkg.zip".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        let (_rel, avail_before) = run_check(&config, &source, &platform, &mut |_| {}).unwrap();
        assert!(avail_before);

        run_update(
            &config,
            &source,
            &platform,
            false,
            Some(release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();

        let state = AppState::load(app_dir.path()).unwrap();
        assert_eq!(state.installed_tag.as_deref(), Some("v1.1.0"));

        let (_rel, avail_after) = run_check(&config, &source, &platform, &mut |_| {}).unwrap();
        assert!(!avail_after);
    }

    #[test]
    fn restore_with_tag_profile_sets_installed_tag_from_prefix_and_snapshot_version() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_tag_config(dir.path(), app_dir.path(), "rel-");
        AppState {
            install_dir: dir.path().to_path_buf(),
            installed_tag: Some("rel-1.0.0".to_string()),
            last_check: None,
        }
        .save(app_dir.path())
        .unwrap();

        let (zip_bytes, sha) = build_package_zip("1.1.0", false);
        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "rel-1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-windows-x64-portable.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/pkg.zip".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        run_update(
            &config,
            &source,
            &platform,
            false,
            Some(release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();
        assert_eq!(
            AppState::load(app_dir.path()).unwrap().installed_tag.as_deref(),
            Some("rel-1.1.0")
        );

        run_restore(
            &config,
            &platform,
            None,
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();

        let state = AppState::load(app_dir.path()).unwrap();
        assert_eq!(state.installed_tag.as_deref(), Some("rel-1.0.0"));
        let (_rel, avail) = run_check(&config, &source, &platform, &mut |_| {}).unwrap();
        assert!(avail);
    }

    #[test]
    fn run_check_writes_last_check_and_ignores_state_errors() {
        use time::OffsetDateTime;
        use time::format_description::well_known::Rfc3339;

        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_config(dir.path(), app_dir.path());
        let (zip_bytes, sha) = build_package_zip("1.1.0", false);

        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-windows-x64-portable.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/pkg.zip".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release,
            zip_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);

        assert!(AppState::load(app_dir.path()).unwrap().last_check.is_none());
        let (_rel, avail) = run_check(&config, &source, &platform, &mut |_| {}).unwrap();
        assert!(avail);

        let saved = AppState::load(app_dir.path()).unwrap();
        let ts = saved.last_check.expect("last_check should be set");
        assert!(OffsetDateTime::parse(&ts, &Rfc3339).is_ok());

        fs::write(app_dir.path().join("state.json"), b"{corrupt").unwrap();
        assert!(run_check(&config, &source, &platform, &mut |_| {}).is_ok());
    }

    #[test]
    fn corrupt_state_aborts_update_leaving_root_intact() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_config(dir.path(), app_dir.path());
        fs::write(app_dir.path().join("state.json"), b"{corrupt").unwrap();

        let (zip_bytes, sha) = build_package_zip("1.1.0", false);
        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-windows-x64-portable.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/pkg.zip".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        let err = run_update(
            &config,
            &source,
            &platform,
            false,
            Some(release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap_err();
        assert!(!err.root_modified);
        assert_eq!(fs::read_to_string(dir.path().join("VERSION.txt")).unwrap(), "1.0.0");
        assert_eq!(
            fs::read_to_string(dir.path().join("VectorCraft.exe")).unwrap(),
            "exe-1.0.0"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("VectorCraftData/ui.json")).unwrap(),
            "{\"theme\":\"dark\"}"
        );
    }

    fn make_exe_config(root: &Path, app_dir: &Path, version_exe: &str) -> AppConfig {
        use crate::profile::{AppProfile, InstallSpec, SourceSpec, VersionSource, VersionSpec};

        let mut config = make_config(root, app_dir);
        config.profile = AppProfile {
            schema: Some(1),
            id: "demo-exe".to_string(),
            name: "Demo Exe".to_string(),
            source: SourceSpec {
                repo: "acme/demo-exe".to_string(),
                asset: "tool-{version}.exe".to_string(),
                tag_prefix: "v".to_string(),
                prerelease: false,
            },
            install: InstallSpec {
                preserve: vec!["Data".to_string()],
                exclude_from_package: vec![],
                verify_unchanged: vec![],
                ..Default::default()
            },
            version: VersionSpec {
                source: VersionSource::Tag,
                exe: Some(version_exe.to_string()),
            },
            processes: vec![],
            backups: Default::default(),
        };
        config
    }

    fn sha256_bytes(bytes: &[u8]) -> String {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("payload.bin");
        fs::write(&path, bytes).unwrap();
        sha256_file(&path).unwrap()
    }

    #[test]
    fn exe_update_installs_downloaded_bytes_as_version_exe_and_preserves_data() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join("Data/user.txt"), b"keep").unwrap();
        fs::write(root.join("tool.exe"), b"old-exe").unwrap();
        fs::write(root.join("obsolete.txt"), b"remove-me").unwrap();

        let config = make_exe_config(root, app_dir.path(), "tool.exe");
        let exe_bytes = b"MZ-new-tool-1.1.0".to_vec();
        let sha = sha256_bytes(&exe_bytes);
        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "Setup-1.1.0.EXE".to_string(),
            asset_size_bytes: exe_bytes.len() as u64,
            download_url: "https://example.invalid/Setup-1.1.0.EXE".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes: exe_bytes.clone(),
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        run_update(
            &config,
            &source,
            &platform,
            false,
            Some(release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();

        assert_eq!(fs::read(root.join("tool.exe")).unwrap(), exe_bytes);
        assert_eq!(fs::read(root.join("Data/user.txt")).unwrap(), b"keep");
        assert!(!root.join("obsolete.txt").exists());
        assert_eq!(
            AppState::load(app_dir.path()).unwrap().installed_tag.as_deref(),
            Some("v1.1.0")
        );
    }

    #[test]
    fn exe_update_creates_subfolders_when_version_exe_is_nested() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        let root = dir.path();
        let config = make_exe_config(root, app_dir.path(), "bin/tool.exe");
        let exe_bytes = b"MZ-nested-1.1.0".to_vec();
        let sha = sha256_bytes(&exe_bytes);
        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "tool-1.1.0.exe".to_string(),
            asset_size_bytes: exe_bytes.len() as u64,
            download_url: "https://example.invalid/tool.exe".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes: exe_bytes.clone(),
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        run_update(
            &config,
            &source,
            &platform,
            false,
            Some(release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();

        assert_eq!(fs::read(root.join("bin/tool.exe")).unwrap(), exe_bytes);
    }

    #[test]
    fn exe_update_invalid_sha256_aborts_without_modifying_root() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join("Data/user.txt"), b"keep").unwrap();
        fs::write(root.join("tool.exe"), b"old-exe").unwrap();

        let config = make_exe_config(root, app_dir.path(), "tool.exe");
        let exe_bytes = b"MZ-tampered".to_vec();
        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "tool-1.1.0.exe".to_string(),
            asset_size_bytes: exe_bytes.len() as u64,
            download_url: "https://example.invalid/tool.exe".to_string(),
            sha256_digest: Some("0000deadbeef".to_string()),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes: exe_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        let err = run_update(
            &config,
            &source,
            &platform,
            false,
            Some(release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap_err();

        assert!(!err.root_modified);
        assert_eq!(fs::read(root.join("tool.exe")).unwrap(), b"old-exe");
        assert_eq!(fs::read(root.join("Data/user.txt")).unwrap(), b"keep");
    }

    #[test]
    fn exe_restore_recovers_previous_tool_exe() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join("Data/user.txt"), b"keep").unwrap();
        fs::write(root.join("tool.exe"), b"old-exe-1.0.0").unwrap();

        let config = make_exe_config(root, app_dir.path(), "tool.exe");
        AppState {
            install_dir: root.to_path_buf(),
            installed_tag: Some("v1.0.0".to_string()),
            last_check: None,
        }
        .save(app_dir.path())
        .unwrap();

        let exe_bytes = b"MZ-new-tool-1.1.0".to_vec();
        let sha = sha256_bytes(&exe_bytes);
        let release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "tool-1.1.0.exe".to_string(),
            asset_size_bytes: exe_bytes.len() as u64,
            download_url: "https://example.invalid/tool.exe".to_string(),
            sha256_digest: Some(sha),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        };
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes: exe_bytes.clone(),
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        run_update(
            &config,
            &source,
            &platform,
            false,
            Some(release),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();
        assert_eq!(fs::read(root.join("tool.exe")).unwrap(), exe_bytes);

        run_restore(
            &config,
            &platform,
            None,
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();

        assert_eq!(fs::read(root.join("tool.exe")).unwrap(), b"old-exe-1.0.0");
        assert_eq!(fs::read(root.join("Data/user.txt")).unwrap(), b"keep");
        assert_eq!(
            AppState::load(app_dir.path()).unwrap().installed_tag.as_deref(),
            Some("v1.0.0")
        );
    }

    #[test]
    fn fixed_name_exe_installs_from_empty_folder_and_backs_up_on_second_update() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        let root = dir.path();
        let mut config = make_exe_config(root, app_dir.path(), "tool.exe");
        config.profile.source.asset = "tool.exe".to_string();
        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);
        let snapshots = || {
            BackupStore::load_or_init(root, &config.profile.id, config.profile.backups.keep)
                .unwrap()
                .to_state()
                .items
        };

        for version in ["1.1.0", "1.2.0"] {
            let bytes = format!("MZ-tool-{version}").into_bytes();
            let release = ReleaseInfo {
                version: version.to_string(),
                tag_name: format!("v{version}"),
                asset_name: "tool.exe".to_string(),
                asset_size_bytes: bytes.len() as u64,
                download_url: "https://example.invalid/tool.exe".to_string(),
                sha256_digest: Some(sha256_bytes(&bytes)),
                checked_at: "2026-12-18T00:00:00Z".to_string(),
            };
            let source = FakeReleaseSource {
                release: release.clone(),
                zip_bytes: bytes.clone(),
                fetch_calls: Cell::new(0),
                cancel_on_download: false,
            };
            run_update(
                &config,
                &source,
                &platform,
                false,
                Some(release),
                &cancel,
                &mut |_| {},
                &mut |_| ProcessDecision::CloseAndContinue,
            )
            .unwrap();

            assert_eq!(fs::read(root.join("tool.exe")).unwrap(), bytes);
            assert_eq!(
                AppState::load(app_dir.path()).unwrap().installed_tag,
                Some(format!("v{version}"))
            );
            if version == "1.1.0" {
                assert!(snapshots().is_empty());
            }
        }

        let items = snapshots();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].version, "1.1.0");
    }

    #[test]
    fn exit_criteria_two_isolated_apps_zip_and_exe_stay_independent() {
        let zip_root_dir = TempDir::new().unwrap();
        let zip_app_dir = TempDir::new().unwrap();
        let zip_root = zip_root_dir.path();
        seed_root(zip_root, "1.0.0");

        let mut zip_config = make_tag_config(zip_root, zip_app_dir.path(), "v");
        zip_config.profile.id = "demo-zip".to_string();
        zip_config.profile.name = "Demo Zip".to_string();
        zip_config.profile.source.repo = "acme/demo-zip".to_string();
        zip_config.profile.source.asset = "demo-{version}.zip".to_string();
        AppState {
            install_dir: zip_root.to_path_buf(),
            installed_tag: Some("v1.0.0".to_string()),
            last_check: None,
        }
        .save(zip_app_dir.path())
        .unwrap();

        let exe_root_dir = TempDir::new().unwrap();
        let exe_app_dir = TempDir::new().unwrap();
        let exe_root = exe_root_dir.path();
        fs::create_dir_all(exe_root.join("Data")).unwrap();
        fs::write(exe_root.join("Data/user.txt"), b"keep-exe-data").unwrap();
        fs::write(exe_root.join("tool.exe"), b"old-exe-1.0.0").unwrap();

        let exe_config = make_exe_config(exe_root, exe_app_dir.path(), "tool.exe");
        AppState {
            install_dir: exe_root.to_path_buf(),
            installed_tag: Some("v1.0.0".to_string()),
            last_check: None,
        }
        .save(exe_app_dir.path())
        .unwrap();

        let (zip_bytes, zip_sha) = build_package_zip("1.1.0", true);
        let zip_release = ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "demo-1.1.0.zip".to_string(),
            asset_size_bytes: zip_bytes.len() as u64,
            download_url: "https://example.invalid/demo-1.1.0.zip".to_string(),
            sha256_digest: Some(zip_sha),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        };
        let zip_source = FakeReleaseSource {
            release: zip_release.clone(),
            zip_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };

        let exe_bytes = b"MZ-new-tool-2.0.0".to_vec();
        let exe_sha = sha256_bytes(&exe_bytes);
        let exe_release = ReleaseInfo {
            version: "2.0.0".to_string(),
            tag_name: "v2.0.0".to_string(),
            asset_name: "tool-2.0.0.exe".to_string(),
            asset_size_bytes: exe_bytes.len() as u64,
            download_url: "https://example.invalid/tool-2.0.0.exe".to_string(),
            sha256_digest: Some(exe_sha),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        };
        let exe_source = FakeReleaseSource {
            release: exe_release.clone(),
            zip_bytes: exe_bytes.clone(),
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };

        let platform = FakePlatform::new(vec![]);
        let cancel = AtomicBool::new(false);

        let backups_snapshot = |root: &Path| -> Option<Vec<(String, Vec<u8>)>> {
            let dir = root.join(".craft-updater-backups");
            if !dir.exists() {
                return None;
            }
            let mut entries: Vec<(String, Vec<u8>)> = fs::read_dir(&dir)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let bytes = fs::read(entry.path()).unwrap();
                    (name, bytes)
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Some(entries)
        };

        let assert_zip_intact = |expected_exe: &[u8],
                                 expected_ver: &[u8],
                                 expected_state: &str,
                                 expected_backups: &Option<Vec<(String, Vec<u8>)>>| {
            assert_eq!(fs::read(zip_root.join("VectorCraft.exe")).unwrap(), expected_exe);
            assert_eq!(fs::read(zip_root.join("VERSION.txt")).unwrap(), expected_ver);
            assert_eq!(
                fs::read(zip_root.join("VectorCraftData/ui.json")).unwrap(),
                b"{\"theme\":\"dark\"}"
            );
            assert_eq!(
                fs::read_to_string(zip_app_dir.path().join("state.json")).unwrap(),
                expected_state
            );
            assert_eq!(&backups_snapshot(zip_root), expected_backups);
        };

        let assert_exe_intact = |expected_tool: &[u8],
                                 expected_state: &str,
                                 expected_backups: &Option<Vec<(String, Vec<u8>)>>| {
            assert_eq!(fs::read(exe_root.join("tool.exe")).unwrap(), expected_tool);
            assert_eq!(fs::read(exe_root.join("Data/user.txt")).unwrap(), b"keep-exe-data");
            assert_eq!(
                fs::read_to_string(exe_app_dir.path().join("state.json")).unwrap(),
                expected_state
            );
            assert_eq!(&backups_snapshot(exe_root), expected_backups);
        };

        // 1. Chequeo de demo-zip: demo-exe intacta.
        let exe_state_before = fs::read_to_string(exe_app_dir.path().join("state.json")).unwrap();
        let exe_backups_before = backups_snapshot(exe_root);
        let (zip_checked, zip_avail) =
            run_check(&zip_config, &zip_source, &platform, &mut |_| {}).unwrap();
        assert!(zip_avail);
        assert_eq!(zip_checked.tag_name, "v1.1.0");
        let zip_state = AppState::load(zip_app_dir.path()).unwrap();
        assert!(zip_state.last_check.is_some());
        assert_eq!(zip_state.installed_tag.as_deref(), Some("v1.0.0"));
        assert_exe_intact(b"old-exe-1.0.0", &exe_state_before, &exe_backups_before);

        // 2. Chequeo de demo-exe: demo-zip intacta.
        let zip_state_before = fs::read_to_string(zip_app_dir.path().join("state.json")).unwrap();
        let zip_backups_before = backups_snapshot(zip_root);
        let (exe_checked, exe_avail) =
            run_check(&exe_config, &exe_source, &platform, &mut |_| {}).unwrap();
        assert!(exe_avail);
        assert_eq!(exe_checked.tag_name, "v2.0.0");
        let exe_state = AppState::load(exe_app_dir.path()).unwrap();
        assert!(exe_state.last_check.is_some());
        assert_eq!(exe_state.installed_tag.as_deref(), Some("v1.0.0"));
        assert_zip_intact(
            b"exe-1.0.0",
            b"1.0.0",
            &zip_state_before,
            &zip_backups_before,
        );

        // 3. Actualización de demo-zip: demo-exe intacta.
        let exe_state_before = fs::read_to_string(exe_app_dir.path().join("state.json")).unwrap();
        let exe_backups_before = backups_snapshot(exe_root);
        run_update(
            &zip_config,
            &zip_source,
            &platform,
            false,
            Some(zip_checked),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();
        assert_eq!(fs::read(zip_root.join("VectorCraft.exe")).unwrap(), b"exe-1.1.0");
        assert_eq!(fs::read(zip_root.join("VERSION.txt")).unwrap(), b"1.1.0");
        assert_eq!(
            fs::read(zip_root.join("VectorCraftData/ui.json")).unwrap(),
            b"{\"theme\":\"dark\"}"
        );
        assert_eq!(
            AppState::load(zip_app_dir.path()).unwrap().installed_tag.as_deref(),
            Some("v1.1.0")
        );
        let zip_snaps = BackupStore::load_or_init(
            zip_root,
            &zip_config.profile.id,
            zip_config.profile.backups.keep,
        )
        .unwrap()
        .to_state()
        .items;
        assert_eq!(zip_snaps.len(), 1);
        assert!(zip_snaps.iter().all(|s| s.id.starts_with("demo-zip-")));
        assert_exe_intact(b"old-exe-1.0.0", &exe_state_before, &exe_backups_before);

        // 4. Actualización de demo-exe: demo-zip intacta.
        let zip_state_before = fs::read_to_string(zip_app_dir.path().join("state.json")).unwrap();
        let zip_backups_before = backups_snapshot(zip_root);
        run_update(
            &exe_config,
            &exe_source,
            &platform,
            false,
            Some(exe_checked),
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();
        assert_eq!(fs::read(exe_root.join("tool.exe")).unwrap(), exe_bytes);
        assert_eq!(fs::read(exe_root.join("Data/user.txt")).unwrap(), b"keep-exe-data");
        assert_eq!(
            AppState::load(exe_app_dir.path()).unwrap().installed_tag.as_deref(),
            Some("v2.0.0")
        );
        let exe_snaps = BackupStore::load_or_init(
            exe_root,
            &exe_config.profile.id,
            exe_config.profile.backups.keep,
        )
        .unwrap()
        .to_state()
        .items;
        assert_eq!(exe_snaps.len(), 1);
        assert!(exe_snaps.iter().all(|s| s.id.starts_with("demo-exe-")));
        assert_zip_intact(
            b"exe-1.1.0",
            b"1.1.0",
            &zip_state_before,
            &zip_backups_before,
        );

        // 5. Restauración de demo-exe: demo-zip intacta.
        let zip_state_before = fs::read_to_string(zip_app_dir.path().join("state.json")).unwrap();
        let zip_backups_before = backups_snapshot(zip_root);
        run_restore(
            &exe_config,
            &platform,
            None,
            &cancel,
            &mut |_| {},
            &mut |_| ProcessDecision::CloseAndContinue,
        )
        .unwrap();
        assert_eq!(fs::read(exe_root.join("tool.exe")).unwrap(), b"old-exe-1.0.0");
        assert_eq!(fs::read(exe_root.join("Data/user.txt")).unwrap(), b"keep-exe-data");
        assert_eq!(
            AppState::load(exe_app_dir.path()).unwrap().installed_tag.as_deref(),
            Some("v1.0.0")
        );
        let exe_snaps_after_restore = BackupStore::load_or_init(
            exe_root,
            &exe_config.profile.id,
            exe_config.profile.backups.keep,
        )
        .unwrap()
        .to_state()
        .items;
        assert_eq!(exe_snaps_after_restore.len(), 2);
        assert!(
            exe_snaps_after_restore
                .iter()
                .all(|s| s.id.starts_with("demo-exe-"))
        );
        assert_zip_intact(
            b"exe-1.1.0",
            b"1.1.0",
            &zip_state_before,
            &zip_backups_before,
        );
    }

    fn make_installer_config(
        root: &Path,
        app_dir: &Path,
        mode: InstallerMode,
        args: &str,
    ) -> AppConfig {
        let mut config = make_config(root, app_dir);
        config.profile.source.asset = "vectorcraft-{version}-setup.exe".to_string();
        config.profile.version.source = VersionSource::Exe;
        config.profile.version.exe = Some("VectorCraft.exe".to_string());
        config.profile.install.method = InstallMethod::Installer;
        config.profile.install.installer.kind = InstallerKind::Inno;
        config.profile.install.installer.mode = mode;
        config.profile.install.installer.args = args.to_string();
        config.profile.install.installer.timeout_secs = 30;
        config
    }

    fn installer_release(setup_bytes: &[u8]) -> ReleaseInfo {
        ReleaseInfo {
            version: "1.1.0".to_string(),
            tag_name: "v1.1.0".to_string(),
            asset_name: "vectorcraft-1.1.0-setup.exe".to_string(),
            asset_size_bytes: setup_bytes.len() as u64,
            download_url: "https://example.invalid/vectorcraft-1.1.0-setup.exe".to_string(),
            sha256_digest: Some(sha256_bytes(setup_bytes)),
            checked_at: "2026-12-16T00:00:00Z".to_string(),
        }
    }

    fn run_installer_update(
        config: &AppConfig,
        platform: &FakePlatform,
        setup_bytes: Vec<u8>,
        events: &mut Vec<UiEvent>,
    ) -> Result<(), CoreError> {
        let release = installer_release(&setup_bytes);
        let source = FakeReleaseSource {
            release: release.clone(),
            zip_bytes: setup_bytes,
            fetch_calls: Cell::new(0),
            cancel_on_download: false,
        };
        let cancel = AtomicBool::new(false);
        run_update(
            config,
            &source,
            platform,
            false,
            Some(release),
            &cancel,
            &mut |ev| events.push(ev),
            &mut |_| ProcessDecision::CloseAndContinue,
        )
    }

    #[test]
    fn installer_update_runs_setup_with_folder_placeholder_and_verifies_version() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_installer_config(
            dir.path(),
            app_dir.path(),
            InstallerMode::Silent,
            "",
        );
        let setup_bytes = b"MZ-fake-setup-1.1.0".to_vec();
        let platform =
            FakePlatform::new(vec![]).with_installer(dir.path(), 0, false, Some("1.1.0"));
        let mut events = Vec::new();

        run_installer_update(
            &config,
            &platform,
            setup_bytes.clone(),
            &mut events,
        )
        .unwrap();

        let calls = platform.installer_calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].setup_name, "vectorcraft-1.1.0-setup.exe");
        assert_eq!(calls[0].setup_bytes, setup_bytes);
        assert_eq!(
            calls[0].args,
            format!(
                "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=\"{}\" /MERGETASKS=\"!desktopicon\"",
                dir.path().display()
            )
        );
        assert_eq!(calls[0].timeout, Some(Duration::from_secs(30)));
        drop(calls);

        assert_eq!(fs::read_to_string(dir.path().join("VERSION.txt")).unwrap(), "1.1.0");
        assert_eq!(
            fs::read_to_string(dir.path().join("VectorCraftData/ui.json")).unwrap(),
            "{\"theme\":\"dark\"}"
        );
        assert_eq!(
            AppState::load(app_dir.path()).unwrap().installed_tag.as_deref(),
            Some("v1.1.0")
        );
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::StepStarted {
                step: StepId::RunInstaller,
                ..
            }
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::StepCompleted {
                step: StepId::RunInstaller,
                ..
            }
        )));
        assert!(!events.iter().any(|e| matches!(
            e,
            UiEvent::StepStarted {
                step: StepId::InstallAndVerify,
                ..
            }
        )));
        assert!(events.iter().any(|e| matches!(e, UiEvent::CriticalPhaseEntered)));
        assert!(events.iter().any(|e| matches!(e, UiEvent::CriticalPhaseExited)));
        let backups = BackupStore::load_or_init(
            dir.path(),
            &config.profile.id,
            config.profile.backups.keep,
        )
        .unwrap();
        assert_eq!(backups.to_state().items.len(), 1);
    }

    #[test]
    fn installer_interactive_update_passes_the_folder_without_timeout() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_installer_config(
            dir.path(),
            app_dir.path(),
            InstallerMode::Interactive,
            "",
        );
        let platform =
            FakePlatform::new(vec![]).with_installer(dir.path(), 0, false, Some("1.1.0"));
        let mut events = Vec::new();

        run_installer_update(
            &config,
            &platform,
            b"MZ-setup".to_vec(),
            &mut events,
        )
        .unwrap();

        let calls = platform.installer_calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args, format!("/DIR=\"{}\"", dir.path().display()));
        assert_eq!(calls[0].timeout, None);
    }

    #[test]
    fn installer_failure_exit_code_keeps_old_version_and_does_not_mark_tag() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_installer_config(
            dir.path(),
            app_dir.path(),
            InstallerMode::Silent,
            "",
        );
        let platform = FakePlatform::new(vec![]).with_installer(dir.path(), 5, false, None);
        let mut events = Vec::new();

        let err = run_installer_update(
            &config,
            &platform,
            b"MZ-setup".to_vec(),
            &mut events,
        )
        .unwrap_err();

        assert!(err.user_message.contains("exit code 5"), "{}", err.user_message);
        assert_eq!(fs::read_to_string(dir.path().join("VERSION.txt")).unwrap(), "1.0.0");
        assert_eq!(AppState::load(app_dir.path()).unwrap().installed_tag, None);
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::StepFailed {
                step: StepId::RunInstaller,
                ..
            }
        )));
    }

    #[test]
    fn installer_restart_exit_code_is_success_with_reminder() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_installer_config(
            dir.path(),
            app_dir.path(),
            InstallerMode::Silent,
            "",
        );
        let platform =
            FakePlatform::new(vec![]).with_installer(dir.path(), 3010, false, Some("1.1.0"));
        let mut events = Vec::new();

        run_installer_update(
            &config,
            &platform,
            b"MZ-setup".to_vec(),
            &mut events,
        )
        .unwrap();

        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::StepCompleted {
                step: StepId::RunInstaller,
                detail,
                ..
            } if detail.contains("restart")
        )));
        assert_eq!(
            AppState::load(app_dir.path()).unwrap().installed_tag.as_deref(),
            Some("v1.1.0")
        );
    }

    #[test]
    fn installer_stale_version_fails_verification_without_marking_tag() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_installer_config(
            dir.path(),
            app_dir.path(),
            InstallerMode::Silent,
            "",
        );
        let platform = FakePlatform::new(vec![]).with_installer(dir.path(), 0, false, None);
        let mut events = Vec::new();

        let err = run_installer_update(
            &config,
            &platform,
            b"MZ-setup".to_vec(),
            &mut events,
        )
        .unwrap_err();

        assert!(
            err.user_message.contains("could not be verified")
                && err.user_message.contains("1.0.0"),
            "{}",
            err.user_message
        );
        assert_eq!(AppState::load(app_dir.path()).unwrap().installed_tag, None);
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::StepFailed {
                step: StepId::RunInstaller,
                ..
            }
        )));
    }

    #[test]
    fn installer_timeout_reports_error_without_marking_tag() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let config = make_installer_config(
            dir.path(),
            app_dir.path(),
            InstallerMode::Silent,
            "",
        );
        let platform = FakePlatform::new(vec![]).with_installer(dir.path(), 0, true, None);
        let mut events = Vec::new();

        let err = run_installer_update(
            &config,
            &platform,
            b"MZ-setup".to_vec(),
            &mut events,
        )
        .unwrap_err();

        assert!(
            err.user_message.contains("did not finish within 30 seconds"),
            "{}",
            err.user_message
        );
        assert_eq!(AppState::load(app_dir.path()).unwrap().installed_tag, None);
    }

    #[test]
    fn installer_auto_detection_uses_the_inno_preset() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let mut config =
            make_installer_config(dir.path(), app_dir.path(), InstallerMode::Silent, "");
        config.profile.install.installer.kind = InstallerKind::Auto;
        let platform =
            FakePlatform::new(vec![]).with_installer(dir.path(), 0, false, Some("1.1.0"));
        let mut events = Vec::new();

        run_installer_update(
            &config,
            &platform,
            b"MZ-fake Inno Setup Setup Data (6.5.0)".to_vec(),
            &mut events,
        )
        .unwrap();

        let calls = platform.installer_calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].args,
            format!(
                "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=\"{}\" /MERGETASKS=\"!desktopicon\"",
                dir.path().display()
            )
        );
    }

    #[test]
    fn installer_unknown_type_fails_before_running() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let mut config =
            make_installer_config(dir.path(), app_dir.path(), InstallerMode::Silent, "");
        config.profile.install.installer.kind = InstallerKind::Auto;
        let platform =
            FakePlatform::new(vec![]).with_installer(dir.path(), 0, false, Some("1.1.0"));
        let mut events = Vec::new();

        let err = run_installer_update(
            &config,
            &platform,
            b"MZ-custom bootstrapper".to_vec(),
            &mut events,
        )
        .unwrap_err();

        assert!(
            err.user_message.contains("Could not detect the installer type"),
            "{}",
            err.user_message
        );
        assert!(platform.installer_calls.borrow().is_empty());
        assert_eq!(AppState::load(app_dir.path()).unwrap().installed_tag, None);
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::StepFailed {
                step: StepId::RunInstaller,
                ..
            }
        )));
    }

    #[test]
    fn installer_arguments_override_must_include_the_folder_placeholder() {
        let dir = TempDir::new().unwrap();
        let app_dir = TempDir::new().unwrap();
        seed_root(dir.path(), "1.0.0");
        let bad = make_installer_config(dir.path(), app_dir.path(), InstallerMode::Silent, "/S");
        let platform =
            FakePlatform::new(vec![]).with_installer(dir.path(), 0, false, Some("1.1.0"));
        let mut events = Vec::new();
        let err = run_installer_update(&bad, &platform, b"MZ-setup".to_vec(), &mut events)
            .unwrap_err();
        assert!(
            err.user_message.contains("must include {folder}"),
            "{}",
            err.user_message
        );
        assert!(platform.installer_calls.borrow().is_empty());

        let custom = make_installer_config(
            dir.path(),
            app_dir.path(),
            InstallerMode::Silent,
            "/CUSTOM /TARGET=\"{folder}\"",
        );
        *platform.installer_script.borrow_mut() = Some(FakeInstallerScript {
            exit_code: 0,
            timed_out: false,
            new_version: Some("1.1.0".to_string()),
        });
        run_installer_update(&custom, &platform, b"MZ-setup".to_vec(), &mut events).unwrap();
        let calls = platform.installer_calls.borrow();
        assert_eq!(
            calls[0].args,
            format!("/CUSTOM /TARGET=\"{}\"", dir.path().display())
        );
    }
}
