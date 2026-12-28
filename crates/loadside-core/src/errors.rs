//! Turns low-level errors (Apple's developer API, GrandSlam auth, lockdown,
//! installd, our own IPA handling) into a [`Failure`] with a plain-language
//! message and a hint that says what to actually do about it.

use isideload::SideloadError;
use rootcause::Report;

use crate::protocol::Failure;

/// An error that came out of `isideload`, flattened into a std error so it can
/// travel inside `anyhow`, while keeping Apple's numeric codes for mapping.
#[derive(Debug)]
pub struct AppleError {
    pub dev_code: Option<i64>,
    pub auth_code: Option<i64>,
    pub text: String,
}

impl std::fmt::Display for AppleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}
impl std::error::Error for AppleError {}

pub fn from_report(r: Report) -> anyhow::Error {
    let mut dev_code = None;
    let mut auth_code = None;
    for node in r.iter_reports() {
        if let Some(e) = node.downcast_current_context::<SideloadError>() {
            match e {
                SideloadError::DeveloperError(c, _) => dev_code = dev_code.or(Some(*c)),
                SideloadError::AuthWithMessage(c, _) => auth_code = auth_code.or(Some(*c)),
                _ => {}
            }
        }
    }
    // The default report rendering starts with a blank line and interleaves
    // source locations; join the context messages instead ("a: b: c").
    let mut parts: Vec<String> = Vec::new();
    for node in r.iter_reports() {
        let msg = node.format_current_context().to_string();
        let msg = msg.trim();
        if !msg.is_empty() && !parts.iter().any(|p| p == msg) {
            parts.push(msg.to_string());
        }
        // idevice errors print only their own variant ("device socket io
        // failed"); the OS error underneath ("Broken pipe", "Connection reset
        // by peer") is what says what actually happened.
        if let Some(SideloadError::IdeviceError(ie)) = node.downcast_current_context::<SideloadError>() {
            for cause in source_chain(ie) {
                if !parts.contains(&cause) {
                    parts.push(cause);
                }
            }
        }
    }
    let text = if parts.is_empty() { format!("{r}").trim().to_string() } else { parts.join(": ") };
    anyhow::Error::new(AppleError { dev_code, auth_code, text })
}

/// The `source()` chain below `e` (not `e` itself), as text.
pub fn source_chain(e: &dyn std::error::Error) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = e.source();
    while let Some(c) = cur {
        let t = c.to_string();
        if !t.trim().is_empty() {
            out.push(t.trim().to_string());
        }
        cur = c.source();
    }
    out
}

/// First `n` characters (never splits a UTF-8 sequence).
pub fn truncate_chars(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// An HTTP status mentioned the way reqwest/isideload format it.
fn http_status(t: &str, code: u16) -> bool {
    let c = code.to_string();
    has(t, &[&format!("status {c}"), &format!("status: {c}"), &format!("http {c}"), &format!("({c} "), &format!("error {c}")])
}

/// `.rc()` converts an isideload `Result<T, Report>` into `anyhow::Result<T>`.
pub trait RcExt<T> {
    fn rc(self) -> anyhow::Result<T>;
}
impl<T> RcExt<T> for Result<T, Report> {
    fn rc(self) -> anyhow::Result<T> {
        self.map_err(from_report)
    }
}

/// Build a [`Failure`] from any error.
pub fn explain(err: &anyhow::Error) -> Failure {
    // Already a Failure (we raise these deliberately with good text).
    for cause in err.chain() {
        if let Some(f) = cause.downcast_ref::<Failure>() {
            let mut f = f.clone();
            if f.detail.is_none() {
                f.detail = Some(format!("{err:#}"));
            }
            return f;
        }
    }
    let mut dev_code = None;
    let mut auth_code = None;
    for cause in err.chain() {
        if let Some(a) = cause.downcast_ref::<AppleError>() {
            dev_code = dev_code.or(a.dev_code);
            auth_code = auth_code.or(a.auth_code);
        }
    }
    let detail = format!("{err:#}");
    let mut f = classify(&detail, dev_code, auth_code);
    f.detail = Some(detail);
    f
}

fn has(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| text.contains(n))
}

