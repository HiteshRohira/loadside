//! `loadside` — command line client for loadsided.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use loadside_core::{
    client::Client,
    paths,
    protocol::{Event, Failure, JobInfo, JobStatus, Prompt, Snapshot},
    state::{AppRecord, ExtensionsMode, GitHubSource, InstallOptions, ReleaseInfo, UpdatePolicy},
};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(
    name = "loadside",
    version,
    about = "Sideload IPAs onto your iPhone/iPad with your Apple ID",
    // At the top, not in after_help: agents read help through `head -40`.
    long_about = "Sideload IPAs onto your iPhone/iPad with your Apple ID\n\n\
        Before installing, run the same `loadside install ...` with --dry-run: it shows the bundle ID, what it replaces and the App IDs it needs, and changes nothing. More for scripts and agents at the end.",
    propagate_version = true,
    after_help = "Scripting / agents:\n  \
        --json prints one JSON document on stdout, for failures too: {\"ok\": false, \"error\": {code, category, message, hint, detail, retryable, next_commands}, \"jobs\": [...]}.\n  \
        Exit codes: 0 ok, 1 failed, 75 failed but retrying (after the hint) is likely to work, 2 bad arguments.\n  \
        Progress goes to stderr: a bar on a terminal, one line per stage otherwise, nothing with --json.\n  \
        Nothing prompts without a terminal: use `login --password-stdin` and answer 2FA with `loadside answer-2fa <CODE>`."
)]
struct Cli {
    /// Print JSON instead of tables (errors too, on stdout)
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum ExtArg {
    /// Register an App ID per extension (default)
    Register,
    /// Sign extensions with the main app's profile
    Reuse,
    /// Remove extensions
    Strip,
}

#[derive(Clone, Copy, ValueEnum)]
enum PolicyArg {
    /// Download and install as soon as a new release appears
    Immediate,
    /// Install the new release the next time the app refreshes
    OnRefresh,
    /// Notify only; update when you run `loadside update`
    Manual,
}

impl From<PolicyArg> for UpdatePolicy {
    fn from(p: PolicyArg) -> Self {
        match p {
            PolicyArg::Immediate => UpdatePolicy::Immediate,
            PolicyArg::OnRefresh => UpdatePolicy::OnRefresh,
            PolicyArg::Manual => UpdatePolicy::Manual,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Daemon, account and device overview
    Status,
    /// Sign in with your Apple ID
    Login {
        #[arg(long)]
        email: Option<String>,
        /// Don't store the password in the Keychain (disables unattended refresh)
        #[arg(long)]
        no_remember: bool,
        /// Read the password from stdin; 2FA is answered in the Loadside app
        /// or with `loadside answer-2fa <CODE>` (from another shell)
        #[arg(long)]
        password_stdin: bool,
    },
    /// Answer an open 2FA prompt (code as argument, or on stdin)
    #[command(name = "answer-2fa")]
    Answer2fa {
        /// The 6-digit code (read from stdin if omitted)
        code: Option<String>,
    },
    /// Sign out and forget the saved password
    Logout,
    /// List developer teams, or select one
    Team { team_id: Option<String> },
    /// List connected devices
    Devices,
    /// Show what's inside an IPA
    Inspect { path: PathBuf },
    /// Sign and install an IPA (from a local file or a GitHub repository)
    ///
    /// Add --dry-run first to see the bundle IDs it would sign as, whether it
    /// replaces a copy on the phone, and how many of the account's 10 App IDs it
    /// needs. It signs and registers nothing, and exits 1 if it wouldn't fit.
    ///
    /// The bundle ID is picked for you: an app Loadside already tracks keeps its
    /// ID; a new app keeps its own if a free account already has all its App
    /// IDs (e.g. built in Xcode), else ".TEAMID" is added. Override with
    /// --exact-bundle-id or --suffix-bundle-id.
    Install {
        /// Local .ipa or .app path (omit when using --github)
        path: Option<PathBuf>,
        /// Download and track releases from a GitHub repo (owner/repo or URL)
        #[arg(long, value_name = "OWNER/REPO")]
        github: Option<String>,
        /// When to install new GitHub releases (used with --github)
        #[arg(long, value_enum, default_value_t = PolicyArg::OnRefresh)]
        update_policy: PolicyArg,
        /// Include GitHub prereleases (used with --github)
        #[arg(long)]
        prereleases: bool,
        /// Substring or wildcard filter when a GitHub release has multiple .ipa assets
        #[arg(long, value_name = "PATTERN")]
        asset: Option<String>,
        /// Device UDID (defaults to the only connected device)
        #[arg(short, long)]
        device: Option<String>,
        /// Sign as this bundle ID (the team ID is appended unless --exact-bundle-id)
        #[arg(long)]
        bundle_id: Option<String>,
        /// Keep the app's own bundle IDs (no ".TEAMID" suffix) and its own app
        /// groups, reusing App IDs the team already has (e.g. ones Xcode
        /// registered). Replaces a copy Xcode installed, keeping its data.
        /// Remembered for refreshes and updates. On by default when a free
        /// account already has all of the app's own App IDs.
        #[arg(long, visible_alias = "keep-bundle-id", conflicts_with = "suffix_bundle_id")]
        exact_bundle_id: bool,
        /// Always add ".TEAMID" to the bundle IDs, so the app installs next to a
        /// copy from Xcode or the App Store (registers its own App IDs)
        #[arg(long)]
        suffix_bundle_id: bool,
        /// Only show what it would cost in App IDs; sign and install nothing
        #[arg(long, conflicts_with_all = ["detach", "export", "no_install"])]
        dry_run: bool,
        /// Home screen name
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_enum, default_value_t = ExtArg::Register)]
        extensions: ExtArg,
        /// No effect: Watch apps can't be signed and are always removed
        #[arg(long, hide = true)]
        keep_watch: bool,
        /// Keep UISupportedDevices restrictions
        #[arg(long)]
        keep_device_restrictions: bool,
        /// Show the app's Documents in Files / Finder
        #[arg(long)]
        file_sharing: bool,
        #[arg(long)]
        increased_memory_limit: bool,
        /// .dylib / .framework / .deb / .bundle to inject (repeatable)
        #[arg(long = "inject", value_name = "FILE")]
        inject: Vec<PathBuf>,
        /// Also save the signed IPA here
        #[arg(long, value_name = "OUT.ipa")]
        export: Option<PathBuf>,
        /// Only sign/export, don't install
        #[arg(long)]
        no_install: bool,
        /// Don't auto-refresh this app
        #[arg(long)]
        no_auto_refresh: bool,
        /// Install even if the IPA is FairPlay encrypted
        #[arg(long)]
        allow_encrypted: bool,
        /// Let AltStore/SideStore/LiveContainer receive your signing certificate
        /// and private key (they need it to refresh themselves)
        #[arg(long)]
        allow_signing_key: bool,
        /// Queue the job and return immediately
        #[arg(long)]
        detach: bool,
    },
    /// List installed apps and their expiry
    Apps,
    /// Connect or configure GitHub release tracking for an installed app
    Track {
        app_id: String,
        /// GitHub repository (owner/repo or URL)
        repo: Option<String>,
        /// When to install new releases
        #[arg(long, value_enum)]
        policy: Option<PolicyArg>,
        /// Track prereleases
        #[arg(long, conflicts_with = "no_prereleases")]
        prereleases: bool,
        /// Only track stable releases
        #[arg(long)]
        no_prereleases: bool,
        /// Substring or wildcard filter for releases with multiple .ipa assets (empty to clear)
        #[arg(long)]
        asset: Option<String>,
        /// Disconnect GitHub release tracking from this app
        #[arg(long)]
        disconnect: bool,
    },
    /// Check GitHub for newer releases (for one app or all tracked apps)
    CheckUpdates {
        app_id: Option<String>,
    },
    /// Download and install the latest GitHub release for a tracked app
    Update {
        app_id: String,
        #[arg(long)]
        detach: bool,
    },
    /// Save or clear an optional GitHub token in Keychain (for private repos / higher rate limits)
    GithubToken {
        /// Remove the saved GitHub token
        #[arg(long)]
        clear: bool,
        /// Read the token from stdin instead of prompting
        #[arg(long, conflicts_with = "clear")]
        stdin: bool,
    },
    /// Re-sign and reinstall an app now (or all with --all)
    Refresh {
        app_id: Option<String>,
        #[arg(long)]
        all: bool,
        /// Put back an app that was deleted from the device
        #[arg(long, conflicts_with = "all")]
        reinstall: bool,
        #[arg(long)]
        detach: bool,
    },
    /// Forget an app (optionally deleting it from the device)
    Remove {
        app_id: String,
        #[arg(long)]
        uninstall: bool,
    },
    /// Turn auto-refresh on/off for an app
    AutoRefresh { app_id: String, #[arg(value_parser = ["on", "off"])] state: String },
    /// App IDs on your account (free accounts: 10 at a time, each lasting
    /// 7 days), and which tracked apps' next refresh registers them again
    AppIds,
    /// Development certificates on your account
    Certs,
    /// Revoke a development certificate by serial number
    RevokeCert { serial: String },
    /// Recent jobs
    Jobs,
    /// Recent daemon logs
    Logs {
        #[arg(short = 'n', default_value_t = 100)]
        limit: usize,
        /// Keep streaming new lines
        #[arg(short, long, conflicts_with = "job")]
        follow: bool,
        /// Only the lines logged while this job ran (see `loadside jobs`)
        #[arg(long, value_name = "JOB_ID")]
        job: Option<String>,
    },
    /// Show or change settings: `config`, `config KEY VALUE`
    Config { key: Option<String>, value: Option<String> },
    /// Forget the anisette machine identity (fixes some sign-in errors)
    ResetAnisette,
    /// Check everything Loadside needs (account, device, Developer Mode, Wi-Fi sync).
    /// Exits 1 when something must be fixed first.
    Doctor,
    /// Turn on "Show this iPhone when on Wi-Fi" (USB), so it works over the same Wi-Fi
    WifiSync {
        #[arg(short, long)]
        device: Option<String>,
    },
    /// Make the Developer Mode switch appear on the device (USB)
    DevMode {
        #[arg(short, long)]
        device: Option<String>,
    },
    /// Manage the background daemon
    Daemon {
        #[command(subcommand)]
        cmd: DaemonCmd,
    },
}

#[derive(Subcommand)]
enum DaemonCmd {
    /// Install the LaunchAgent so loadsided runs at login
    Install {
        /// Path to the loadsided binary (default: next to this binary)
        #[arg(long)]
        bin: Option<PathBuf>,
    },
    /// Remove the LaunchAgent and stop the daemon
    Uninstall,
    Start,
    Stop,
    Restart,
    Status,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();
    let json = cli.json;
    if let Err(e) = run(cli).await {
        // Already printed in full (job failures, doctor) — just exit.
        if let Some(r) = e.downcast_ref::<Reported>() {
            std::process::exit(r.0);
        }
        let f = failure_of(&e);
        if json {
            println!("{}", serde_json::to_string_pretty(&json!({ "ok": false, "error": failure_json(&f, None) })).unwrap_or_default());
        } else {
            eprint!("{}", render_failure(&f, None));
        }
        std::process::exit(exit_code(&f));
    }
}

/// The command failed and already printed why; exit with this code.
#[derive(Debug)]
struct Reported(i32);
impl std::fmt::Display for Reported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit {}", self.0)
    }
}
impl std::error::Error for Reported {}

