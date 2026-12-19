use serde::{Deserialize, Serialize};

use crate::paths;

pub const DEFAULT_ANISETTE_URL: &str = "https://ani.iloader.app";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// anisette-v3 compatible server used to obtain machine provisioning data.
    /// Your password and 2FA codes are never sent here; they go to Apple only.
    pub anisette_url: String,
    /// Automatically re-sign apps before their provisioning profile expires.
    pub auto_refresh: bool,
    /// Refresh an app when less than this many hours of validity remain.
    pub refresh_threshold_hours: u32,
    /// How often to check whether something needs refreshing (device
    /// connections also trigger a check immediately).
    pub check_interval_minutes: u32,
    /// How often to check GitHub for new releases of tracked apps.
    pub release_check_interval_minutes: u32,
    /// Name shown on the development certificate in your Apple account.
    pub machine_name: String,
    /// Show macOS notifications for background refreshes and failures.
    pub notifications: bool,
    /// When the account hits its certificate limit during an unattended
    /// refresh, revoke certificates previously created by Loadside (never
    /// other tools' certificates). Interactive installs always ask.
    pub auto_revoke_own_certs: bool,
    /// Keep a copy of every installed IPA so it can be refreshed later.
    pub keep_library_copy: bool,
    /// The user finished (or skipped) onboarding in the app.
    pub onboarding_done: bool,
    /// Identify to Apple as a current Mac instead of whatever the anisette
    /// server reports. Public servers report macOS 10.12, which Apple now
    /// answers with SMS-only 2FA and HTTP 403s.
    pub modern_client_identity: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            anisette_url: DEFAULT_ANISETTE_URL.to_string(),
            auto_refresh: true,
            // Later refreshes use fewer App IDs: at 2 days left an app registers
            // them again every 10 days, at 3 days left every 8 (budget.rs).
            refresh_threshold_hours: 48,
            check_interval_minutes: 30,
            release_check_interval_minutes: 60,
            machine_name: default_machine_name(),
            notifications: true,
            auto_revoke_own_certs: false,
            keep_library_copy: true,
            onboarding_done: false,
            modern_client_identity: true,
        }
    }
}

/// "Loadside-<this Mac's host name>", e.g. "Loadside-Hiteshs-MacBook-Pro".
pub fn default_machine_name() -> String {
    let mut buf = [0u8; 256];
    let host = if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
        String::new()
    };
    let short: String = host
        .split('.')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(30)
        .collect();
    if short.is_empty() { "Loadside".into() } else { format!("Loadside-{short}") }
}

/// HTTPS, or plain HTTP only to this Mac (a self-hosted server).
pub fn anisette_url_ok(url: &str) -> bool {
    // Parse rather than compare prefixes: "http://localhost:x@example.com"
    // looks local but sends to example.com.
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    // Endpoints are appended to this as text: a query or fragment would
    // swallow them.
    if !u.username().is_empty() || u.password().is_some() || u.query().is_some() || u.fragment().is_some() {
        return false;
    }
    match (u.scheme(), u.host()) {
        ("https", Some(_)) => true,
        // Plain http only to this Mac.
        ("http", Some(url::Host::Domain(d))) => d.eq_ignore_ascii_case("localhost"),
        ("http", Some(url::Host::Ipv4(ip))) => ip.is_loopback(),
        ("http", Some(url::Host::Ipv6(ip))) => ip.is_loopback(),
        _ => false,
    }
}

#[cfg(test)]
mod anisette_url_tests {
    use super::anisette_url_ok;
    #[test]
    fn only_https_or_loopback_http() {
        assert!(anisette_url_ok("https://ani.iloader.app"));
        assert!(anisette_url_ok("http://localhost:6969"));
        assert!(anisette_url_ok("http://127.0.0.1:6969/"));
        assert!(anisette_url_ok("http://[::1]:6969"));
        assert!(!anisette_url_ok("http://localhost:x@example.com"));
        assert!(!anisette_url_ok("http://127.0.0.1:80@example.com"));
        assert!(!anisette_url_ok("https://user:pw@example.com"));
        assert!(!anisette_url_ok("http://example.com"));
        assert!(!anisette_url_ok("http://localhost.example.com"));
        assert!(!anisette_url_ok("ftp://localhost"));
        assert!(!anisette_url_ok("https://"));
        assert!(!anisette_url_ok("https://ani.example.com/?x=1"));
        assert!(!anisette_url_ok("https://ani.example.com/#x"));
    }
}

impl Config {
    pub fn load() -> Self {
        match std::fs::read(paths::config_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                tracing::warn!("config.json is invalid ({e}); using defaults");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        crate::state::write_atomic(&paths::config_path(), &serde_json::to_vec_pretty(self)?)
    }

    pub fn sanitized(mut self) -> Self {
        self.refresh_threshold_hours = self.refresh_threshold_hours.clamp(1, 24 * 6);
        self.check_interval_minutes = self.check_interval_minutes.clamp(5, 24 * 60);
        self.release_check_interval_minutes = self.release_check_interval_minutes.clamp(15, 24 * 60);
        if self.anisette_url.trim().is_empty() {
            self.anisette_url = DEFAULT_ANISETTE_URL.to_string();
        }
        self.anisette_url = self.anisette_url.trim().trim_end_matches('/').to_string();
        if !anisette_url_ok(&self.anisette_url) {
            tracing::warn!("Ignoring insecure anisette URL {}; using the default", self.anisette_url);
            self.anisette_url = DEFAULT_ANISETTE_URL.to_string();
        }
        // "Loadside" was the old default on every Mac; certificates are
        // recognised as ours by this name, so it must differ between Macs.
        if self.machine_name.trim().is_empty() || self.machine_name == "Loadside" {
            self.machine_name = default_machine_name();
        }
        self
    }
}