pub fn classify(detail: &str, dev_code: Option<i64>, auth_code: Option<i64>) -> Failure {
    let t = detail.to_lowercase();
    let f = |code: &str, msg: &str, hint: &str| Failure::new(code, msg).with_hint(hint);

    // ---- Apple ID / authentication ----
    if matches!(auth_code, Some(-22406)) || has(&t, &["-22406", "your apple id or password was incorrect"]) {
        return f("bad_credentials", "Apple rejected the Apple ID or password.",
            "Check the email and password. If you use Sign in with Apple-only accounts, set a password at appleid.apple.com first.");
    }
    if matches!(auth_code, Some(-20209)) || has(&t, &["-20209", "account has been locked", "this apple id has been locked"]) {
        return f("account_locked", "This Apple ID is locked for security reasons.",
            "Unlock it at iforgot.apple.com, then sign in again.");
    }
    // Apple gives this both for an address without an account and, before it
    // looks at the address or password, for requests that lack something it
    // newly requires (2026-12-25: the app's name). So don't blame the password.
    if matches!(auth_code, Some(-20970)) || has(&t, &["auth error -20970"]) {
        return f("sign_in_refused", "Apple refused the sign-in before checking the password (error -20970).",
            "Check that the Apple ID email is right. If it is, the password isn't the problem: Apple has probably changed what it requires from sign-in clients, and Loadside needs an update. Don't keep retrying; repeated attempts can lock the Apple ID.");
    }
    // -36607, -29004 ("possible environment mismatch") and -22410 are about
    // the anisette machine identity, not the account.
    if matches!(auth_code, Some(-36607 | -29004 | -22410)) || has(&t, &["-36607", "auth error -29004", "auth error -22410"]) {
        return f("anisette_rejected", "Apple refused the sign-in from this machine identity.",
            "Wait a minute and retry. If it keeps happening: Settings → Reset machine identity, or switch to another anisette server.");
    }
    if has(&t, &["-21669", "incorrect verification code", "verification code"]) && has(&t, &["incorrect", "invalid", "wrong"]) {
        return f("bad_2fa_code", "The verification code was not accepted.",
            "Request a new code and enter it within a couple of minutes.");
    }
    if has(&t, &["no 2fa code provided", "no 2fa method selected"]) {
        return f("login_cancelled", "Sign-in was cancelled.", "Sign in again when you're ready.");
    }
    if has(&t, &["too many requests"]) || http_status(&t, 429) {
        return f("rate_limited", "Apple is rate-limiting requests from this account.",
            "Wait 10–15 minutes before trying again; repeated retries extend the cooldown.");
    }
    if has(&t, &["provision"]) && (http_status(&t, 401) || http_status(&t, 403) || has(&t, &["unauthorized"])) {
        return f("anisette_rejected", "Apple rejected this anisette server's machine provisioning.",
            "The server isn't working with Apple right now. Pick another anisette server in Settings → Anisette server (or the default), then sign in again.");
    }
    if (has(&t, &["sms 2fa", "trusted phone numbers", "verify/phone"]) && http_status(&t, 403))
        || (has(&t, &["2fa"]) && http_status(&t, 403))
    {
        return f("two_factor_blocked", "Apple refused to send a verification code for this sign-in (HTTP 403).",
            "This usually means Apple doesn't trust the client identity used for sign-in. Wait 15–30 minutes and try again; avoid resetting the machine identity repeatedly. If it persists, try a different anisette server.");
    }
    if has(&t, &["gsservice", "grandslam", "login"]) && http_status(&t, 503) {
        return f("apple_unavailable", "Apple's sign-in service refused the request (HTTP 503).",
            "Apple sometimes answers 503 to clients it considers outdated. Wait a few minutes and retry.");
    }
    if has(&t, &["anisette"]) && has(&t, &["websocket", "connect", "provision", "server", "failed"]) {
        return f("anisette_unavailable", "Couldn't get machine provisioning (anisette) data.",
            "The anisette server may be down. Try again later or pick a different server in Settings → Anisette server.");
    }

    // ---- Developer services ----
    if dev_code == Some(7460) || has(&t, &["maximum number of certificates"]) {
        return f("max_certs", "Your Apple ID has reached its development certificate limit.",
            "Revoke an unused certificate in Account → Certificates. Apps signed with a revoked certificate stop launching until refreshed.");
    }
    if has(&t, &["is not available"]) && has(&t, &["identifier", "app id"]) {
        return f("bundle_id_unavailable", "Apple won't register this bundle ID for your team: another developer team already owns it.",
            "Exact bundle IDs only work for IDs your team owns (for example apps you build in Xcode with this Apple ID). Install with --suffix-bundle-id, or pick your own with --bundle-id.");
    }
    if has(&t, &["app group"]) && has(&t, &["failed to find or create", "failed to assign", "failed to add developer app group", "failed to list developer app groups"]) {
        return f("app_group_failed", "Apple wouldn't set up the app's App Group for this team.",
            "When an app keeps its own bundle ID, its own group (from its entitlements) is used as named, so it must belong to this team (Xcode registers it when you build the app with this Apple ID). Check the group name in the app's entitlements, or install with --suffix-bundle-id.");
    }
    if has(&t, &["not enough available app ids", "maximum app id", "app id limit", "you may create up to 10 app ids"])
        || matches!(dev_code, Some(9400..=9402))
    {
        return f("app_id_limit", "No free App IDs left this week.",
            "Free accounts can have 10 App IDs at a time, each lasting 7 days, and every app extension needs its own. Refreshes reuse an app's App IDs only until they expire, then register them again. Set Extensions to \"Strip\" or \"Reuse main\", or wait until older App IDs expire (`loadside app-ids` shows when).");
    }
    if dev_code == Some(1100) || has(&t, &["session has expired"]) || (has(&t, &["developer", "services", "qh65b2"]) && (http_status(&t, 401) || has(&t, &["unauthorized"]))) {
        return f("session_expired", "Your Apple developer session expired.",
            "Loadside will sign in again automatically; if this repeats, sign out and back in.");
    }
    if has(&t, &["no developer teams available"]) {
        return f("no_team", "This Apple ID has no developer team.",
            "Sign in to developer.apple.com once with this Apple ID and accept the agreement, then retry.");
    }
    if has(&t, &["program license agreement", "agree to the latest"]) {
        return f("agreement_required", "Apple requires you to accept an updated developer agreement.",
            "Sign in to developer.apple.com, accept the agreement, then retry.");
    }

    // ---- Device / installd ----
    if has(&t, &["running xcrun devicectl", "unable to find utility \"devicectl\"", "xcrun: error"]) {
        return f("xcode_missing", "Installing over Wi-Fi needs Xcode's `devicectl`, and it couldn't be run.",
            "Install Xcode (App Store) and open it once so it finishes installing its components, then retry.");
    }
    if has(&t, &["passwordprotected", "password protected", "device is locked", "device was still locked", "device was locked",
        "devicelocked", "device locked", "0xe80000e2", "device must be unlocked", "while the device is locked"])
    {
        return f("device_locked", "Your device is locked.",
            "Unlock it and keep the screen on until installation finishes.");
    }
    if has(&t, &["pairingdialogresponsepending"]) {
        return f("trust_pending", "Waiting for you to trust this Mac.",
            "Tap \"Trust\" on the device and enter your passcode, then retry.");
    }
    if has(&t, &["userdeniedpairing"]) {
        return f("trust_denied", "The device refused to trust this Mac.",
            "Unplug and reconnect the device, then tap \"Trust\".");
    }
    // "reading pair record" is also the context of a usbmuxd timeout or
    // socket error while fetching it, which isn't a pairing problem.
    if has(&t, &["invalidhostid", "pairing file", "pair record", "pairrecord", "nopairingrecord"])
        && !has(&t, &["timed out", "timeout", "socket io failed", "connection refused", "broken pipe", "connection reset"])
    {
        return f("not_paired", "This Mac isn't paired with the device.",
            "Connect over USB, unlock the device and tap \"Trust\". Opening Finder once with the device connected also creates the pairing.");
    }
    if has(&t, &["mismatchedapplicationidentifierentitlement", "does not match installed application's application-identifier",
        "application-identifier entitlement string"])
    {
        return f("bundle_conflict", "An app with the same bundle ID is already on the device, signed by a different team or tool.",
            "iOS won't upgrade an app across signers. Delete that copy on the device (or install under another ID with a custom bundle ID), then retry.");
    }
    if has(&t, &["signed with invalid entitlements", "0xe8008016", "entitlements specified in your application"]) {
        return f("entitlements_invalid", "iOS rejected the app's entitlements.",
            "The app asks for a capability the free provisioning profile doesn't grant (e.g. push, iCloud, Associated Domains, or an extension's App Group). Retry with extensions stripped, or remove that capability from the build.");
    }
    if has(&t, &["developer mode"]) && has(&t, &["disabled", "not enabled", "is off", "required"]) {
        return f("developer_mode_off", "Developer Mode is off on the device.",
            "On the device: Settings → Privacy & Security → Developer Mode → On, restart, and confirm. Then retry.");
    }
    if has(&t, &["maximum number of apps for free development profiles", "0xe8008021"]) {
        return f("free_app_limit", "Free Apple IDs can only have 3 sideloaded apps on a device at once.",
            "Delete one (Apps → Remove, or delete it on the device — apps from other sideloading tools count too), then retry.");
    }
    if has(&t, &["valid provisioning profile for this executable was not found", "0xe8008015"]) {
        return f("profile_mismatch", "The device rejected the provisioning profile.",
            "Retry once (a just-registered device can take a moment). If the app has extensions, set Extensions to \"Register all\" or \"Strip\".");
    }
    if has(&t, &["could not be verified", "0xe800801c", "0xe8008018", "applicationverificationfailed"]) {
        return f("verification_failed", "iOS couldn't verify the app's signature.",
            "Usually a damaged or unusual IPA. Try Extensions → \"Strip\", remove injected tweaks, or re-download the IPA. The log has the exact installd reason.");
    }
    if has(&t, &["0xe8000067", "minimumosversion", "requires a newer version of ios"]) {
        return f("ios_too_old", "This app requires a newer iOS version than the device has.",
            "Update the device or use an older version of the app.");
    }
    if has(&t, &["deviceosversiontoolow"]) {
        return f("ios_too_old", "This app requires a newer iOS version than the device has.", "Update the device or use an older build of the app.");
    }
    if has(&t, &["0xe8008001", "deviceisnotsupported", "uisupporteddevices"]) {
        return f("device_unsupported", "The app says it doesn't support this device model.",
            "Turn on \"Allow any device\" (removes UISupportedDevices) and retry.");
    }
    if has(&t, &["no space left", "insufficient storage", "0xe8000079"]) {
        return f("device_full", "Not enough storage on the device.", "Free up space on the device and retry.");
    }
    if has(&t, &["devicenotfound", "device not found", "no device"]) {
        return f("device_not_found", "The device isn't connected.",
            "Connect it with a cable (or enable \"Show this iPhone when on Wi-Fi\" in Finder), unlock it, and retry.");
    }
    if is_connection_drop_text(&t) {
        return f("device_disconnected", "The connection to the device dropped during installation.",
            "Wi-Fi connections drop when the iPhone locks, sleeps, or leaves the network. Unlock it, keep the screen on and stay on the same Wi-Fi until the install finishes, then run the same command again. Retrying usually works.");
    }
    if has(&t, &["devicectl"]) && has(&t, &["timed out"]) {
        return f("device_timeout", "The device stopped responding during the Wi-Fi install.",
            "Unlock the device, keep the screen on and on the same Wi-Fi as this Mac, then retry.");
    }
    if has(&t, &["tunnel"]) && has(&t, &["fail", "unavailable", "timed out", "could not", "couldn't", "unable"]) {
        return f("device_unreachable", "Couldn't open the Wi-Fi connection (CoreDevice tunnel) to the device.",
            "Unlock the device and keep it on the same Wi-Fi as this Mac, then retry. `xcrun devicectl list devices` should show it as available.");
    }
    if has(&t, &["directly over wi-fi"]) {
        return f("device_unreachable", "The device is on this network, but Loadside couldn't open a connection to it.",
            "Unlock the device, keep the screen on, and retry. If it keeps failing, turn Wi-Fi off and on on the device, or plug it in.");
    }
    if has(&t, &["usbmuxd"]) && has(&t, &["connection refused", "no such file", "connect"]) {
        return f("usbmuxd", "Couldn't talk to the macOS device service (usbmuxd).",
            "Reconnect the device. If it persists, run `sudo killall -9 usbmuxd` (macOS restarts it automatically).");
    }

    // ---- IPA problems ----
    if has(&t, &["fairplay", "still encrypted"]) {
        return f("encrypted_ipa", "This IPA is still FairPlay-encrypted (taken straight from the App Store).",
            "Encrypted apps crash on launch when sideloaded. Use a decrypted IPA.");
    }
    if has(&t, &["no payload directory", "no .app directory", "invalid bundle", "not a valid ipa", "invalid zip", "could not find eocd"]) {
        return f("invalid_ipa", "That file isn't a valid IPA.",
            "Make sure it's an .ipa (a zip with a Payload/*.app folder) and that the download completed.");
    }
    if has(&t, &["not enough space for new load command", "header padding"]) {
        return f("inject_no_space", "The app binary has no room to inject another library.",
            "Inject fewer libraries, or combine tweaks into one dylib.");
    }

    // ---- Install failed without a specific reason ----
    if has(&t, &["failed to install the app on the device", "installation failed", "installing over wi-fi"]) {
        return f("install_failed", "The device refused the install without saying why.",
            "Common causes: the device was locked or asleep (unlock it and keep the screen on), another copy of the app installed by Xcode or another tool, or an app extension's capabilities. Retry once with the device unlocked; if it fails the same way, see the underlying error and log below.");
    }

    // ---- Network ----
    if has(&t, &["dns error", "failed to lookup address", "network is unreachable", "timed out", "connection reset", "error sending request"]) {
        return f("network", "Network request failed.", "Check your internet connection and retry.");
    }

    let first_line = detail.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let msg = truncate_chars(first_line, 220);
    Failure::new("unknown", if msg.is_empty() { "Something went wrong.".to_string() } else { msg })
        .with_hint("The log has the full details (Activity → Logs in the app, or `loadside logs` in a terminal).")
}