/// Any error as a [`Failure`]: the daemon's own, or one made from a CLI
/// error (bad arguments, missing file, ...).
fn failure_of(e: &anyhow::Error) -> Failure {
    match e.chain().find_map(|c| c.downcast_ref::<Failure>()) {
        Some(f) => f.clone().annotated(),
        None => {
            let text = format!("{e:#}");
            // `daemon` subcommands tag errors as "[code] message".
            match text.strip_prefix('[').and_then(|t| t.split_once("] ")) {
                Some((code, msg)) if !code.is_empty() && code.chars().all(|c| c.is_ascii_lowercase() || c == '_') => {
                    let mut f = Failure::new(code, msg);
                    if f.category.as_deref() == Some("unknown") {
                        f.category = Some("loadside".into());
                    }
                    f
                }
                _ => Failure::new("cli", text),
            }
        }
    }
}

/// 75 (EX_TEMPFAIL) when retrying is likely to help, else 1.
fn exit_code(f: &Failure) -> i32 {
    if f.retryable == Some(true) { 75 } else { 1 }
}

/// Commands that help, with the job's log first when there is one.
fn next_commands(f: &Failure, job_id: Option<&str>) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    if let Some(j) = job_id {
        v.push(format!("loadside logs --job {j}"));
    }
    let hint = f.hint.as_deref().unwrap_or("");
    v.extend(
        loadside_core::errors::cli_steps(&f.code)
            .iter()
            // The preflight's hint names these only when they'd make it fit.
            .filter(|s| f.code != "app_id_limit" || !s.contains("--exact-bundle-id") || hint.contains("--exact-bundle-id"))
            .filter(|s| f.code != "app_id_limit" || !s.contains("--extensions strip") || hint.to_lowercase().contains("extensions"))
            .map(|s| s.to_string()),
    );
    v
}

fn failure_json(f: &Failure, job_id: Option<&str>) -> Value {
    let mut v = json!(f);
    v["next_commands"] = json!(next_commands(f, job_id));
    v
}

fn retry_note(f: &Failure) -> &'static str {
    match f.retryable {
        Some(true) => "retrying is likely to help",
        Some(false) => "retrying as is won't help",
        None => "unknown whether retrying helps",
    }
}

/// The text block printed for a failure: what failed, why (the underlying
/// error), what to do, and commands to run.
fn render_failure(f: &Failure, job_id: Option<&str>) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "error: {}", f.message);
    let _ = writeln!(out, "  code:  {} ({}; {})", f.code, f.category.as_deref().unwrap_or("unknown"), retry_note(f));
    if let Some(d) = f.detail.as_deref().map(str::trim).filter(|d| !d.is_empty() && *d != f.message) {
        let d = loadside_core::errors::truncate_chars(d, 1500);
        let mut lines = d.lines();
        if let Some(first) = lines.next() {
            let _ = writeln!(out, "  cause: {first}");
        }
        for l in lines {
            let _ = writeln!(out, "         {l}");
        }
    }
    if let Some(h) = &f.hint {
        let _ = writeln!(out, "  next:  {h}");
    }
    for (i, c) in next_commands(f, job_id).iter().enumerate() {
        let _ = writeln!(out, "  {}{c}", if i == 0 { "run:   $ " } else { "       $ " });
    }
    out
}

async fn call(c: &Client, method: &str, params: Value) -> Result<Value> {
    c.call(method, params).await.map_err(anyhow::Error::new)
}

fn stdin_is_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}

/// Print `text`, or with --json `{"ok": true, ...extra}`.
fn done(json_out: bool, text: &str, extra: Value) {
    if json_out {
        let mut v = json!({ "ok": true });
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    } else {
        println!("{text}");
    }
}

fn cli_for_action(a: &Value) -> Option<String> {
    let dev = a["device_udid"].as_str().map(|u| format!(" -d {u}")).unwrap_or_default();
    Some(match a["id"].as_str()? {
        "login" => "loadside login".into(),
        "enable_wifi_sync" => format!("loadside wifi-sync{dev}"),
        "reveal_developer_mode" => format!("loadside dev-mode{dev}"),
        "refresh_devices" => "loadside devices".into(),
        "open_settings" => "loadside config anisette_url https://your-anisette-server".into(),
        "open_url" => format!("open {}", a["url"].as_str()?),
        _ => return None,
    })
}

/// How a device is connected, e.g. "usb", "wifi" or "wifi, direct".
fn route(connection: &str, direct: bool) -> String {
    if direct { format!("{connection}, direct") } else { connection.to_string() }
}

