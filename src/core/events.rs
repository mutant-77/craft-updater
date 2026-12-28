use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreError {
    pub user_message: String,
    pub tech_detail: String,
    pub cancelled: bool,
    pub root_modified: bool,
}

impl CoreError {
    pub fn new(user_message: impl Into<String>, tech_detail: impl Into<String>) -> Self {
        Self {
            user_message: user_message.into(),
            tech_detail: tech_detail.into(),
            cancelled: false,
            root_modified: false,
        }
    }

    pub fn cancelled() -> Self {
        Self {
            user_message: "Operation cancelled by the user.".to_string(),
            tech_detail: "Operation cancelled via cancel_flag".to_string(),
            cancelled: true,
            root_modified: false,
        }
    }

    pub fn with_root_modified(mut self, modified: bool) -> Self {
        self.root_modified = modified;
        self
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.user_message, self.tech_detail)
    }
}

impl std::error::Error for CoreError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub asset_name: String,
    pub asset_size_bytes: u64,
    pub download_url: String,
    pub sha256_digest: Option<String>,
    pub checked_at: String,
    #[serde(default)]
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub name: String,
    pub pid: u32,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackupReason {
    PreUpdate,
    PreRestore,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupSummary {
    pub id: String,
    pub version: String,
    pub saved_at: String,
    pub size_bytes: u64,
    pub reason: BackupReason,
    pub target_version: Option<String>,
    pub pinned: bool,
    pub is_latest: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupsState {
    pub items: Vec<BackupSummary>,
    pub total_size_bytes: u64,
    pub max_unpinned: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationKind {
    Check,
    Update,
    ForceReinstall,
    RestoreLatest,
    RestoreById(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepId {
    Check,
    Download,
    VerifyAndExtract,
    CheckProcesses,
    CreateBackup,
    InstallAndVerify,
    ValidateBackup,
    RestoreBackup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepStatus {
    Pending,
    Running,
    Completed,
    Warning,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessDecision {
    CloseAndContinue,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiEvent {
    LocalStateLoaded {
        installed_version: String,
        root: String,
        backups: BackupsState,
    },
    CheckCompleted {
        installed_version: String,
        release: ReleaseInfo,
        update_available: bool,
    },
    OperationStarted {
        operation: OperationKind,
    },
    StepStarted {
        step: StepId,
        label: String,
    },
    StepProgress {
        step: StepId,
        current_bytes: u64,
        total_bytes: Option<u64>,
        speed_bps: Option<u64>,
        detail: String,
    },
    StepWarning {
        step: StepId,
        message: String,
        elapsed_ms: u64,
    },
    StepCompleted {
        step: StepId,
        detail: String,
        elapsed_ms: u64,
    },
    StepFailed {
        step: StepId,
        error: CoreError,
        elapsed_ms: u64,
    },
    ProcessesDetected {
        processes: Vec<ProcessInfo>,
    },
    CriticalPhaseEntered,
    CriticalPhaseExited,
    BackupsUpdated {
        backups: BackupsState,
    },
    OperationCancelled {
        operation: OperationKind,
    },
    OperationFinished {
        operation: OperationKind,
        installed_version: String,
        elapsed_ms: u64,
    },
}