/// A transport-level drop while talking to the device (Wi-Fi went away,
/// the phone slept, usbmuxd lost it) as opposed to the device refusing.
fn is_connection_drop_text(t: &str) -> bool {
    if has(t, &["error sending request", "http status", "https://"]) {
        return false; // an HTTP call to Apple/GitHub, not the device
    }
    has(t, &["device socket io failed", "device disconnected", "device was disconnected", "device is no longer connected",
        "kamddevicedisconnected", "lost connection to the device", "device is not connected", "connection to the device was lost",
        "connection was interrupted", "connection interrupted"])
        || (has(t, &["broken pipe", "connection reset by peer", "unexpected eof", "connection aborted"])
            && has(t, &["install", "afc", "lockdown", "usbmux", "device"]))
}

/// Whether `err` is the device dropping off mid-operation (worth one retry
/// after it reconnects, possibly over another transport).
pub fn is_connection_drop(err: &anyhow::Error) -> bool {
    is_connection_drop_text(&format!("{err:#}").to_lowercase())
}

/// What kind of problem a failure code is and whether retrying helps.
pub struct CodeMeta {
    pub category: &'static str,
    pub retryable: Option<bool>,
}

pub fn code_meta(code: &str) -> CodeMeta {
    let (category, retryable) = match code {
        // Device / transport
        "device_locked" | "trust_pending" | "device_disconnected" | "device_timeout" | "device_unreachable" | "device_not_found"
        | "usbmuxd" | "install_failed" | "profile_mismatch" => ("device", Some(true)),
        "trust_denied" | "not_paired" | "free_app_limit" | "ios_too_old" | "device_unsupported" | "device_full" | "bundle_conflict"
        | "entitlements_invalid" | "developer_mode_off" | "xcode_missing" | "needs_usb" | "choose_device" | "not_on_device" => {
            ("device", Some(false))
        }
        // Apple ID / session
        "session_expired" | "prompt_timeout" => ("account", Some(true)),
        "bad_credentials" | "account_locked" | "bad_2fa_code" | "login_cancelled" | "two_factor_blocked" | "needs_login" | "needs_2fa"
        | "no_team" | "agreement_required" | "bad_email" | "team_mismatch" | "needs_interaction" | "prompt_cancelled" | "keychain" => {
            ("account", Some(false))
        }
        // Apple's services and limits
        "anisette_unavailable" | "apple_unavailable" | "rate_limited" => ("apple", Some(true)),
        "sign_in_refused" | "anisette_rejected" | "max_certs" | "app_id_limit" | "signing_key_requested" | "bundle_id_unavailable" | "app_group_failed" | "app_group_missing" => {
            ("apple", Some(false))
        }
        // The IPA / options
        "encrypted_ipa" | "invalid_ipa" | "inject_no_space" | "inject_unsupported" | "inject_missing" | "unsafe_bundle" | "invalid_bundle_id"
        | "file_not_found" | "source_missing" | "verification_failed" | "bundle_id_mismatch" | "exact_bundle_id_unsupported" | "invalid_app_group" => {
            ("app", Some(false))
        }
        "network" => ("network", Some(true)),
        "github_rate_limit" | "download_incomplete" | "checksum_mismatch" | "github_http" | "github_download" => ("github", Some(true)),
        c if c.starts_with("github_") || c.starts_with("asset_") || matches!(c, "invalid_repo" | "invalid_url" | "no_github" | "no_ipa_asset" | "up_to_date" | "invalid_asset" | "no_releases" | "repo_hijacked") => {
            ("github", Some(false))
        }
        "daemon_gone" | "daemon_unavailable" | "busy" | "already_queued" | "timeout" | "cancelled" => ("loadside", Some(true)),
        "cli" | "needs_terminal" | "no_prompt" => ("input", Some(false)),
        "bad_request" | "not_found" | "unknown_method" | "not_cancellable" => ("input", Some(false)),
        "internal" | "io" | "encode" | "save_failed" => ("loadside", None),
        _ => ("unknown", None),
    };
    CodeMeta { category, retryable }
}