/// The device to act on: the given UDID, or the only (USB) device.
async fn pick_device(c: &Client, wanted: Option<String>, usb_only: bool) -> Result<String> {
    if let Some(u) = wanted {
        return Ok(u);
    }
    let devs = call(c, "devices", json!({})).await?.as_array().cloned().unwrap_or_default();
    let devs: Vec<Value> = devs.into_iter().filter(|d| !usb_only || d["connection"] == "usb").collect();
    match devs.as_slice() {
        [one] => Ok(one["udid"].as_str().unwrap_or("").to_string()),
        [] if usb_only => Err(Failure::new("needs_usb", "No device on USB. This step only works over a cable.")
            .with_hint("Connect it with a cable, unlock it and tap Trust.")
            .into()),
        [] => Err(Failure::new("device_not_found", "No device connected.").with_hint("Run `loadside doctor` to see why.").into()),
        many => {
            let list = many
                .iter()
                .map(|d| format!("{} ({})", d["udid"].as_str().unwrap_or(""), d["name"].as_str().unwrap_or("")))
                .collect::<Vec<_>>()
                .join(", ");
            Err(Failure::new("choose_device", "More than one device is connected.")
                .with_hint(format!("Pick one with -d <UDID>: {list}"))
                .into())
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    if let Cmd::Daemon { cmd } = &cli.cmd {
        return daemon_cmd(cmd, cli.json).await;
    }
    let c = connect().await?;
    let json_out = cli.json;
    let print = |v: &Value| println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());

    match cli.cmd {
        Cmd::Status => {
            let snap: Snapshot = serde_json::from_value(call(&c, "status", json!({})).await?)?;
            if json_out {
                print(&json!(snap));
                return Ok(());
            }
            println!("loadsided {} (pid {})", snap.version, snap.pid);
            match &snap.account {
                Some(a) => println!(
                    "Account:  {} — {}{}",
                    a.email,
                    a.team_name.clone().unwrap_or_default(),
                    if snap.logged_in { "" } else { "  (session will be renewed on next use)" }
                ),
                None => println!("Account:  not signed in (run `loadside login`)"),
            }
            println!("Devices:  {}", if snap.devices.is_empty() { "none connected".to_string() } else { snap.devices.iter().map(|d| format!("{} [{}]", d.name, route(&d.connection, d.direct))).collect::<Vec<_>>().join(", ") });
            for m in &snap.missing_devices {
                println!("          {} (checked {})", m.summary, rel(m.checked_at));
                println!("          → {}", m.hint);
            }
            println!("Apps:     {}", snap.apps.len());
            if let Some(b) = &snap.app_id_budget {
                if let (Some(a), Some(m)) = (b.available, b.max) {
                    let next = b.next_free_at.map(|t| format!(", next frees up {}", rel(t))).unwrap_or_default();
                    println!("App IDs:  {a} of {m} available (as of {}{next})", rel(b.checked_at));
                }
            }
            println!("Auto-refresh: {} (when < {}h left){}", if snap.config.auto_refresh { "on" } else { "off" }, snap.config.refresh_threshold_hours,
                snap.next_check_at.map(|t| format!(", next check {}", rel(t))).unwrap_or_default());
            let running: Vec<_> = snap.jobs.iter().filter(|j| matches!(j.status, JobStatus::Queued | JobStatus::Running)).collect();
            for j in running {
                println!("Job:      {} — {} {:.0}%", j.title, j.stage, j.progress * 100.0);
            }
            if snap.account.as_ref().and_then(|a| a.is_free) != Some(false) {
                print_renewals(&snap.app_id_renewals);
            }
        }
        Cmd::Login { email, no_remember, password_stdin: true } => {
            let email = email.context("--email is required with --password-stdin")?;
            if stdin_is_terminal() {
                bail!("--password-stdin reads a pipe or file (it would echo a typed password). Run `loadside login` to type it instead.");
            }
            let mut password = String::new();
            std::io::stdin().read_line(&mut password)?;
            // Register as a client that can answer prompts, so a 2FA request
            // stays open for the app or `loadside answer-2fa` instead of
            // being cancelled when no window is open.
            subscribe(&c).await?;
            let password = password.trim_end_matches(['\r', '\n']).to_string();
            // Prompts (2FA) are explained on stderr; they're answered with
            // `loadside answer-2fa` or in the app while this waits.
            let fut = c.call("login", json!({ "email": email.trim(), "password": password, "remember": !no_remember }));
            let v = with_prompts(&c, fut).await?;
            let name = v.pointer("/account/team_name").and_then(Value::as_str).unwrap_or("");
            done(json_out, &format!("✓ Signed in ({name})"), json!({ "account": v.get("account"), "teams": v.get("teams") }));
        }
        Cmd::Answer2fa { code } => {
            let code = match code {
                Some(c) => c,
                None => {
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line
                }
            };
            let code: String = code.chars().filter(|ch| ch.is_ascii_digit()).collect();
            if code.is_empty() {
                bail!("no code given (pass it as an argument or on stdin)");
            }
            let snap: Snapshot = serde_json::from_value(call(&c, "status", json!({})).await?)?;
            let Some(p) = snap.prompts.iter().find(|p| p.kind == "two_factor") else {
                return Err(Failure::new("no_prompt", "No 2FA prompt is open.")
                    .with_hint("A code can only be entered while a sign-in is waiting for one: start `loadside login --email <APPLE_ID> --password-stdin` (or an install that needs to sign in) first, then answer from another shell.")
                    .into());
            };
            call(&c, "respond", json!({ "prompt_id": p.id, "value": { "SubmitCode": code } })).await?;
            done(json_out, "✓ Code sent", json!({}));
        }
        Cmd::Login { email, no_remember, password_stdin: false } => {
            if !stdin_is_terminal() {
                return Err(Failure::new("needs_terminal", "There's no terminal to type the password in.")
                    .with_hint("Pipe it instead: `loadside login --email <APPLE_ID> --password-stdin < password-file`, then answer 2FA with `loadside answer-2fa <CODE>` from another shell.")
                    .into());
            }
            let email = match email {
                Some(e) => e,
                None => prompt_line("Apple ID email: ")?,
            };
            let password = rpassword::prompt_password("Password: ")?;
            subscribe(&c).await?;
            let fut = c.call("login", json!({ "email": email, "password": password, "remember": !no_remember }));
            let v = with_prompts(&c, fut).await?;
            let name = v.pointer("/account/team_name").and_then(Value::as_str).unwrap_or("");
            if json_out {
                done(true, "", json!({ "account": v.get("account"), "teams": v.get("teams") }));
                return Ok(());
            }
            println!("✓ Signed in ({name})");
            if let Some(teams) = v.get("teams").and_then(Value::as_array).filter(|t| t.len() > 1) {
                println!("This account has {} teams; switch with `loadside team <TEAM_ID>`:", teams.len());
                for t in teams {
                    println!("  {}  {}", t["team_id"].as_str().unwrap_or(""), t["name"].as_str().unwrap_or(""));
                }
            }
        }
        Cmd::Logout => {
            call(&c, "logout", json!({})).await?;
            done(json_out, "Signed out.", json!({}));
        }
        Cmd::Team { team_id } => match team_id {
            Some(id) => {
                call(&c, "select_team", json!({ "team_id": id })).await?;
                done(json_out, "Team selected.", json!({ "team_id": id }));
            }
            None => {
                subscribe(&c).await?;
                let v = with_prompts(&c, c.call("teams", json!({}))).await?;
                if json_out {
                    print(&v);
                } else {
                    let sel = v["selected"].as_str().unwrap_or("");
                    for t in v["teams"].as_array().cloned().unwrap_or_default() {
                        let id = t["team_id"].as_str().unwrap_or("");
                        println!("{} {}  {}{}", if id == sel { "*" } else { " " }, id, t["name"].as_str().unwrap_or(""), if t["is_free"].as_bool() == Some(true) { "  (free)" } else { "" });
                    }
                }
            }
        },
        Cmd::Devices => {
            let v = call(&c, "devices", json!({ "refresh": true })).await?;
            if json_out {
                print(&v);
                return Ok(());
            }
            let devs = v.as_array().cloned().unwrap_or_default();
            if devs.is_empty() {
                // The listing just looked for every known device: say what it found.
                let snap: Snapshot = serde_json::from_value(call(&c, "status", json!({})).await?)?;
                if snap.missing_devices.is_empty() {
                    println!("No devices. Connect your iPhone/iPad with a cable, unlock it and tap Trust.");
                } else {
                    println!("No devices connected.");
                }
                for m in &snap.missing_devices {
                    println!("  {}\n    → {}", m.summary, m.hint);
                }
            }
            for d in devs {
                let dm = match d["developer_mode"].as_bool() {
                    Some(true) => "Developer Mode on",
                    Some(false) => "Developer Mode OFF (Settings → Privacy & Security)",
                    None => "",
                };
                let direct = d["direct"].as_bool() == Some(true);
                let conn = route(d["connection"].as_str().unwrap_or(""), direct);
                println!(
                    "{}  {}  {} iOS {}  [{}]  {}{}",
                    d["udid"].as_str().unwrap_or(""),
                    d["name"].as_str().unwrap_or(""),
                    d["model"].as_str().unwrap_or(""),
                    d["ios_version"].as_str().unwrap_or("?"),
                    conn,
                    dm,
                    match d["wifi_sync"].as_bool() {
                        Some(true) => "  · Wi-Fi sync on",
                        Some(false) => "  · Wi-Fi sync off (`loadside wifi-sync`)",
                        None => "",
                    }
                );
                if direct {
                    println!("    macOS can't discover it on this network, so Loadside connects to it directly.");
                }
                if let Some(p) = d["problem"].as_str() {
                    println!("    ⚠ {p}");
                }
            }
        }
        Cmd::Doctor => {
            let v = call(&c, "setup_status", json!({ "force": true })).await?;
            if json_out {
                print(&v);
                return if v["ready"].as_bool() == Some(true) { Ok(()) } else { Err(Reported(1).into()) };
            }
            let mut group = String::new();
            for chk in v["checks"].as_array().cloned().unwrap_or_default() {
                let g = chk["group"].as_str().unwrap_or("");
                if g != group {
                    group = g.to_string();
                    println!("\n{}", if g == "optional" { "Optional" } else { "Essentials" });
                }
                let icon = match chk["status"].as_str().unwrap_or("") {
                    "ok" => "✓",
                    "action" => "→",
                    "warning" => "!",
                    "error" => "✗",
                    "pending" => "…",
                    _ => "○",
                };
                println!("  {icon} {:<34} {}", chk["title"].as_str().unwrap_or(""), chk["summary"].as_str().unwrap_or(""));
                if matches!(chk["status"].as_str(), Some("action" | "warning" | "error")) {
                    if let Some(d) = chk["detail"].as_str() {
                        for line in d.lines() {
                            println!("      {line}");
                        }
                    }
                    for a in chk["actions"].as_array().cloned().unwrap_or_default() {
                        if let Some(cmd) = cli_for_action(&a) {
                            println!("      $ {cmd}");
                        }
                    }
                }
            }
            println!();
            if v["ready"].as_bool() == Some(true) {
                println!("Ready to install.");
            } else {
                println!("Fix the items marked → or ✗ above, then run `loadside doctor` again.");
                return Err(Reported(1).into());
            }
        }
        Cmd::WifiSync { device } => {
            let udid = pick_device(&c, device, true).await?;
            call(&c, "enable_wifi_sync", json!({ "udid": udid })).await?;
            done(json_out, "✓ Wi-Fi sync on. The device shows up over Wi-Fi while it's on the same network as this Mac.", json!({ "udid": udid }));
        }
        Cmd::DevMode { device } => {
            let udid = pick_device(&c, device, true).await?;
            call(&c, "reveal_developer_mode", json!({ "udid": udid })).await?;
            done(json_out, "✓ On the device: Settings → Privacy & Security → Developer Mode → On, then restart and confirm.", json!({ "udid": udid }));
        }
        Cmd::Inspect { path } => {
            let staged = stage(&path)?;
            let v = call(&c, "inspect", json!({ "path": staged })).await;
            // Only ever delete the per-call folder we created inside Incoming
            // (stage() hands back paths already inside Loadside's folder as is).
            let created = abs(&path).map(PathBuf::from).ok() != Some(PathBuf::from(&staged));
            let staged = Path::new(&staged);
            if let Some(dir) = staged.parent().filter(|d| created && d.parent() == Some(paths::incoming_dir().as_path())) {
                let _ = std::fs::remove_dir_all(dir);
            }
            let v = v?;
            if json_out {
                print(&v);
                return Ok(());
            }
            let i = &v["info"];
            println!("{} {} ({})", i["name"].as_str().unwrap_or(""), i["version"].as_str().unwrap_or(""), i["bundle_id"].as_str().unwrap_or(""));
            println!("Minimum iOS: {}", i["minimum_os"].as_str().unwrap_or("?"));
            println!("Size: {:.1} MB", i["size_bytes"].as_f64().unwrap_or(0.0) / 1e6);
            for b in i["sub_bundles"].as_array().cloned().unwrap_or_default() {
                println!("  {} {} ({})", if b["kind"] == "watch" { "⌚" } else { "◦" }, b["name"].as_str().unwrap_or(""), b["bundle_id"].as_str().unwrap_or(""));
            }
            if i["encrypted"].as_bool() == Some(true) {
                println!("⚠ FairPlay encrypted — will not launch when sideloaded.");
            }
            println!("App IDs needed (default options): {}", v["app_ids_needed"]);
        }
        Cmd::Install {
            path, github, update_policy, prereleases, asset, device, bundle_id, exact_bundle_id, suffix_bundle_id, dry_run, name, extensions, keep_watch,
            keep_device_restrictions, file_sharing, increased_memory_limit, inject, export, no_install, no_auto_refresh, allow_encrypted,
            allow_signing_key, detach,
        } => {
            if no_install && export.is_none() {
                bail!("--no-install needs --export <OUT.ipa> (otherwise the signed app would be thrown away)");
            }
            if path.is_none() && github.is_none() {
                bail!("give an .ipa path or --github <owner/repo>");
            }
            if keep_watch {
                eprintln!("note: --keep-watch has no effect; Apple Watch apps can't be signed and are always removed");
            }
            // Remember which copies this command made, so only those are cleaned up.
            let mut made: Vec<PathBuf> = Vec::new();
            let inject = inject
                .iter()
                .map(|p| {
                    let s = PathBuf::from(stage(p)?);
                    if abs(p).map(PathBuf::from).ok() != Some(s.clone()) {
                        made.push(s.clone());
                    }
                    Ok(s)
                })
                .collect::<Result<Vec<_>>>()?;
            let options = InstallOptions {
                bundle_id,
                exact_bundle_id,
                display_name: name,
                remove_supported_devices: !keep_device_restrictions,
                strip_watch_app: !keep_watch,
                extensions: match extensions {
                    ExtArg::Register => ExtensionsMode::RegisterAll,
                    ExtArg::Reuse => ExtensionsMode::ReuseMain,
                    ExtArg::Strip => ExtensionsMode::Strip,
                },
                file_sharing,
                increased_memory_limit,
                inject,
                auto_refresh: !no_auto_refresh,
                allow_encrypted,
                allow_signing_key,
            };
            // Neither flag: the daemon keeps the app's own bundle IDs when the
            // account already has them.
            let auto_bundle_id = !exact_bundle_id && !suffix_bundle_id;
            let export = export.map(|p| abs(&p)).transpose()?;
            // Interactive: answers a 2FA prompt if signing in is needed.
            if !detach {
                subscribe(&c).await?;
            }

            let mut staged = made;
            let (staged_path, github_source) = match (path, github) {
                (Some(p), gh) => {
                    let sp = stage(&p)?;
                    if abs(&p).map(PathBuf::from).ok() != Some(PathBuf::from(&sp)) {
                        staged.push(PathBuf::from(&sp));
                    }
                    let gh_src = match gh {
                        Some(repo_in) => {
                            let repo = loadside_core::github::parse_repo(&repo_in).map_err(anyhow::Error::new)?;
                            eprintln!("Note: Only track GitHub repositories from developers you trust; future releases will be signed with your Apple ID.");
                            Some(GitHubSource {
                                repo,
                                asset_pattern: asset.filter(|s| !s.trim().is_empty()),
                                include_prereleases: prereleases,
                                policy: update_policy.into(),
                                ..Default::default()
                            })
                        }
                        None => None,
                    };
                    (sp, gh_src)
                }
                (None, Some(repo_in)) => {
                    eprintln!("Note: Only install from GitHub repositories of developers you trust; future releases will be signed with your Apple ID.");
                    eprintln!("Downloading latest release from {repo_in}…");
                    let dl = call(&c, "github_download", json!({
                        "repo": repo_in,
                        "include_prereleases": prereleases,
                        "asset_pattern": asset,
                    })).await?;
                    let sp = dl["path"].as_str().context("daemon returned no downloaded path")?.to_string();
                    staged.push(PathBuf::from(&sp));
                    let repo = dl["repo"].as_str().unwrap_or(&repo_in).to_string();
                    let repo_id = dl["repo_id"].as_u64();
                    let rel: ReleaseInfo = match serde_json::from_value(dl["release"].clone()) {
                        Ok(r) => r,
                        Err(e) => {
                            unstage_unused(&c, &staged).await;
                            return Err(e.into());
                        }
                    };
                    let inferred_pattern = dl["asset_pattern"].as_str().map(str::to_string);
                    eprintln!("✓ Downloaded {} ({})", rel.tag, rel.asset.name);
                    let gh_src = GitHubSource {
                        repo,
                        repo_id,
                        asset_pattern: inferred_pattern,
                        include_prereleases: prereleases,
                        policy: update_policy.into(),
                        installed_release_id: Some(rel.release_id),
                        installed_tag: Some(rel.tag),
                        installed_asset_name: Some(rel.asset.name),
                        last_checked_at: Some(loadside_core::now()),
                        ..Default::default()
                    };
                    (sp, Some(gh_src))
                }
                (None, None) => unreachable!(),
            };

            if dry_run {
                let r = with_prompts(&c, c.call("plan", json!({
                    "path": staged_path, "options": options, "auto_bundle_id": auto_bundle_id, "device_udid": device,
                }))).await;
                unstage_unused(&c, &staged).await;
                let v = r?;
                // Exit 1 when it wouldn't fit, so scripts can check first.
                return if print_plan(&v, json_out) { Ok(()) } else { Err(Reported(1).into()) };
            }

            let v = match call(&c, "install", json!({
                "path": staged_path, "device_udid": device, "options": options,
                "export_path": export, "install": !no_install, "github": github_source, "auto_bundle_id": auto_bundle_id,
            })).await {
                Ok(v) => v,
                Err(e) => {
                    unstage_unused(&c, &staged).await;
                    return Err(e);
                }
            };
            let job = v["job_id"].as_str().unwrap_or("").to_string();
            if detach {
                // The daemon sweeps leftovers it no longer needs.
                done(json_out, &format!("Queued job {job}"), json!({ "job_ids": [job] }));
            } else {
                let r = follow_jobs(&c, std::slice::from_ref(&job), json_out).await;
                unstage_unused(&c, &staged).await;
                report_success(&c, &r?, json_out).await;
            }
        }
        Cmd::Apps => {
            let v = call(&c, "apps", json!({})).await?;
            if json_out {
                print(&v);
                return Ok(());
            }
            let apps: Vec<AppRecord> = serde_json::from_value(v)?;
            if apps.is_empty() {
                println!("No apps yet. Install one with `loadside install App.ipa` or `loadside install --github owner/repo`.");
            }
            for a in apps {
                let exp = match a.expires_at {
                    Some(e) => format!("expires {}", rel(e)),
                    None => "expiry unknown".into(),
                };
                let mut flags: Vec<String> = Vec::new();
                if !a.options.auto_refresh {
                    flags.push("auto-refresh off".into());
                }
                if a.options.exact_bundle_id {
                    flags.push("exact bundle ID".into());
                }
                if a.on_device == Some(false) {
                    flags.push("not on device".into());
                }
                if let Some(gh) = &a.github {
                    let pol = match gh.policy {
                        UpdatePolicy::Immediate => "immediate",
                        UpdatePolicy::OnRefresh => "on-refresh",
                        UpdatePolicy::Manual => "manual",
                    };
                    flags.push(format!("github: {} ({pol})", gh.repo));
                    if let Some(avail) = &gh.available_release {
                        flags.push(format!("update {} available", avail.tag));
                    }
                }
                let flag_str = if flags.is_empty() { String::new() } else { format!("  [{}]", flags.join(", ")) };
                println!("{}  {} {}  on {}  {}{flag_str}", a.id, a.name, a.version.unwrap_or_default(), a.device_name, exp);
                if let Some(e) = a.last_error {
                    println!("          ⚠ last job failed: {}", e.message);
                }
                if let Some(e) = a.github.as_ref().and_then(|g| g.last_check_error.as_ref()) {
                    println!("          ⚠ github check failed: {}", e.message);
                }
            }
        }
        Cmd::Track { app_id, repo, policy, prereleases, no_prereleases, asset, disconnect } => {
            let mut params = json!({ "app_id": app_id, "disconnect": disconnect });
            if let Some(r) = repo {
                if !disconnect {
                    eprintln!("Note: Only connect GitHub repositories from developers you trust; future releases will be signed with your Apple ID.");
                }
                params["repo"] = json!(r);
            }
            if let Some(p) = policy {
                params["policy"] = json!(UpdatePolicy::from(p));
            }
            if prereleases {
                params["include_prereleases"] = json!(true);
            } else if no_prereleases {
                params["include_prereleases"] = json!(false);
            }
            if let Some(a) = asset {
                params["asset_pattern"] = if a.trim().is_empty() { Value::Null } else { json!(a) };
            }
            call(&c, "set_app_github", params).await?;
            done(json_out, if disconnect { "Disconnected GitHub release tracking." } else { "✓ GitHub release tracking updated." }, json!({}));
        }
        Cmd::CheckUpdates { app_id } => {
            let v = call(&c, "check_updates", json!({ "app_id": app_id, "force": true })).await?;
            if json_out {
                print(&v);
                return Ok(());
            }
            let checked = v["checked"].as_u64().unwrap_or(0);
            let avail = v["updates_available"].as_u64().unwrap_or(0);
            let failed = v["failed"].as_u64().unwrap_or(0);
            if failed > 0 {
                println!("Checked {checked} repo{}. {avail} update{} available, {failed} check{} failed (run `loadside apps` for details).",
                    if checked == 1 { "" } else { "s" },
                    if avail == 1 { "" } else { "s" },
                    if failed == 1 { "" } else { "s" });
            } else {
                println!("Checked {checked} repo{}. {avail} update{} available.",
                    if checked == 1 { "" } else { "s" },
                    if avail == 1 { "" } else { "s" });
            }
        }
        Cmd::Update { app_id, detach } => {
            if !detach {
                subscribe(&c).await?;
            }
            let v = call(&c, "update_release", json!({ "app_id": app_id })).await?;
            let job = v["job_id"].as_str().unwrap_or("").to_string();
            if detach {
                done(json_out, &format!("Queued job {job}"), json!({ "job_ids": [job] }));
            } else {
                let jobs = follow_jobs(&c, std::slice::from_ref(&job), json_out).await?;
                report_success(&c, &jobs, json_out).await;
            }
        }
        Cmd::GithubToken { clear, stdin } => {
            if clear {
                call(&c, "set_github_token", json!({ "token": Value::Null })).await?;
                done(json_out, "Removed GitHub token from Keychain.", json!({}));
            } else {
                let tok = if stdin {
                    let mut t = String::new();
                    std::io::stdin().read_line(&mut t)?;
                    t
                } else if stdin_is_terminal() {
                    rpassword::prompt_password("GitHub personal access token: ")?
                } else {
                    bail!("no terminal to type the token in; pipe it with `loadside github-token --stdin < token-file`");
                };
                let tok = tok.trim().to_string();
                if tok.is_empty() {
                    bail!("no token entered (use --clear to remove an existing token)");
                }
                call(&c, "set_github_token", json!({ "token": tok })).await?;
                done(json_out, "✓ GitHub token saved in Keychain.", json!({}));
            }
        }
        Cmd::Refresh { app_id, all, reinstall, detach } => {
            if !detach {
                subscribe(&c).await?;
            }
            let jobs: Vec<String> = if all {
                serde_json::from_value(call(&c, "refresh_all", json!({})).await?["job_ids"].clone())?
            } else {
                let id = app_id.context("give an app id (see `loadside apps`) or --all")?;
                vec![call(&c, "refresh", json!({ "app_id": id, "reinstall": reinstall })).await?["job_id"].as_str().unwrap_or("").to_string()]
            };
            if jobs.is_empty() {
                done(json_out, "Nothing to refresh (are the devices connected?).", json!({ "job_ids": [] }));
            } else if detach {
                let text = jobs.iter().map(|j| format!("Queued job {j}")).collect::<Vec<_>>().join("\n");
                done(json_out, &text, json!({ "job_ids": jobs }));
            } else {
                let finished = follow_jobs(&c, &jobs, json_out).await?;
                report_success(&c, &finished, json_out).await;
            }
        }
        Cmd::Remove { app_id, uninstall } => {
            call(&c, "remove_app", json!({ "app_id": app_id, "uninstall": uninstall })).await?;
            done(json_out, "Removed.", json!({}));
        }
        Cmd::AutoRefresh { app_id, state } => {
            call(&c, "update_app", json!({ "app_id": app_id, "auto_refresh": state == "on" })).await?;
            done(json_out, &format!("Auto-refresh {state}."), json!({}));
        }
        Cmd::AppIds => {
            subscribe(&c).await?;
            let v = with_prompts(&c, c.call("app_ids", json!({}))).await?;
            if json_out {
                print(&v);
                return Ok(());
            }
            if let (Some(a), Some(m)) = (v["available_quantity"].as_i64(), v["max_quantity"].as_u64()) {
                let next = v["next_free_at"].as_i64().map(|t| format!("; the next one frees up {} ({})", rel(t), fmt_date(t))).unwrap_or_default();
                println!("{a} of {m} App IDs available{next}");
            }
            let apps: Vec<AppRecord> = serde_json::from_value(call(&c, "apps", json!({})).await?).unwrap_or_default();
            for a in v["app_ids"].as_array().cloned().unwrap_or_default() {
                let id = a["identifier"].as_str().unwrap_or("");
                let owner = loadside_core::budget::owner(&apps, id).map(|o| format!("  [{} {}]", o.name, o.id)).unwrap_or_default();
                println!("  {id}  {}{}{owner}", a["name"].as_str().unwrap_or(""),
                    a["expires_at"].as_i64().map(|e| format!("  (expires {})", rel(e))).unwrap_or_default());
            }
            let renewals: Vec<loadside_core::budget::Renewal> = serde_json::from_value(v["renewals"].clone()).unwrap_or_default();
            print_renewals(&renewals);
        }
        Cmd::Certs => {
            subscribe(&c).await?;
            let v = with_prompts(&c, c.call("certs", json!({}))).await?;
            if json_out {
                print(&v);
                return Ok(());
            }
            for cert in v.as_array().cloned().unwrap_or_default() {
                println!("{}  {}  machine: {}{}{}", cert["serial_number"].as_str().unwrap_or(""), cert["name"].as_str().unwrap_or(""),
                    cert["machine_name"].as_str().unwrap_or("?"),
                    cert["expires_at"].as_i64().map(|e| format!("  expires {}", rel(e))).unwrap_or_default(),
                    if cert["ours"].as_bool() == Some(true) { "  (Loadside)" } else { "" });
            }
        }
        Cmd::RevokeCert { serial } => {
            call(&c, "revoke_cert", json!({ "serial_number": serial })).await?;
            done(json_out, "Revoked.", json!({}));
        }
        Cmd::Jobs => {
            let snap: Snapshot = serde_json::from_value(call(&c, "status", json!({})).await?)?;
            if json_out {
                print(&json!(snap.jobs));
                return Ok(());
            }
            for j in snap.jobs.iter().rev() {
                println!("{}  {:<9} {}  {}", j.id, format!("{:?}", j.status).to_lowercase(), j.title,
                    j.error.as_ref().map(|e| format!("{} [{}]", e.message, e.code)).unwrap_or_else(|| j.stage.clone()));
            }
        }
        Cmd::Logs { job: Some(job_id), limit, .. } => {
            let snap: Snapshot = serde_json::from_value(call(&c, "status", json!({})).await?)?;
            let Some(job) = snap.jobs.iter().find(|j| j.id == job_id) else {
                return Err(Failure::new("not_found", format!("No job {job_id}."))
                    .with_hint("The daemon keeps the most recent jobs since it started; see `loadside jobs`. Older lines are in `loadside logs -n 1000`.")
                    .into());
            };
            let lines = job_log(&c, job, limit).await;
            if json_out {
                print(&json!(lines));
            } else {
                for l in &lines {
                    println!("{}", fmt_log(l));
                }
            }
        }
        Cmd::Logs { limit, follow, job: None } => {
            if follow {
                c.call("subscribe", json!({ "interactive": false })).await.map_err(anyhow::Error::new)?;
            }
            let v = call(&c, "logs", json!({ "limit": limit })).await?;
            if json_out && !follow {
                print(&v);
                return Ok(());
            }
            // With --json --follow: one JSON object per line (NDJSON).
            for l in v.as_array().cloned().unwrap_or_default() {
                if json_out {
                    println!("{}", serde_json::to_string(&l).unwrap_or_default());
                } else {
                    println!("{} {:>5} {}", fmt_ts(l["ts"].as_i64().unwrap_or(0)), l["level"].as_str().unwrap_or(""), l["message"].as_str().unwrap_or(""));
                }
            }
            if follow {
                let mut rx = c.take_events().await.context("no event stream")?;
                while let Some(ev) = rx.recv().await {
                    if let Event::Log { line } = ev {
                        if json_out {
                            println!("{}", serde_json::to_string(&line).unwrap_or_default());
                        } else {
                            println!("{}", fmt_log(&line));
                        }
                    }
                }
            }
        }
        Cmd::Config { key, value } => match (key, value) {
            (None, _) => print(&call(&c, "config", json!({})).await?),
            (Some(k), None) => println!("{}", call(&c, "config", json!({})).await?.get(&k).cloned().unwrap_or(Value::Null)),
            (Some(k), Some(v)) => {
                let val: Value = serde_json::from_str(&v).unwrap_or(Value::String(v));
                print(&call(&c, "set_config", json!({ "config": { k: val } })).await?);
            }
        },
        Cmd::ResetAnisette => {
            call(&c, "reset_anisette", json!({})).await?;
            done(json_out, "Machine identity reset. Sign in again with `loadside login`.", json!({}));
        }
        Cmd::Daemon { .. } => unreachable!(),
    }
    Ok(())
}

async fn subscribe(c: &Client) -> Result<()> {
    c.call("subscribe", json!({ "interactive": true })).await.map_err(anyhow::Error::new)?;
    Ok(())
}

/// Await `fut` while answering any prompts the daemon raises on the terminal.
async fn with_prompts<F>(c: &Client, fut: F) -> Result<Value>
where
    F: std::future::Future<Output = Result<Value, Failure>>,
{
    let mut rx = c.take_events().await.context("no event stream")?;
    let mut desk = PromptDesk::default();
    tokio::pin!(fut);
    loop {
        tokio::select! {
            r = &mut fut => return r.map_err(anyhow::Error::new),
            Some(line) = next_line(&mut desk.lines), if desk.pending.is_some() => desk.answer(c, line).await?,
            Some(ev) = rx.recv() => match ev {
                Event::Prompt { prompt } => desk.open(c, prompt).await?,
                Event::PromptClosed { id } => desk.closed(&id),
                _ => {}
            },
        }
    }
}

/// Answers the daemon's prompts (2FA code, certificate to revoke) on the
/// terminal without blocking the event loop. Lines come from one reader
/// thread, so a prompt answered elsewhere (the app, `answer-2fa`) or one that
/// times out doesn't leave the command stuck reading stdin.
#[derive(Default)]
struct PromptDesk {
    lines: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
    pending: Option<Prompt>,
}

/// The next line typed, or never if no reader was started.
async fn next_line(lines: &mut Option<tokio::sync::mpsc::UnboundedReceiver<String>>) -> Option<String> {
    match lines {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

impl PromptDesk {
    async fn open(&mut self, c: &Client, p: Prompt) -> Result<()> {
        // Without a terminal (an agent, a script, a pipe) nothing can be
        // typed: explain how to answer instead of reading an empty line,
        // which would cancel the sign-in.
        if !stdin_is_terminal() {
            return answer_without_terminal(c, &p).await;
        }
        if !matches!(p.kind.as_str(), "two_factor" | "max_certs") {
            return Ok(());
        }
        show_prompt(&p);
        if self.lines.is_none() {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            // A plain thread: it may stay blocked on stdin after the last
            // prompt, and must not keep the process (or runtime) alive.
            std::thread::spawn(move || {
                let stdin = std::io::stdin();
                loop {
                    let mut s = String::new();
                    match stdin.read_line(&mut s) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if tx.send(s.trim_end_matches(['\r', '\n']).to_string()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            self.lines = Some(rx);
        }
        self.pending = Some(p);
        Ok(())
    }

    fn closed(&mut self, id: &str) {
        if self.pending.as_ref().is_some_and(|p| p.id == id) {
            self.pending = None;
            eprintln!("\n(answered elsewhere; continuing)");
        }
    }

    async fn answer(&mut self, c: &Client, line: String) -> Result<()> {
        let Some(p) = self.pending.take() else { return Ok(()) };
        let value = prompt_value(&p, line.trim());
        match c.call("respond", json!({ "prompt_id": p.id, "value": value })).await {
            Ok(_) => Ok(()),
            // Answered in the app or timed out just before this line arrived.
            Err(f) if f.code == "not_found" => {
                eprintln!("(that prompt was already closed; continuing)");
                Ok(())
            }
            Err(f) => Err(anyhow::Error::new(f)),
        }
    }
}

fn show_prompt(p: &Prompt) {
    match p.kind.as_str() {
        "two_factor" => {
            if let Some(e) = p.payload["lastError"].as_str().or(p.payload["last_error"].as_str()) {
                eprintln!("⚠ {e}");
            }
            let numbers = p.payload["numbers"].as_array().cloned().unwrap_or_default();
            let sms = p.payload["sms"].as_bool().unwrap_or(false);
            let unknown = p.payload["unknown"].as_bool().unwrap_or(false);
            eprintln!("{}", if sms { "Enter the code sent by SMS." } else if unknown { "Choose how to receive a verification code." } else { "Enter the 6-digit code shown on your trusted Apple device." });
            if !numbers.is_empty() {
                let list = numbers.iter().map(|n| format!("{} (••{})", n["id"], n["lastTwoDigits"].as_str().unwrap_or(""))).collect::<Vec<_>>().join(", ");
                eprintln!("  Type `sms <id>` to get a text instead: {list}");
            }
            eprint!("Code: ");
        }
        "max_certs" => {
            let certs = p.payload["certificates"].as_array().cloned().unwrap_or_default();
            eprintln!("Your account is at its development certificate limit. Revoking one makes apps signed with it stop launching until refreshed.");
            for (i, cert) in certs.iter().enumerate() {
                eprintln!("  [{}] {}  machine: {}{}", i + 1, cert["serial_number"].as_str().unwrap_or(""), cert["machine_name"].as_str().unwrap_or("?"),
                    if cert["ours"].as_bool() == Some(true) { " (Loadside)" } else { "" });
            }
            eprint!("Revoke which? (number, empty to abort): ");
        }
        _ => {}
    }
    let _ = std::io::stderr().flush();
}

/// The `respond` value for a typed line.
fn prompt_value(p: &Prompt, line: &str) -> Value {
    match p.kind.as_str() {
        "two_factor" => {
            if let Some(id) = line.strip_prefix("sms ") {
                json!({ "SendSms": id.trim().parse::<u32>().unwrap_or(0) })
            } else if line.eq_ignore_ascii_case("resend") {
                json!("ResendCode")
            } else if line.is_empty() {
                json!("Abort")
            } else {
                json!({ "SubmitCode": line })
            }
        }
        "max_certs" => {
            let certs = p.payload["certificates"].as_array().cloned().unwrap_or_default();
            match line.parse::<usize>().ok().and_then(|n| certs.get(n.wrapping_sub(1))) {
                Some(cert) => json!({ "revoke": [cert["serial_number"]] }),
                None => json!({ "revoke": [] }),
            }
        }
        _ => Value::Null,
    }
}

async fn answer_without_terminal(c: &Client, p: &Prompt) -> Result<()> {
    match p.kind.as_str() {
        "two_factor" => {
            if let Some(e) = p.payload["lastError"].as_str().or(p.payload["last_error"].as_str()) {
                eprintln!("⚠ {e}");
            }
            let sms = p.payload["sms"].as_bool().unwrap_or(false);
            eprintln!(
                "Apple needs a verification code ({}). Answer within 10 minutes from another shell:\n  loadside answer-2fa <CODE>\nor in the Loadside app. Waiting…",
                if sms { "sent by SMS" } else { "shown on your trusted Apple devices" }
            );
        }
        "max_certs" => {
            eprintln!("Your account is at its development certificate limit, and there's no terminal to choose one to revoke, so this is cancelled.");
            for cert in p.payload["certificates"].as_array().cloned().unwrap_or_default() {
                eprintln!("  {}  machine: {}{}", cert["serial_number"].as_str().unwrap_or(""), cert["machine_name"].as_str().unwrap_or("?"),
                    if cert["ours"].as_bool() == Some(true) { " (Loadside)" } else { "" });
            }
            eprintln!("Revoke one with `loadside revoke-cert <SERIAL>` (apps signed with it stop launching until refreshed), then retry.");
            match c.call("respond", json!({ "prompt_id": p.id, "value": { "revoke": [] } })).await {
                Ok(_) => {}
                Err(f) if f.code == "not_found" => {}
                Err(f) => return Err(anyhow::Error::new(f)),
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum ProgressMode {
    /// One redrawn line (`\r`) — only on a terminal.
    Bar,
    /// One line per stage change — logs, pipes, agents.
    Lines,
    /// Nothing (--json keeps stdout parseable and stderr quiet).
    Quiet,
}

fn progress_mode(json_out: bool) -> ProgressMode {
    use std::io::IsTerminal;
    if json_out {
        ProgressMode::Quiet
    } else if std::io::stderr().is_terminal() {
        ProgressMode::Bar
    } else {
        ProgressMode::Lines
    }
}

/// A job that ended badly, with the stage it was in when it did.
struct FailedJob {
    job: JobInfo,
    failure: Failure,
    stage: String,
    progress: f32,
}

/// Follow jobs on the client's event stream until all finish. Returns the
/// finished jobs; if any failed, prints a full report (cause, next steps,
/// the job's log lines) and returns [`Reported`].
async fn follow_jobs(c: &Client, job_ids: &[String], json_out: bool) -> Result<Vec<JobInfo>> {
    let mode = progress_mode(json_out);
    let mut rx = c.take_events().await.context("no event stream")?;
    let mut pending: std::collections::HashSet<&str> = job_ids.iter().map(String::as_str).collect();
    let mut last_len = 0;
    let mut current: Option<String> = None;
    let mut last_stage: std::collections::HashMap<String, (String, f32)> = Default::default();
    let mut printed: std::collections::HashMap<String, String> = Default::default();
    let mut finished = Vec::new();
    let mut failed: Vec<FailedJob> = Vec::new();
    let mut desk = PromptDesk::default();
    while !pending.is_empty() {
        let ev = tokio::select! {
            Some(line) = next_line(&mut desk.lines), if desk.pending.is_some() => {
                desk.answer(c, line).await?;
                continue;
            }
            ev = rx.recv() => ev,
        };
        let Some(ev) = ev else {
            return Err(Failure::new("daemon_gone", "Lost the connection to loadsided while the job was running.")
                .with_hint(format!("The job may still finish; check with `loadside jobs`. Job(s): {}", job_ids.join(", ")))
                .into());
        };
        match ev {
            Event::Prompt { prompt } => {
                if mode == ProgressMode::Bar && last_len > 0 {
                    eprintln!();
                    last_len = 0;
                }
                desk.open(c, prompt).await?;
            }
            Event::PromptClosed { id } => desk.closed(&id),
            Event::Job { job } if pending.contains(job.id.as_str()) => {
                let done = matches!(job.status, JobStatus::Succeeded | JobStatus::Failed | JobStatus::Cancelled);
                if !done {
                    last_stage.insert(job.id.clone(), (job.stage.clone(), job.progress));
                }
                match mode {
                    // Don't draw over a prompt that's waiting for input.
                    ProgressMode::Bar if desk.pending.is_some() && !done => {}
                    ProgressMode::Bar => {
                        // Another job's progress starts on a fresh line.
                        if current.as_deref() != Some(job.id.as_str()) {
                            if current.is_some() && last_len > 0 {
                                eprintln!();
                            }
                            current = Some(job.id.clone());
                            last_len = 0;
                        }
                        render_bar(&job, &mut last_len);
                        if done {
                            current = None;
                            last_len = 0;
                        }
                    }
                    ProgressMode::Lines => {
                        if printed.get(&job.id) != Some(&job.stage) {
                            eprintln!("[{:>3.0}%] {}: {}", job.progress * 100.0, job.title, job.stage);
                            printed.insert(job.id.clone(), job.stage.clone());
                        }
                    }
                    ProgressMode::Quiet => {}
                }
                if done {
                    pending.remove(job.id.as_str());
                    match job.status {
                        JobStatus::Succeeded => finished.push(job),
                        _ => {
                            let failure = match job.status {
                                JobStatus::Cancelled => Failure::new("cancelled", "The job was cancelled."),
                                _ => job.error.clone().unwrap_or_else(|| Failure::new("unknown", "The job failed without an error message.")),
                            }
                            .annotated();
                            let (stage, progress) = last_stage.get(&job.id).cloned().unwrap_or_else(|| (job.stage.clone(), job.progress));
                            failed.push(FailedJob { job, failure, stage, progress });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if failed.is_empty() {
        return Ok(finished);
    }
    report_failures(c, &failed, &finished, json_out).await;
    // Retryable only if every failure is.
    let code = if failed.iter().all(|f| f.failure.retryable == Some(true)) { 75 } else { 1 };
    Err(Reported(code).into())
}

async fn report_failures(c: &Client, failed: &[FailedJob], finished: &[JobInfo], json_out: bool) {
    let mut logs = Vec::new();
    for f in failed {
        logs.push(job_log(c, &f.job, 40).await);
    }
    if json_out {
        let jobs: Vec<Value> = failed
            .iter()
            .zip(&logs)
            .map(|(f, log)| {
                json!({
                    "job": f.job,
                    "failed_stage": f.stage,
                    "failed_at_progress": f.progress,
                    "error": failure_json(&f.failure, Some(&f.job.id)),
                    "log": log,
                })
            })
            .collect();
        let first = &failed[0];
        let v = json!({
            "ok": false,
            "error": failure_json(&first.failure, Some(&first.job.id)),
            "jobs": jobs,
            "succeeded": finished,
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return;
    }
    for j in finished {
        eprintln!("✓ {}", j.title);
    }
    for (f, log) in failed.iter().zip(&logs) {
        for w in &f.job.warnings {
            eprintln!("⚠ {w}");
        }
        eprintln!("✗ {} failed during \"{}\" ({:.0}%), job {}", f.job.title, f.stage, f.progress * 100.0, f.job.id);
        eprint!("{}", render_failure(&f.failure, Some(&f.job.id)));
        if !log.is_empty() {
            eprintln!("  log (while job {} ran):", f.job.id);
            for l in log.iter().rev().take(25).collect::<Vec<_>>().into_iter().rev() {
                eprintln!("    {}", fmt_log(l));
            }
        }
    }
}

/// The daemon's log lines from while `job` ran (the queue runs one job at a
/// time, so the time window is the job; device events are included too,
/// which is the point: "Device disconnected" explains a lot).
async fn job_log(c: &Client, job: &JobInfo, limit: usize) -> Vec<loadside_core::protocol::LogLine> {
    let Ok(v) = call(c, "logs", json!({ "limit": 1000 })).await else { return Vec::new() };
    let lines: Vec<loadside_core::protocol::LogLine> = serde_json::from_value(v).unwrap_or_default();
    let end = job.finished_at.unwrap_or_else(loadside_core::now) + 1;
    let mut picked: Vec<_> = lines.into_iter().filter(|l| l.ts >= job.created_at && l.ts <= end).collect();
    if picked.len() > limit {
        picked.drain(..picked.len() - limit);
    }
    picked
}

fn fmt_log(l: &loadside_core::protocol::LogLine) -> String {
    format!("{} {:>5} {}", fmt_ts(l.ts), l.level, l.message)
}

/// After jobs succeed: what got installed and as what. The bundle ID is
/// rewritten (team suffix), which matters when another copy exists.
async fn report_success(c: &Client, jobs: &[JobInfo], json_out: bool) {
    let apps: Vec<AppRecord> = match call(c, "apps", json!({})).await {
        Ok(v) => serde_json::from_value(v).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let touched: Vec<&AppRecord> = jobs.iter().filter_map(|j| j.app_id.as_deref()).filter_map(|id| apps.iter().find(|a| a.id == id)).collect();
    if json_out {
        println!("{}", serde_json::to_string_pretty(&json!({ "ok": true, "jobs": jobs, "apps": touched })).unwrap_or_default());
        return;
    }
    for j in jobs {
        for w in &j.warnings {
            eprintln!("⚠ {w}");
        }
        if let Some(o) = &j.output_path {
            println!("✓ Signed IPA written to {o}");
        }
        println!("✓ {}", j.title);
        let Some(a) = j.app_id.as_deref().and_then(|id| apps.iter().find(|a| a.id == id)) else { continue };
        let until = a.expires_at.map(|e| format!(", valid until {}", fmt_date(e))).unwrap_or_default();
        println!("  {} {} on {} as {} (app id {}){until}", a.name, a.version.clone().unwrap_or_default(), a.device_name, a.bundle_id, a.id);
        if !a.app_ids.is_empty() {
            let ids = a.app_ids.iter().map(|i| i.identifier.as_str()).collect::<Vec<_>>().join(", ");
            let exp = a.app_ids.iter().filter_map(|i| i.expires_at).min();
            println!(
                "  App IDs: {ids}{}",
                exp.map(|e| format!(" (refreshes reuse them until {}; the first refresh after that registers them again)", fmt_date(e))).unwrap_or_default()
            );
        }
        if !a.original_bundle_id.is_empty() && a.original_bundle_id != a.bundle_id {
            println!(
                "  note: signed as {} instead of {}, so it is a separate app from any copy installed by Xcode or another tool; App Group IDs (group.*) were rewritten to match.",
                a.bundle_id, a.original_bundle_id
            );
        }
    }
}

/// Which tracked apps' next refresh registers App IDs again, and when.
fn print_renewals(renewals: &[loadside_core::budget::Renewal]) {
    if renewals.is_empty() {
        return;
    }
    println!("\nApp ID renewals (Apple deletes App IDs 7 days after creation; refreshes reuse them until then):");
    for r in renewals {
        println!("  {}", renewal_line(r));
    }
}

fn renewal_line(r: &loadside_core::budget::Renewal) -> String {
    let n = r.app_ids.len();
    let when = match r.next_refresh_at {
        Some(t) => format!("next refresh {} ({}),", rel(t), fmt_date(t)),
        // Deleted from the device: only putting it back signs it again.
        None if r.on_device == Some(false) => format!("not on the device; `loadside refresh {} --reinstall` puts it back and", r.app_id),
        None => "auto-refresh off,".into(),
    };
    let line = if !r.reregister.is_empty() {
        let k = r.reregister.len();
        format!("registers {k} App ID{} again ({})", if k == 1 { "" } else { "s" }, r.reregister.join(", "))
    } else if let Some(e) = r.ids_expire_at {
        format!("reuses its {n} App ID{} (first expires {})", if n == 1 { "" } else { "s" }, rel(e))
    } else {
        format!("uses {n} App ID{}", if n == 1 { "" } else { "s" })
    };
    format!("{}  {}: {when} {line}", r.app_id, r.name)
}

/// `install --dry-run`: what signing would cost. Returns whether it fits.
fn print_plan(v: &Value, json_out: bool) -> bool {
    let plan = serde_json::from_value::<loadside_core::pipeline::AppIdPlan>(v["app_ids"].clone()).ok();
    let fits = plan.as_ref().is_some_and(|p| p.fits());
    if json_out {
        let mut out = json!({ "ok": fits, "fits": fits, "plan": v });
        if let Some(p) = plan.as_ref().filter(|p| !p.fits()) {
            out["error"] = failure_json(&p.failure(false, false), None);
        }
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return fits;
    }
    let i = &v["info"];
    println!("{} {} ({})", i["name"].as_str().unwrap_or(""), i["version"].as_str().unwrap_or(""), i["bundle_id"].as_str().unwrap_or(""));
    for w in v["warnings"].as_array().cloned().unwrap_or_default() {
        eprintln!("⚠ {}", w.as_str().unwrap_or(""));
    }
    let Some(plan) = plan else { return false };
    println!("Signs as: {}", plan.needed.join(", "));
    if let Some(n) = v["bundle_id_note"].as_str() {
        println!("{n}");
    }
    if let Some(g) = v["app_groups"].as_array().filter(|g| !g.is_empty()) {
        println!("App groups (reused as named): {}", g.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "));
    }
    println!("{}", plan.summary());
    if fits {
        println!("✓ Fits. Nothing was signed or registered.");
        if let Some(k) = plan.exact_would_need.filter(|k| !plan.exact_would_reuse.is_empty() && *k < plan.new.len()) {
            println!(
                "Note: the team already has App IDs for the app's own bundle IDs ({}); --exact-bundle-id would reuse them and need {k} new.",
                plan.exact_would_reuse.join(", ")
            );
        }
    } else {
        let f = plan.failure(false, false);
        println!("✗ {}", f.message);
        if let Some(h) = f.hint {
            println!("  {h}");
        }
    }
    fits
}

fn render_bar(j: &JobInfo, last_len: &mut usize) {
    let done = matches!(j.status, JobStatus::Succeeded | JobStatus::Failed | JobStatus::Cancelled);
    let width = 24;
    let filled = ((j.progress.clamp(0.0, 1.0)) * width as f32) as usize;
    let line = format!("{}  [{}{}] {:>3.0}%  {}", j.title, "█".repeat(filled), "░".repeat(width - filled), j.progress * 100.0, j.stage);
    let pad = last_len.saturating_sub(line.chars().count());
    eprint!("\r{line}{}", " ".repeat(pad));
    *last_len = line.chars().count();
    let _ = std::io::stderr().flush();
    if done {
        eprintln!();
    }
}

fn prompt_line(label: &str) -> Result<String> {
    eprint!("{label}");
    std::io::stderr().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim_end_matches(['\r', '\n']).to_string())
}

fn abs(p: &Path) -> Result<String> {
    let p = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir()?.join(p) };
    Ok(p.display().to_string())
}

/// Copy an input file into Loadside's folder so the daemon never reads the
/// user's protected folders (macOS would prompt to allow "loadsided").
fn stage(p: &Path) -> Result<String> {
    let src = PathBuf::from(abs(p)?);
    if !src.exists() {
        bail!("{} doesn't exist", src.display());
    }
    if src.starts_with(paths::data_dir()) {
        return Ok(src.display().to_string());
    }
    let dir = paths::incoming_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&dir)?;
    let dst = dir.join(src.file_name().context("bad path")?);
    if src.is_dir() {
        loadside_core::ipa::copy_dir(&src, &dst)?;
    } else {
        std::fs::copy(&src, &dst).with_context(|| format!("copying {}", src.display()))?;
    }
    Ok(dst.display().to_string())
}

/// Remove this command's staged copies (Incoming/<uuid>/) unless an
/// installed app refreshes from them.
async fn unstage_unused(c: &Client, staged: &[PathBuf]) {
    let Ok(v) = call(c, "apps", json!({})).await else { return };
    let apps: Vec<AppRecord> = serde_json::from_value(v).unwrap_or_default();
    let incoming = paths::incoming_dir();
    for p in staged {
        let Some(dir) = p.parent() else { continue };
        if dir.parent() != Some(incoming.as_path()) {
            continue;
        }
        let used = apps.iter().any(|a| a.source_path.starts_with(dir) || a.options.inject.iter().any(|i| i.starts_with(dir)));
        if !used {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn fmt_ts(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).map(|d| d.with_timezone(&chrono::Local).format("%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

fn fmt_date(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

fn rel(ts: i64) -> String {
    let d = ts - loadside_core::now();
    let (past, a) = (d < 0, d.unsigned_abs());
    if (-59..=0).contains(&d) {
        return "just now".into();
    }
    let s = if a < 3600 { format!("{}m", a / 60) } else if a < 86400 * 2 { format!("{}h", a / 3600) } else { format!("{}d {}h", a / 86400, (a % 86400) / 3600) };
    if past { format!("{s} ago") } else { format!("in {s}") }
}

// ---------------------------------------------------------------------------
// Daemon management
// ---------------------------------------------------------------------------

async fn connect() -> Result<Client> {
    if let Ok(c) = Client::connect_default().await {
        return Ok(c);
    }
    // Not running: start it (via launchd if installed, else directly).
    if paths::launch_agent_path().exists() {
        let _ = launchctl(&["kickstart", &format!("gui/{}/{}", uid(), paths::LAUNCH_AGENT_LABEL)]);
    } else {
        let bin = sibling_daemon()?;
        std::process::Command::new(&bin)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .with_context(|| format!("starting {}", bin.display()))?;
    }
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(c) = Client::connect_default().await {
            return Ok(c);
        }
    }
    Err(Failure::new("daemon_unavailable", "loadsided (the background service) isn't running and couldn't be started.")
        .with_hint(format!("Run `loadside daemon install`, or see {}.", paths::log_dir().join("loadsided.log").display()))
        .into())
}

fn sibling_daemon() -> Result<PathBuf> {
    let exe = std::fs::canonicalize(std::env::current_exe()?)?;
    let dir = exe.parent().context("no parent dir")?;
    for cand in [dir.join("loadsided"), dir.join("../Resources/loadsided"), dir.join("../MacOS/loadsided")] {
        if cand.exists() {
            return Ok(std::fs::canonicalize(cand)?);
        }
    }
    bail!("couldn't find the loadsided binary next to {}", exe.display())
}

fn uid() -> u32 {
    // SAFETY: getuid never fails.
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}

fn launchctl(args: &[&str]) -> Result<std::process::Output> {
    Ok(std::process::Command::new("/bin/launchctl").args(args).output()?)
}

pub fn launch_agent_plist(bin: &Path) -> Result<Vec<u8>> {
    use plist::{Dictionary, Value as P};
    let log = paths::log_dir().join("launchd.log").display().to_string();
    let mut keep_alive = Dictionary::new();
    keep_alive.insert("SuccessfulExit".into(), P::Boolean(false));
    let mut d = Dictionary::new();
    d.insert("Label".into(), P::String(paths::LAUNCH_AGENT_LABEL.into()));
    d.insert("ProgramArguments".into(), P::Array(vec![P::String(bin.display().to_string())]));
    d.insert("RunAtLoad".into(), P::Boolean(true));
    d.insert("KeepAlive".into(), P::Dictionary(keep_alive));
    d.insert("ThrottleInterval".into(), P::Integer(10.into()));
    d.insert("ProcessType".into(), P::String("Background".into()));
    d.insert("StandardOutPath".into(), P::String(log.clone()));
    d.insert("StandardErrorPath".into(), P::String(log));
    // The app answers for the daemon: macOS asks for Local Network access in
    // Loadside's name (an agent without this is just refused).
    d.insert("AssociatedBundleIdentifiers".into(), P::Array(vec![P::String("dev.loadside.app".into())]));
    // A real plist writer escapes paths containing &, < and friends.
    let mut out = Vec::new();
    plist::to_writer_xml(&mut out, &P::Dictionary(d))?;
    Ok(out)
}

async fn install_launch_agent(bin: &Path, plist: &Path, domain: &str, target: &str) -> Result<()> {
    paths::ensure_dirs()?;
    // Stop a manually started daemon first.
    if let Ok(c) = Client::connect_default().await {
        let _ = c.call("shutdown", json!({})).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    if !bin.exists() {
        bail!("[missing_binary] {} doesn't exist. Reinstall Loadside.", bin.display());
    }
    let _ = launchctl(&["bootout", target]);
    // Undo a `launchctl disable` (doesn't override System Settings → Login Items).
    let _ = launchctl(&["enable", target]);
    std::fs::create_dir_all(plist.parent().unwrap())?;
    std::fs::write(plist, launch_agent_plist(bin)?)?;
    // bootout is asynchronous; bootstrap right after it often fails
    // with "Input/output error". Retry for a few seconds.
    let mut out = launchctl(&["bootstrap", domain, &plist.display().to_string()])?;
    for _ in 0..10 {
        if out.status.success() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        out = launchctl(&["bootstrap", domain, &plist.display().to_string()])?;
    }
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let disabled = launchctl(&["print-disabled", domain])
            .map(|o| {
                let t = String::from_utf8_lossy(&o.stdout).to_string();
                t.lines().any(|l| l.contains(paths::LAUNCH_AGENT_LABEL) && (l.contains("disabled") || l.contains("true")))
            })
            .unwrap_or(false);
        if disabled || err.contains("Operation not permitted") || err.contains("not permitted") {
            bail!(
                "[login_item_disabled] macOS blocked the background service. Open System Settings → General → Login Items & Extensions and allow \"loadsided\" (Allow in the Background), then try again. ({err})"
            );
        }
        bail!("[bootstrap_failed] launchctl bootstrap failed: {err}");
    }
    // Make sure it actually came up.
    let mut up = false;
    for _ in 0..25 {
        if Client::connect_default().await.is_ok() {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if !up {
        bail!(
            "[not_responding] The background service was registered but isn't answering. See {}",
            paths::log_dir().join("loadsided.log").display()
        );
    }
    Ok(())
}

async fn daemon_cmd(cmd: &DaemonCmd, json_out: bool) -> Result<()> {
    let target = format!("gui/{}/{}", uid(), paths::LAUNCH_AGENT_LABEL);
    let domain = format!("gui/{}", uid());
    let plist = paths::launch_agent_path();
    match cmd {
        DaemonCmd::Install { bin } => {
            let bin = match bin {
                Some(b) => std::fs::canonicalize(b).map_err(|e| anyhow::anyhow!("[missing_binary] {} doesn't exist ({e}). Reinstall Loadside.", b.display()))?,
                None => sibling_daemon()?,
            };
            install_launch_agent(&bin, &plist, &domain, &target).await?;
            done(json_out, &format!("✓ loadsided will run at login ({})", bin.display()), json!({ "bin": bin.display().to_string() }));
        }
        DaemonCmd::Uninstall => {
            let _ = launchctl(&["bootout", &target]);
            match std::fs::remove_file(&plist) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => bail!("couldn't remove {}: {e}", plist.display()),
            }
            if let Ok(c) = Client::connect_default().await {
                let _ = c.call("shutdown", json!({})).await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            if launchctl(&["print", &target]).is_ok_and(|o| o.status.success()) {
                bail!("the service is still registered with launchd; run `launchctl bootout {target}`");
            }
            if Client::connect_default().await.is_ok() {
                bail!("loadsided is still running; quit it with `pkill loadsided`");
            }
            // The app's menu bar login item would otherwise start Loadside at
            // the next login, which would reinstall the service.
            let menubar = plist.with_file_name("dev.loadside.menubar.plist");
            match std::fs::remove_file(&menubar) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => bail!("couldn't remove {} (it would start Loadside at login): {e}", menubar.display()),
            }
            done(json_out, "✓ Background service removed (app, settings and apps list are kept)", json!({}));
        }
        DaemonCmd::Start => {
            connect().await?;
            done(json_out, "✓ running", json!({ "running": true }));
        }
        DaemonCmd::Stop => {
            if plist.exists() {
                // KeepAlive only restarts on failure, so a clean shutdown sticks.
            }
            match Client::connect_default().await {
                Ok(c) => {
                    let _ = c.call("shutdown", json!({})).await;
                    done(json_out, "✓ stopped", json!({ "was_running": true }));
                }
                Err(_) => done(json_out, "not running", json!({ "was_running": false })),
            }
        }
        DaemonCmd::Restart => {
            // Reinstall the LaunchAgent if its plist is outdated (for example
            // upgrading from a release before AssociatedBundleIdentifiers).
            if plist.exists()
                && let Ok(bin) = sibling_daemon()
                && let Ok(expected) = launch_agent_plist(&bin)
                && std::fs::read(&plist).ok().as_deref() != Some(expected.as_slice())
            {
                install_launch_agent(&bin, &plist, &domain, &target).await?;
                done(json_out, "✓ restarted (updated background service configuration)", json!({ "running": true, "reinstalled": true }));
                return Ok(());
            }
            if let Ok(c) = Client::connect_default().await {
                let _ = c.call("shutdown", json!({})).await;
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            connect().await?;
            done(json_out, "✓ restarted", json!({ "running": true }));
        }
        DaemonCmd::Status => {
            let agent = plist.exists().then(|| plist.display().to_string());
            let (running, version, pid, rss_kb) = match Client::connect_default().await {
                Ok(c) => {
                    let v = c.call("ping", json!({})).await.map_err(anyhow::Error::new)?;
                    let pid = v["pid"].as_u64().unwrap_or(0);
                    let rss = std::process::Command::new("/bin/ps").args(["-o", "rss=", "-p", &pid.to_string()]).output().ok()
                        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok());
                    (true, v["version"].as_str().map(str::to_string), Some(pid), rss)
                }
                Err(_) => (false, None, None, None),
            };
            if json_out {
                done(true, "", json!({ "launch_agent": agent, "running": running, "version": version, "pid": pid, "rss_kb": rss_kb }));
            } else {
                println!("LaunchAgent: {}", agent.unwrap_or_else(|| "not installed".into()));
                if running {
                    println!("Daemon: running, version {}, pid {}{}", version.unwrap_or_default(), pid.unwrap_or(0),
                        rss_kb.map(|k| format!(", {:.1} MB RAM", k as f64 / 1024.0)).unwrap_or_default());
                } else {
                    println!("Daemon: not running");
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_failure_text_says_what_why_and_what_next() {
        let mut f = loadside_core::errors::classify("installation failed: device socket io failed", None, None);
        f.detail = Some("installation failed: device socket io failed: Broken pipe (os error 32)".into());
        let t = render_failure(&f, Some("8798243f"));
        assert!(t.starts_with("error: The connection to the device dropped during installation."), "{t}");
        assert!(t.contains("code:  device_disconnected (device; retrying is likely to help)"), "{t}");
        assert!(t.contains("cause: installation failed: device socket io failed: Broken pipe"), "{t}");
        assert!(t.contains("next:  Wi-Fi connections drop"), "{t}");
        assert!(t.contains("run:   $ loadside logs --job 8798243f"), "{t}");
        assert!(t.contains("$ loadside devices"), "{t}");
        assert!(!t.contains("Activity → Logs"), "{t}");
        assert_eq!(exit_code(&f), 75);
    }

    #[test]
    fn json_failure_carries_structured_fields() {
        let f = Failure::new("max_certs", "Limit reached.").with_hint("Revoke one.");
        let v = failure_json(&f, Some("abc"));
        assert_eq!(v["code"], "max_certs");
        assert_eq!(v["category"], "apple");
        assert_eq!(v["retryable"], false);
        assert_eq!(v["hint"], "Revoke one.");
        assert_eq!(v["next_commands"][0], "loadside logs --job abc");
        assert_eq!(v["next_commands"][1], "loadside certs");
        assert_eq!(exit_code(&f), 1);
    }

    #[test]
    fn help_mentions_the_dry_run_near_the_top() {
        use clap::CommandFactory;
        let top = |h: String| h.lines().take(30).collect::<Vec<_>>().join("\n");
        let mut c = Cli::command();
        assert!(top(c.render_long_help().to_string()).contains("--dry-run"));
        let i = c.find_subcommand_mut("install").unwrap();
        let h = top(i.render_long_help().to_string());
        assert!(h.contains("--dry-run") && h.contains("--suffix-bundle-id"), "{h}");
    }

    #[test]
    fn app_id_limit_only_suggests_what_would_fit() {
        let cmds = |hint: &str| next_commands(&Failure::new("app_id_limit", "No room.").with_hint(hint), None).join("\n");
        let neither = cmds("The next App ID frees up at 18:39.");
        assert!(neither.contains("app-ids") && !neither.contains("--exact-bundle-id") && !neither.contains("--extensions"), "{neither}");
        let exact = cmds("Install with --exact-bundle-id to reuse them (0 new needed).");
        assert!(exact.contains("--exact-bundle-id") && !exact.contains("--extensions"), "{exact}");
        let strip = cmds("Leaving extensions out (--extensions strip) needs only 1 new App ID.");
        assert!(!strip.contains("--exact-bundle-id") && strip.contains("--extensions strip"), "{strip}");
    }

    #[test]
    fn a_deleted_app_isnt_reported_as_auto_refresh_off() {
        let mut r = loadside_core::budget::Renewal { app_id: "a1".into(), name: "SampleApp".into(), reregister: vec!["com.x".into()], ..Default::default() };
        assert_eq!(renewal_line(&r), "a1  SampleApp: auto-refresh off, registers 1 App ID again (com.x)");
        r.on_device = Some(false);
        assert_eq!(renewal_line(&r), "a1  SampleApp: not on the device; `loadside refresh a1 --reinstall` puts it back and registers 1 App ID again (com.x)");
    }

    #[test]
    fn plain_cli_errors_become_failures() {
        let f = failure_of(&anyhow::anyhow!("give an .ipa path or --github <owner/repo>"));
        assert_eq!(f.code, "cli");
        assert_eq!(f.category.as_deref(), Some("input"));
        assert_eq!(exit_code(&f), 1);
        // A daemon failure wrapped in context is still found.
        let e = anyhow::Error::new(Failure::new("device_locked", "Locked.")).context("installing");
        assert_eq!(failure_of(&e).code, "device_locked");
        // "[code] message" errors from `daemon` subcommands keep their code.
        let f2 = failure_of(&anyhow::anyhow!("[login_item_disabled] macOS blocked the background service."));
        assert_eq!(f2.code, "login_item_disabled");
        assert_eq!(f2.message, "macOS blocked the background service.");
        // Messages that are their own detail aren't repeated as the cause.
        assert!(!render_failure(&f, None).contains("cause:"));
    }

    #[test]
    fn typed_lines_map_to_prompt_answers() {
        let tfa = Prompt { id: "p1".into(), kind: "two_factor".into(), payload: json!({}), created_at: 0 };
        assert_eq!(prompt_value(&tfa, "123456"), json!({ "SubmitCode": "123456" }));
        assert_eq!(prompt_value(&tfa, "sms 2"), json!({ "SendSms": 2 }));
        assert_eq!(prompt_value(&tfa, "resend"), json!("ResendCode"));
        assert_eq!(prompt_value(&tfa, ""), json!("Abort"));
        let certs = Prompt {
            id: "p2".into(),
            kind: "max_certs".into(),
            payload: json!({ "certificates": [{ "serial_number": "AA" }, { "serial_number": "BB" }] }),
            created_at: 0,
        };
        assert_eq!(prompt_value(&certs, "2"), json!({ "revoke": ["BB"] }));
        assert_eq!(prompt_value(&certs, "9"), json!({ "revoke": [] }));
        assert_eq!(prompt_value(&certs, ""), json!({ "revoke": [] }));
    }

    #[tokio::test]
    async fn closed_prompt_is_dropped() {
        let mut desk = PromptDesk {
            lines: None,
            pending: Some(Prompt { id: "p1".into(), kind: "two_factor".into(), payload: json!({}), created_at: 0 }),
        };
        desk.closed("other");
        assert!(desk.pending.is_some());
        desk.closed("p1");
        assert!(desk.pending.is_none());
    }

    #[test]
    fn progress_is_quiet_with_json() {
        assert_eq!(progress_mode(true), ProgressMode::Quiet);
    }
}
