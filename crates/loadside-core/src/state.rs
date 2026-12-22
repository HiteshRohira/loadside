use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths;

/// How app extensions (widgets, share extensions, ...) are handled.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionsMode {
    /// Register a separate App ID for every extension (most compatible, but
    /// each one counts against the free account's 10 App IDs / week).
    #[default]
    RegisterAll,
    /// Sign extensions with the main app's profile (uses one App ID; some
    /// extensions will not work).
    ReuseMain,
    /// Remove all extensions before signing (uses one App ID).
    Strip,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct InstallOptions {
    /// Override the bundle identifier (the team ID is appended to it unless
    /// `exact_bundle_id` is on).
    pub bundle_id: Option<String>,
    /// Sign with the app's own bundle IDs (no `.TEAMID` suffix) and its own
    /// app groups, reusing the App IDs and groups the team already has (for
    /// example ones Xcode registered). Kept on the app record, so refreshes
    /// and updates sign it the same way.
    pub exact_bundle_id: bool,
    /// Override the name shown on the home screen.
    pub display_name: Option<String>,
    /// Drop `UISupportedDevices` so the app installs on any device model.
    pub remove_supported_devices: bool,
    /// Remove the embedded Apple Watch app (saves App IDs; on by default).
    pub strip_watch_app: bool,
    pub extensions: ExtensionsMode,
    /// Expose the app's Documents folder in the Files app / Finder.
    pub file_sharing: bool,
    /// Request the increased-memory-limit entitlement (paid accounts mostly).
    pub increased_memory_limit: bool,
    /// .dylib / .framework / .deb / .bundle files to inject.
    pub inject: Vec<PathBuf>,
    /// Refresh this app automatically before it expires.
    pub auto_refresh: bool,
    /// Install even if the main binary is still FairPlay encrypted.
    pub allow_encrypted: bool,
    /// Let AltStore/SideStore/StikStore/LiveContainer receive the signing
    /// certificate and private key (they need it to refresh themselves).
    pub allow_signing_key: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            bundle_id: None,
            exact_bundle_id: false,
            display_name: None,
            remove_supported_devices: true,
            strip_watch_app: true,
            extensions: ExtensionsMode::RegisterAll,
            file_sharing: false,
            increased_memory_limit: false,
            inject: Vec::new(),
            auto_refresh: true,
            allow_encrypted: false,
            allow_signing_key: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AccountInfo {
    pub email: String,
    pub name: Option<String>,
    pub team_id: Option<String>,
    pub team_name: Option<String>,
    /// Best guess: true for "Personal Team" (free) accounts.
    pub is_free: Option<bool>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePolicy {
    /// Download and install as soon as a new release is available.
    Immediate,
    /// Wait until the app's scheduled refresh, then update to the new release.
    #[default]
    OnRefresh,
    /// Check and show when updates are available, but install only when asked.
    Manual,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ReleaseAsset {
    pub id: u64,
    pub name: String,
    pub download_url: String,
    pub api_url: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ReleaseInfo {
    pub release_id: u64,
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub html_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub prerelease: bool,
    pub asset: ReleaseAsset,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GitHubSource {
    /// Normalized "owner/repo".
    pub repo: String,
    /// Numeric GitHub repository ID pinned on connect/install to detect repo takeover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<u64>,
    /// Optional substring or wildcard (`*`) filter when a release ships multiple `.ipa` files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_pattern: Option<String>,
    /// Whether to track prerelease versions in addition to stable releases.
    pub include_prereleases: bool,
    /// When to install newly discovered releases.
    pub policy: UpdatePolicy,
    /// GitHub release ID of the version currently installed (if installed/updated from GitHub).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_release_id: Option<u64>,
    /// GitHub tag of the version currently installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_tag: Option<String>,
    /// Asset filename of the version currently installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_asset_name: Option<String>,
    /// Newer release waiting to be installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_release: Option<ReleaseInfo>,
    /// Last time GitHub was checked for this app (unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<i64>,
    /// HTTP ETag for conditional requests (304 responses don't consume rate limit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// Error from the last GitHub release check, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check_error: Option<crate::protocol::Failure>,
    /// Last time an automatic GitHub update was attempted (for retry backoff).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update_attempt_at: Option<i64>,
    /// Consecutive non-transient failures during automatic GitHub updates.
    pub consecutive_update_failures: u32,
}

impl Default for GitHubSource {
    fn default() -> Self {
        Self {
            repo: String::new(),
            repo_id: None,
            asset_pattern: None,
            include_prereleases: false,
            policy: UpdatePolicy::OnRefresh,
            installed_release_id: None,
            installed_tag: None,
            installed_asset_name: None,
            available_release: None,
            last_checked_at: None,
            etag: None,
            last_check_error: None,
            last_update_attempt_at: None,
            consecutive_update_failures: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppRecord {
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    /// Bundle ID inside the original IPA.
    pub original_bundle_id: String,
    /// Bundle ID actually installed (includes the team suffix).
    pub bundle_id: String,
    /// Copy of the source IPA/.app inside the Loadside library.
    pub source_path: PathBuf,
    pub options: InstallOptions,
    pub device_udid: String,
    pub device_name: String,
    pub team_id: String,
    pub email: String,
    pub installed_at: i64,
    pub last_refreshed_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub last_attempt_at: Option<i64>,
    pub last_error: Option<crate::protocol::Failure>,
    pub consecutive_failures: u32,
    /// None = unknown, Some(false) = removed from the device by the user.
    pub on_device: Option<bool>,
    /// Optional GitHub repository tracking for automatic release updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<GitHubSource>,
    /// The App IDs this app was last signed with (the app's and each
    /// extension's), with Apple's expiry for each. A refresh reuses them
    /// until they expire, then has to register them again.
    pub app_ids: Vec<AppIdUse>,
}

/// One App ID an app is signed with.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct AppIdUse {
    pub identifier: String,
    /// When Apple deletes it (free accounts: 7 days after it was created).
    pub expires_at: Option<i64>,
}

impl Default for AppRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            version: None,
            original_bundle_id: String::new(),
            bundle_id: String::new(),
            source_path: PathBuf::new(),
            options: InstallOptions::default(),
            device_udid: String::new(),
            device_name: String::new(),
            team_id: String::new(),
            email: String::new(),
            installed_at: 0,
            last_refreshed_at: None,
            expires_at: None,
            last_attempt_at: None,
            last_error: None,
            consecutive_failures: 0,
            on_device: None,
            github: None,
            app_ids: Vec::new(),
        }
    }
}

/// A device this Mac has already paired with. Remembered so a phone that's
/// simply asleep (and so not visible over Wi-Fi) isn't treated as "not set up".
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct KnownDevice {
    pub udid: String,
    pub name: String,
    pub model: Option<String>,
    pub ios_version: Option<String>,
    pub developer_mode: Option<bool>,
    pub wifi_sync: Option<bool>,
    pub last_seen: i64,
    /// Where the direct Wi-Fi route last found it (see [`crate::direct`]).
    /// Only a place to look first: it's always checked again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_address: Option<std::net::Ipv4Addr>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct State {
    pub account: Option<AccountInfo>,
    pub apps: Vec<AppRecord>,
    pub known_devices: Vec<KnownDevice>,
}

impl State {
    /// Load state. A missing file is a fresh start; an unreadable one is an
    /// error (so we never overwrite data we couldn't read); a corrupt one is
    /// backed up under a unique name before starting fresh.
    pub fn load() -> anyhow::Result<Self> {
        let path = paths::state_path();
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(s) => Ok(s),
                Err(e) => {
                    let backup = path.with_extension(format!("json.broken-{}", crate::now()));
                    std::fs::copy(&path, &backup)
                        .map_err(|ce| anyhow::anyhow!("state.json is invalid ({e}) and couldn't be backed up ({ce})"))?;
                    tracing::error!("state.json is invalid ({e}); backed up to {}", backup.display());
                    Ok(Self::default())
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(anyhow::anyhow!("couldn't read {}: {e}", path.display())),
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        write_atomic(&paths::state_path(), &serde_json::to_vec_pretty(self)?)
    }

    pub fn app(&self, id: &str) -> Option<&AppRecord> {
        self.apps.iter().find(|a| a.id == id)
    }

    pub fn app_mut(&mut self, id: &str) -> Option<&mut AppRecord> {
        self.apps.iter_mut().find(|a| a.id == id)
    }
}

/// Write via a temp file + rename so a crash never leaves a half-written file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    // Unique per write, so concurrent writers never share a temp file.
    let tmp = path.with_extension(format!("tmp{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let res = (|| -> anyhow::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}
