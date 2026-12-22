//! IPC protocol between `loadsided` and its clients (CLI, macOS app).
//!
//! Transport: a Unix domain socket carrying newline-delimited JSON.
//! Client -> daemon: [`Request`]. Daemon -> client: [`ServerMessage`]
//! (responses to requests, plus events for subscribed connections).
//! All timestamps are unix seconds.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::state::{AccountInfo, AppRecord};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Response {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<Failure>,
    },
    Event {
        event: Event,
    },
}

/// A user-facing error: a stable `code`, a readable `message`, an
/// actionable `hint`, and the raw technical `detail` for the logs.
/// `category` and `retryable` are derived from `code` (see
/// [`crate::errors::code_meta`]) so scripts and agents can branch on them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Failure {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// `device` | `account` | `apple` | `app` | `network` | `github` | `loadside` | `input`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// (A boxed str keeps `Failure` small: it's the error type of most
    /// daemon calls.)
    pub category: Option<Box<str>>,
    /// Whether running the same command again (after the hint, if any) is
    /// likely to succeed. None = unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

impl Failure {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        let meta = crate::errors::code_meta(code);
        Self {
            code: code.into(),
            message: message.into(),
            hint: None,
            detail: None,
            category: Some(meta.category.into()),
            retryable: meta.retryable,
        }
    }
    /// Fill `category` / `retryable` from the code when they're missing
    /// (failures stored by an older version, or built by hand).
    pub fn annotated(mut self) -> Self {
        let meta = crate::errors::code_meta(&self.code);
        self.category.get_or_insert_with(|| meta.category.into());
        if self.retryable.is_none() {
            self.retryable = meta.retryable;
        }
        self
    }
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(h) = &self.hint {
            write!(f, "\n  → {h}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Failure {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Job { job: JobInfo },
    Devices { devices: Vec<crate::device::DeviceInfo> },
    Apps { apps: Vec<AppRecord> },
    Account { account: Option<AccountInfo>, logged_in: bool },
    Prompt { prompt: Prompt },
    PromptClosed { id: String },
    Log { line: LogLine },
    Notice { level: String, title: String, message: String },
    /// The scheduler's next automatic check moved.
    Schedule { next_check_at: Option<i64> },
    /// Settings changed (from any client, the CLI included).
    Config { config: crate::config::Config },
    /// Whether a GitHub token is saved in the Keychain changed.
    #[serde(rename = "github_token")]
    GitHubToken { configured: bool },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Install,
    Refresh,
    Update,
    Export,
    Login,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JobInfo {
    pub id: String,
    pub kind: JobKind,
    pub title: String,
    pub app_id: Option<String>,
    pub device_udid: Option<String>,
    pub status: JobStatus,
    pub stage: String,
    /// 0.0 ..= 1.0
    pub progress: f32,
    pub background: bool,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub error: Option<Failure>,
    pub output_path: Option<String>,
    pub warnings: Vec<String>,
}

/// Something the daemon needs a human to answer (2FA code, which
/// certificate to revoke, ...). Answer with the `respond` method.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Prompt {
    pub id: String,
    /// `two_factor` | `max_certs`
    pub kind: String,
    pub payload: Value,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LogLine {
    pub ts: i64,
    pub level: String,
    pub target: String,
    pub message: String,
}

/// Response of the `status` method.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: String,
    pub pid: u32,
    pub started_at: i64,
    pub account: Option<AccountInfo>,
    pub logged_in: bool,
    pub devices: Vec<crate::device::DeviceInfo>,
    /// Known devices that aren't connected, and why, as far as Loadside
    /// has looked (absent = it hasn't looked yet).
    #[serde(default)]
    pub missing_devices: Vec<crate::direct::MissingDevice>,
    pub apps: Vec<AppRecord>,
    pub jobs: Vec<JobInfo>,
    pub prompts: Vec<Prompt>,
    pub config: crate::config::Config,
    pub next_check_at: Option<i64>,
    #[serde(default)]
    pub github_token_set: bool,
    /// Last known App ID headroom (from the most recent install, refresh
    /// or `app_ids` call; None until one ran since the daemon started).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id_budget: Option<crate::budget::AppIdBudget>,
    /// Which tracked apps' next refresh registers their App IDs again.
    #[serde(default)]
    pub app_id_renewals: Vec<crate::budget::Renewal>,
}

/// Parameters of the `install` method.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct InstallParams {
    pub path: String,
    pub device_udid: Option<String>,
    pub options: crate::state::InstallOptions,
    /// Also write the signed IPA here.
    pub export_path: Option<String>,
    /// Set to false to only sign/export without installing.
    pub install: Option<bool>,
    /// Optional GitHub release source to attach to the installed app record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<crate::state::GitHubSource>,
    /// Choose `options.exact_bundle_id` automatically: on when the account
    /// already has all of the app's own App IDs, or as a copy Loadside
    /// already tracks was signed.
    pub auto_bundle_id: bool,
}