/// Terminal commands that help with a failure code (the CLI prints these
/// instead of the app's menu paths). `<IPA>`, `<SERIAL>` etc. are placeholders.
pub fn cli_steps(code: &str) -> &'static [&'static str] {
    match code {
        "max_certs" => &["loadside certs", "loadside revoke-cert <SERIAL>"],
        "app_id_limit" => &[
            "loadside app-ids",
            "loadside install <IPA> --exact-bundle-id   # reuses App IDs Xcode registered for the app",
            "loadside install <IPA> --extensions strip   # or --extensions reuse",
        ],
        "bundle_id_unavailable" | "app_group_failed" | "app_group_missing" | "exact_bundle_id_unsupported" => {
            &["loadside app-ids", "loadside install <IPA> --suffix-bundle-id   # a separate copy, as <bundle id>.<TEAMID>"]
        }
        "free_app_limit" => &["loadside apps", "loadside remove <APP_ID> --uninstall"],
        "session_expired" | "needs_login" | "needs_2fa" | "needs_interaction" | "bad_credentials" | "login_cancelled" | "bad_2fa_code"
        | "prompt_timeout" | "prompt_cancelled" => &["loadside login --email <APPLE_ID> --password-stdin < password-file", "loadside answer-2fa <CODE>"],
        "anisette_rejected" | "two_factor_blocked" => &["loadside reset-anisette", "loadside config anisette_url <URL>"],
        "anisette_unavailable" => &["loadside config anisette_url <URL>"],
        "sign_in_refused" => &["loadside status", "loadside logs"],
        "team_mismatch" => &["loadside team", "loadside team <TEAM_ID>"],
        "no_team" | "agreement_required" => &["open https://developer.apple.com/account"],
        "device_not_found" | "device_disconnected" | "device_locked" | "device_timeout" | "device_unreachable" | "install_failed" => {
            &["loadside devices", "loadside doctor"]
        }
        "choose_device" => &["loadside devices", "loadside install <IPA> -d <UDID>"],
        "developer_mode_off" => &["loadside doctor", "loadside dev-mode -d <UDID>   # USB only"],
        "profile_mismatch" | "verification_failed" | "entitlements_invalid" => &["loadside install <IPA> --extensions strip"],
        "bundle_conflict" => &["loadside install <IPA> --bundle-id <NEW.BUNDLE.ID>"],
        "encrypted_ipa" => &["loadside inspect <IPA>"],
        "xcode_missing" => &["xcrun devicectl list devices"],
        "usbmuxd" => &["sudo killall -9 usbmuxd"],
        "daemon_gone" | "internal" => &["loadside daemon restart"],
        "daemon_unavailable" => &["loadside daemon install", "loadside daemon status"],
        "github_auth" | "github_rate_limit" | "github_forbidden" | "github_not_found" => &["loadside github-token --stdin < token-file"],
        "already_queued" | "busy" => &["loadside jobs"],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_errors() {
        assert_eq!(classify("Developer error 7460: x", Some(7460), None).code, "max_certs");
        assert_eq!(classify("Not enough available app IDs. 3 are required", None, None).code, "app_id_limit");
        assert_eq!(
            classify("Failed to add developer app ID: Developer error 9401: An App ID with Identifier 'com.nuvio.media' is not available. Please enter a different string.", Some(9401), None).code,
            "bundle_id_unavailable"
        );
        assert_eq!(classify("signing failed: Failed to find or create app group group.com.x: Failed to add developer app group", None, None).code, "app_group_failed");
        assert_eq!(classify("installation failed: ApplicationVerificationFailed The maximum number of apps for free development profiles has been reached.", None, None).code, "free_app_limit");
        assert_eq!(classify("lockdown: PasswordProtected", None, None).code, "device_locked");
        assert_eq!(
            classify("installing over Wi-Fi (CoreDevice): The operation failed because the device was still locked.", None, None).code,
            "device_locked"
        );
        assert_eq!(classify("Auth error -22406: Your Apple ID or password was incorrect", None, Some(-22406)).code, "bad_credentials");
        // -20970 (2026-12-25) isn't a wrong password, whatever Apple's text says.
        let f = classify("Failed to log in to Apple ID: GrandSlam error during initial login request: Auth error -20970: Your account information was entered incorrectly.", None, Some(-20970));
        assert_eq!(f.code, "sign_in_refused");
        assert_eq!(f.retryable, Some(false));
        assert_eq!(classify("Auth error -29004: This action could not be completed due to possible environment mismatch.", None, Some(-29004)).code, "anisette_rejected");
        assert_eq!(classify("Auth error -22410: This action could not be completed. Try again.", None, Some(-22410)).code, "anisette_rejected");
        assert_eq!(classify("weird", None, None).code, "unknown");
        // The two sign-in failures seen in the wild.
        assert_eq!(classify("Failed to complete SMS 2FA: SMS 2FA request failed with http status 403:", None, None).code, "two_factor_blocked");
        assert_eq!(classify("Failed to provision: Failed to send end provisioning request: HTTP status client error (401 Unauthorized) for url (https://gsa.apple.com/grandslam/MidService/finishMachineProvisioning)", None, None).code, "anisette_rejected");
        // Loose numbers no longer misfire (a UDID containing 401, a path with 7460).
        assert_eq!(classify("device 00008120-000E5401EC3A44201E failed", None, None).code, "unknown");
        // Multi-byte characters at the cut point don't panic.
        let long = "é".repeat(400);
        assert!(classify(&long, None, None).message.chars().count() <= 221);
        // Leading blank lines are skipped.
        assert_eq!(classify("\n\nreal message", None, None).message, "real message");
    }

    #[test]
    fn classifies_the_failures_from_the_chess_tutor_session() {
        // Attempt 1: the Wi-Fi/usbmux link dropped as the install started.
        for t in [
            "installation failed: device socket io failed",
            "installation failed: device socket io failed: Broken pipe (os error 32)",
            "installation failed: the device disconnected (over usbmuxd) and didn't come back within 30 s: device socket io failed",
        ] {
            let f = classify(t, None, None);
            assert_eq!(f.code, "device_disconnected", "{t}");
            assert_eq!(f.retryable, Some(true));
            assert_eq!(f.category.as_deref(), Some("device"));
            assert!(f.hint.unwrap().contains("Unlock"));
        }
        // Attempt 2: devicectl's generic top-level error, nothing underneath.
        let f = classify("installation failed: installing over Wi-Fi (CoreDevice): Failed to install the app on the device. (com.apple.dt.CoreDeviceError 3002)", None, None);
        assert_eq!(f.code, "install_failed");
        assert_eq!(f.retryable, Some(true));
        assert!(f.hint.as_deref().unwrap().contains("locked"));
        // ...and with the underlying reason devicectl now passes through.
        let f = classify("installing over Wi-Fi (CoreDevice): Failed to install the app on the device. ← caused by: The device is locked. (com.apple.dt.MobileDeviceErrorCode -402653154 / 0xE800001E)", None, None);
        assert_eq!(f.code, "device_locked");
    }

    #[test]
    fn classifies_other_install_failures() {
        let c = |t: &str| classify(t, None, None).code;
        assert_eq!(c("installation failed: Upgrade's application-identifier entitlement string (FYLZK34LU2.com.x) does not match installed application's application-identifier string (ABCDE12345.com.x); rejecting upgrade."), "bundle_conflict");
        assert_eq!(c("installation failed: ApplicationVerificationFailed: The executable was signed with invalid entitlements. (0xe8008016)"), "entitlements_invalid");
        assert_eq!(c("running xcrun devicectl (is Xcode installed?): No such file or directory (os error 2)"), "xcode_missing");
        assert_eq!(c("installing over Wi-Fi (CoreDevice): devicectl device timed out"), "device_timeout");
        assert_eq!(c("installing over Wi-Fi (CoreDevice): Developer Mode is disabled on the device."), "developer_mode_off");
        assert_eq!(c("installing over Wi-Fi (CoreDevice): Failed to establish a tunnel connection to the device."), "device_unreachable");
        let direct = "connecting to the device directly over Wi-Fi: ";
        assert_eq!(c(&format!("{direct}connecting to lockdown: Connection refused (os error 61)")), "device_unreachable");
        assert_eq!(c(&format!("{direct}connecting to lockdown: timed out connecting to the device")), "device_unreachable");
        assert_eq!(c(&format!("{direct}starting the device heartbeat: unknown error `PasswordProtected` returned from device")), "device_locked");
        // An HTTP call that got reset is the network, not the device.
        assert_eq!(c("signing failed: error sending request for url (https://developerservices2.apple.com/services/QH65B2/ios/listDevices.action): connection reset by peer"), "network");
        // Plain network timeouts are still network errors.
        assert_eq!(c("error sending request: operation timed out"), "network");
        // The fallback hint no longer points only at the app.
        assert!(classify("weird", None, None).hint.unwrap().contains("loadside logs"));
    }

    #[test]
    fn usbmuxd_trouble_while_reading_the_pair_record_is_not_a_pairing_problem() {
        let t = "reading pair record: device socket io failed: timed out reading pair record from usbmuxd";
        assert_ne!(classify(t, None, None).code, "not_paired");
        assert!(classify(t, None, None).retryable == Some(true), "{:?}", classify(t, None, None));
        assert_eq!(classify("reading pair record: NoPairingRecord", None, None).code, "not_paired");
    }

    #[test]
    fn github_codes_have_metadata() {
        for c in ["repo_hijacked", "no_releases", "invalid_asset"] {
            assert_eq!(code_meta(c).category, "github", "{c}");
            assert_eq!(code_meta(c).retryable, Some(false), "{c}");
        }
        assert_eq!(code_meta("bundle_id_mismatch").category, "app");
    }

    #[test]
    fn connection_drop_detection() {
        let e = anyhow::anyhow!("device socket io failed").context("installation failed");
        assert!(is_connection_drop(&e));
        assert!(!is_connection_drop(&anyhow::anyhow!("A valid provisioning profile for this executable was not found.")));
        assert!(!is_connection_drop(&anyhow::anyhow!("error sending request for url (https://x/device): broken pipe")));
    }

    #[test]
    fn every_classified_code_has_a_category() {
        let samples = [
            "-22406", "-20209", "-36607", "auth error -20970", "auth error -29004", "incorrect verification code", "no 2fa code provided", "too many requests",
            "maximum number of certificates", "not enough available app ids", "session has expired", "no developer teams available",
            "agree to the latest", "running xcrun devicectl", "device is locked", "pairingdialogresponsepending", "userdeniedpairing",
            "pairrecord", "mismatchedapplicationidentifierentitlement", "0xe8008016", "developer mode is disabled", "0xe8008021",
            "0xe8008015", "0xe800801c", "minimumosversion", "uisupporteddevices", "no space left", "device not found",
            "device socket io failed", "devicectl timed out", "tunnel failed", "usbmuxd connection refused", "fairplay",
            "no payload directory", "header padding", "failed to install the app on the device", "dns error",
        ];
        for t in samples {
            let f = classify(t, None, None);
            assert_ne!(f.code, "unknown", "{t}");
            assert_ne!(f.category.as_deref(), Some("unknown"), "{t} -> {}", f.code);
        }
    }

    #[test]
    fn failures_from_older_versions_get_metadata() {
        // A failure stored in state.json before category/retryable existed.
        let old: Failure = serde_json::from_str(r#"{"code":"device_locked","message":"Your device is locked."}"#).unwrap();
        assert_eq!(old.category, None);
        let f = old.annotated();
        assert_eq!(f.category.as_deref(), Some("device"));
        assert_eq!(f.retryable, Some(true));
        // Serialized failures carry the new fields.
        let v = serde_json::to_value(Failure::new("max_certs", "x")).unwrap();
        assert_eq!(v["category"], "apple");
        assert_eq!(v["retryable"], false);
        assert_eq!(cli_steps("max_certs")[0], "loadside certs");
    }
}
