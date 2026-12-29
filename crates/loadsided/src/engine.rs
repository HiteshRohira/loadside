//! The daemon's brain: state, Apple session, job queue, device tracking and
//! the auto-refresh scheduler.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use loadside_core::{
    account::{self, AppIdList, CertSummary, Session, TwoFactorCallbackParams, TwoFactorCallbackResponse},
    budget::{self, AppIdBudget},
    config::Config,
    device::{self, AttachedDevice, DeviceInfo},
    errors, ipa, paths,
    pipeline::{self, CertChooser, KeepReason},
    protocol::{Event, Failure, InstallParams, JobInfo, JobKind, JobStatus, Snapshot},
    secrets,
    state::{AppRecord, InstallOptions, State},
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info, warn};

use crate::logging::LogBuffer;
use crate::notify;
use crate::prompts::Prompter;
use crate::reach::Search;

const MAX_JOBS_KEPT: usize = 50;
const PROMPT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Longest a sign-in may take, a 2FA prompt included.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Longest a sign + install may take (big apps over slow Wi-Fi included).
const JOB_TIMEOUT: Duration = Duration::from_secs(40 * 60);

#[derive(Debug, Clone)]
pub enum JobSpec {
    Install(InstallParams),
    /// `reinstall`: the user asked to put a deleted app back.
    /// `skip_update`: re-sign the current version even if a GitHub update is waiting.
    Refresh { app_id: String, reinstall: bool, skip_update: bool },
    /// Download and install the latest GitHub release for a tracked app.
    Update { app_id: String },
}

#[derive(Debug)]
pub struct QueuedJob {
    pub id: String,
    pub spec: JobSpec,
    pub background: bool,
}

#[derive(Default)]
pub(crate) struct DeviceRegistry {
    pub(crate) devices: BTreeMap<String, DeviceInfo>,
    /// usbmuxd device id -> (udid, "usb" | "wifi")
    mux: HashMap<u32, (String, String)>,
    /// Last time we probed lockdown for a UDID (used to auto-retry locked devices).
    last_probe: HashMap<String, Instant>,
    /// Devices reachable only through CoreDevice's Wi-Fi tunnel (not listed by usbmuxd).
    core: HashSet<String>,
    /// Devices macOS can't discover, reached at this address instead.
    pub(crate) direct: HashMap<String, std::net::Ipv4Addr>,
    /// Why known devices aren't connected, from the last search for them.
    pub(crate) missing: BTreeMap<String, loadside_core::direct::MissingDevice>,
}

impl DeviceRegistry {
    fn effective_connection(&self, udid: &str) -> Option<String> {
        let mut saw_wifi = false;
        for (u, c) in self.mux.values() {
            if u == udid {
                if c == "usb" {
                    return Some("usb".into());
                }
                saw_wifi = true;
            }
        }
        saw_wifi.then(|| "wifi".into())
    }
}

pub struct Engine {
    pub started_at: i64,
    pub config: Mutex<Config>,
    pub state: Mutex<State>,
    session: tokio::sync::Mutex<Option<Session>>,
    pub events: broadcast::Sender<Event>,
    pub prompts: Prompter,
    jobs: Mutex<Vec<JobInfo>>,
    /// Files queued or running install jobs will read (kept by the sweep).
    job_inputs: Mutex<HashMap<String, Vec<PathBuf>>>,
    /// Apps being removed: no new jobs for them until that's done.
    removing: Mutex<std::collections::HashSet<String>>,
    queue: mpsc::UnboundedSender<QueuedJob>,
    pub(crate) device_registry: Mutex<DeviceRegistry>,
    /// When (and on which networks) the network was last searched for devices.
    pub(crate) last_sweep: Mutex<Option<crate::reach::LastSweep>>,
    /// Serializes device reconciliations so concurrent refreshes don't pile up.
    reconcile_lock: tokio::sync::Mutex<()>,
    /// App ID -> timestamp of last "unlock your iPhone to refresh" notification.
    expiry_reminded: Mutex<HashMap<String, i64>>,
    pub logs: Arc<LogBuffer>,
    pub(crate) check_tx: mpsc::UnboundedSender<()>,
    next_check_at: AtomicI64,
    /// Serializes state.json writes so an older snapshot never wins.
    save_lock: Mutex<()>,
    /// Mirrors whether `session` holds a session (readable while it's locked).
    logged_in: AtomicBool,
    /// A background sign-in needed 2FA (or was rejected). Don't keep trying
    /// unattended (each try can send a code to the user's devices) until the
    /// user signs in from the app.
    pub(crate) needs_interactive_login: AtomicBool,
    /// Serializes GitHub release checks so manual + scheduled checks don't race.
    pub(crate) github_check_lock: tokio::sync::Mutex<()>,
    /// Cached flag for whether a GitHub token exists in the Keychain.
    pub(crate) github_token_cached: Mutex<Option<bool>>,
    /// Last App ID headroom seen (for `status`); per account/team.
    app_id_budget: Mutex<Option<AppIdBudget>>,
}

fn f(code: &str, msg: &str) -> Failure {
    Failure::new(code, msg)
}

fn short_id() -> String {
    uuid_v4()[..8].to_string()
}

fn uuid_v4() -> String {
    loadside_core::pipeline::new_id()
}

pub(crate) fn fmt_date(ts: i64) -> String {
    loadside_core::fmt_local(ts)
}

impl Engine {
    #[allow(clippy::type_complexity)]
    pub fn new(logs: Arc<LogBuffer>) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<QueuedJob>, mpsc::UnboundedReceiver<()>)> {
        let (events, _) = broadcast::channel(512);
        logs.set_sink(events.clone());
        let (queue, qrx) = mpsc::unbounded_channel();
        let (check_tx, crx) = mpsc::unbounded_channel();
        let engine = Arc::new(Self {
            started_at: loadside_core::now(),
            config: Mutex::new(Config::load().sanitized()),
            state: Mutex::new(State::load()?),
            session: tokio::sync::Mutex::new(None),
            prompts: Prompter::new(events.clone()),
            events,
            jobs: Mutex::default(),
            removing: Mutex::default(),
            job_inputs: Mutex::default(),
            queue,
            device_registry: Mutex::default(),
            last_sweep: Mutex::default(),
            reconcile_lock: tokio::sync::Mutex::new(()),
            expiry_reminded: Mutex::default(),
            logs,
            check_tx,
            next_check_at: AtomicI64::new(0),
            save_lock: Mutex::new(()),
            logged_in: AtomicBool::new(false),
            needs_interactive_login: AtomicBool::new(false),
            github_check_lock: tokio::sync::Mutex::new(()),
            github_token_cached: Mutex::new(None),
            app_id_budget: Mutex::new(None),
        });
        Ok((engine, qrx, crx))
    }

    pub fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    pub(crate) fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    /// Write state.json. Snapshot and write happen under one lock, so the
    /// last writer always writes the newest state.
    pub(crate) fn persist(&self) -> Result<(), Failure> {
        let _g = self.save_lock.lock().unwrap();
        let st = self.state.lock().unwrap().clone();
        st.save().map_err(|e| {
            error!("failed to save state: {e:#}");
            f("save_failed", "Couldn't save Loadside's app list.")
                .with_hint(format!("Check free disk space and permissions of {}. ({e})", paths::data_dir().display()))
        })
    }

    /// Like `persist`, for paths that can't return an error: tell clients.
    pub(crate) fn save_state(&self) {
        if let Err(fl) = self.persist() {
            self.emit(Event::Notice { level: "error".into(), title: fl.message, message: fl.hint.unwrap_or_default() });
        }
    }

    pub(crate) fn emit_apps(&self) {
        let apps = self.state.lock().unwrap().apps.clone();
        self.emit(Event::Apps { apps });
    }

    fn emit_account(&self, logged_in: bool) {
        let account = self.state.lock().unwrap().account.clone();
        self.emit(Event::Account { account, logged_in });
    }

    pub(crate) fn notify(&self, title: &str, msg: &str) {
        if self.config().notifications {
            notify::send(title, msg);
        }
    }

    pub fn devices(&self) -> Vec<DeviceInfo> {
        self.device_registry.lock().unwrap().devices.values().cloned().collect()
    }

    pub(crate) fn device_connected(&self, udid: &str) -> bool {
        let reg = self.device_registry.lock().unwrap();
        reg.devices.contains_key(udid) || reg.mux.values().any(|(u, _)| u == udid)
    }

    /// True when the device is connected AND lockdown pairing succeeded (not locked/untrusted).
    pub(crate) fn device_usable(&self, udid: &str) -> bool {
        self.device_registry
            .lock()
            .unwrap()
            .devices
            .get(udid)
            .is_some_and(|d| d.paired)
    }

    /// Check cache first; if missing, look for it everywhere before saying no.
    pub(crate) async fn ensure_device_connected(self: &Arc<Self>, udid: &str) -> bool {
        if self.device_connected(udid) {
            return true;
        }
        let _ = self.reconcile_devices(false, Search::For(udid)).await;
        self.device_connected(udid)
    }

    pub(crate) fn has_session(&self) -> bool {
        self.logged_in.load(Ordering::SeqCst)
    }

    pub async fn snapshot(&self) -> Snapshot {
        let logged_in = self.has_session();
        let st = self.state.lock().unwrap().clone();
        let next = self.next_check_at.load(Ordering::Relaxed);
        let github_token_set = self.github_token_configured().await;
        Snapshot {
            version: loadside_core::VERSION.into(),
            pid: std::process::id(),
            started_at: self.started_at,
            account: st.account,
            logged_in,
            devices: self.devices(),
            missing_devices: self.missing_devices(),
            apps: st.apps,
            jobs: self.jobs.lock().unwrap().clone(),
            prompts: self.prompts.open(),
            config: self.config(),
            next_check_at: (next > 0).then_some(next),
            github_token_set,
            app_id_budget: self.app_id_budget.lock().unwrap().clone(),
            app_id_renewals: self.renewals(),
        }
    }

    /// Tracked apps' App ID renewals, from what the records know (no network).
    pub(crate) fn renewals(&self) -> Vec<budget::Renewal> {
        let cfg = self.config();
        let apps = self.state.lock().unwrap().apps.clone();
        budget::renewals(&apps, cfg.auto_refresh, cfg.refresh_threshold_hours, loadside_core::now())
    }

    /// Remember a fresh App ID list: headroom for `status`, and each app's
    /// App ID expiry for the renewal forecast.
    pub(crate) fn note_app_id_list(&self, list: &AppIdList) {
        *self.app_id_budget.lock().unwrap() = Some(AppIdBudget::from_list(list, loadside_core::now()));
        let changed = budget::sync_records(&mut self.state.lock().unwrap().apps, list);
        if changed {
            self.save_state();
            self.emit_apps();
        }
    }

    // ------------------------------------------------------------------
    // Session
    // ------------------------------------------------------------------

    /// `allow_prompt`: false for unattended (background) work, which must
    /// never start a 2FA prompt nobody is looking at.
    fn two_factor_callback(
        self: &Arc<Self>,
        needed_without_client: Arc<std::sync::atomic::AtomicBool>,
        allow_prompt: bool,
    ) -> impl Fn(TwoFactorCallbackParams) -> futures::future::BoxFuture<'static, Result<TwoFactorCallbackResponse, loadside_core::rootcause::Report>>
    + Send
    + Sync
    + 'static {
        let engine = self.clone();
        move |params: TwoFactorCallbackParams| {
            let engine = engine.clone();
            let flag = needed_without_client.clone();
            Box::pin(async move {
                if !allow_prompt || !engine.prompts.has_interactive_client() {
                    flag.store(true, Ordering::SeqCst);
                    return Ok(TwoFactorCallbackResponse::Abort);
                }
                let payload = serde_json::to_value(&params).unwrap_or(Value::Null);
                match engine.prompts.ask("two_factor", payload, PROMPT_TIMEOUT).await {
                    Ok(v) => Ok(serde_json::from_value::<TwoFactorCallbackResponse>(v)
                        .unwrap_or(TwoFactorCallbackResponse::Abort)),
                    Err(_) => Ok(TwoFactorCallbackResponse::Abort),
                }
            })
        }
    }

    /// Sign in (explicitly, from a client).
    pub async fn login(self: &Arc<Self>, email: &str, password: &str, remember: bool) -> Result<Value, Failure> {
        crate::checklist::forget_password_cache();
        let email = email.trim().to_string();
        if email.is_empty() || password.is_empty() {
            return Err(f("bad_request", "Enter your Apple ID email and password."));
        }
        account::validate_email(&email).map_err(|e| errors::explain(&e))?;
        let mut guard = self.session.lock().await;
        let preferred = self.state.lock().unwrap().account.as_ref().filter(|a| a.email == email).and_then(|a| a.team_id.clone());
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        info!("Signing in to Apple ID");
        let session = tokio::time::timeout(
            LOGIN_TIMEOUT,
            account::login(&self.config(), &email, password, preferred.as_deref(), self.two_factor_callback(flag.clone(), true)),
        )
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Signing in to Apple timed out.")))
            .map_err(|e| {
                let fl = errors::explain(&e);
                warn!("Sign-in failed: {} ({})", fl.message, fl.detail.clone().unwrap_or_default());
                if flag.load(Ordering::SeqCst) {
                    return f("needs_2fa", "Apple asked for a two-factor code, but no Loadside window was open to enter it.")
                        .with_hint("Sign in from the Loadside app, or keep it open while running `loadside login`.");
                }
                fl
            })?;
        // Keychain calls can block on a system dialog; keep them off the runtime.
        let previous = self.state.lock().unwrap().account.as_ref().map(|a| a.email.clone()).filter(|e| *e != email);
        let (em, pw) = (email.clone(), password.to_string());
        let kc = tokio::task::spawn_blocking(move || -> Result<(), String> {
            if let Some(old) = previous {
                // Switching Apple IDs: don't leave the old password behind.
                let _ = secrets::delete_password(&old);
            }
            if remember { secrets::save_password(&em, &pw).map_err(|e| format!("{e:#}")) } else { secrets::delete_password(&em).map(|_| ()).map_err(|e| format!("{e:#}")) }
        })
        .await;
        if let Ok(Err(e)) | Err(e) = kc.map_err(|e| e.to_string()) {
            warn!("Keychain update failed: {e}");
            self.emit(Event::Notice {
                level: "error".into(),
                title: "Couldn't update the saved password".into(),
                message: format!("Automatic refresh may not be able to sign in. ({e})"),
            });
        }
        self.needs_interactive_login.store(false, Ordering::SeqCst);
        let info = session.account_info();
        let teams: Vec<_> = session.team_summaries();
        {
            let mut st = self.state.lock().unwrap();
            // Another account or team: its App ID headroom isn't known yet.
            if st.account.as_ref().is_none_or(|a| a.email != info.email || a.team_id != info.team_id) {
                *self.app_id_budget.lock().unwrap() = None;
            }
            st.account = Some(info.clone());
            // Apps that were waiting on this sign-in can retry right away.
            for a in st.apps.iter_mut() {
                if a.last_error.as_ref().is_some_and(|e| matches!(e.code.as_str(), "needs_login" | "needs_2fa" | "keychain")) {
                    a.last_attempt_at = None;
                    if let Some(g) = a.github.as_mut() {
                        g.last_update_attempt_at = None;
                    }
                }
            }
        }
        self.save_state();
        *guard = Some(session);
        self.logged_in.store(true, Ordering::SeqCst);
        drop(guard);
        info!("Signed in");
        self.emit_account(true);
        self.trigger_check();
        Ok(json!({ "account": info, "teams": teams }))
    }

    pub async fn logout(&self) -> Result<Value, Failure> {
        crate::checklist::forget_password_cache();
        // Held until the account and its password are gone, so a sign-in or
        // automatic renewal can't complete in between and then be erased.
        let mut guard = self.session.lock().await;
        *guard = None;
        self.logged_in.store(false, Ordering::SeqCst);
        *self.app_id_budget.lock().unwrap() = None;
        let email = self.state.lock().unwrap().account.take().map(|a| a.email);
        // Delete the password first and regardless of the state write: a
        // signed-out account must never be able to sign itself back in.
        let keychain = match email {
            Some(e) => match tokio::task::spawn_blocking(move || secrets::delete_password(&e)).await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(format!("{e:#}")),
                Err(e) => Err(e.to_string()),
            },
            None => Ok(()),
        };
        let persisted = self.persist();
        drop(guard);
        self.emit_account(false);
        if let Err(e) = keychain {
            return Err(f("keychain", "Signed out, but the saved password couldn't be removed from the Keychain.")
                .with_hint(format!("Remove \"dev.loadside.appleid\" in Keychain Access. ({e})")));
        }
        persisted.map_err(|fl| fl.with_hint("Signed out and the saved password was removed, but Loadside couldn't save that it's signed out. Free some disk space."))?;
        Ok(Value::Null)
    }

    /// Get a usable session, signing in again with the saved password if
    /// needed. `allow_prompt` = a human started this and can answer a 2FA
    /// prompt; background work never prompts.
    pub(crate) async fn session(self: &Arc<Self>, force_relogin: bool, allow_prompt: bool) -> Result<Session, Failure> {
        let mut guard = self.session.lock().await;
        if let Some(s) = guard.as_ref() {
            if !force_relogin && !s.is_stale() {
                return Ok(s.clone());
            }
        }
        let account = self.state.lock().unwrap().account.clone().ok_or_else(|| {
            f("needs_login", "You're not signed in.").with_hint("Sign in with your Apple ID in Account.")
        })?;
        if self.needs_interactive_login.load(Ordering::SeqCst) && (!allow_prompt || !self.prompts.has_interactive_client()) {
            return Err(f("needs_2fa", "Sign in again from the Loadside app (or `loadside login`).")
                .with_hint("An automatic sign-in couldn't finish: Apple asked for verification, or no password is saved. Loadside won't retry on its own (each try can send a code to your devices)."));
        }
        let em = account.email.clone();
        let saved = tokio::task::spawn_blocking(move || secrets::password(&em))
            .await
            .map_err(|e| f("internal", &e.to_string()))?
            .map_err(|e| {
                f("keychain", "Couldn't read the saved password from the Keychain.").with_hint(format!(
                    "If macOS asked whether loadsided may use it, choose Always Allow. ({e:#})"
                ))
            })?;
        let Some(password) = saved else {
            // Signed in without "Remember password": nothing unattended can
            // fix this, so stop scheduled work from retrying every few
            // minutes until the user signs in again (login clears this).
            if !allow_prompt && !self.needs_interactive_login.swap(true, Ordering::SeqCst) {
                self.notify("Sign in to Loadside again", "Your Apple ID session expired and no password is saved, so apps can't be refreshed. Open Loadside to sign in.");
            }
            return Err(f("needs_login", "Your Apple ID session expired and no saved password was found.")
                .with_hint("Sign in again in Account or with `loadside login` (tick \"Remember password\" / omit --no-remember to enable unattended refresh)."));
        };
        info!("Session missing or stale; signing in again");
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Bounded (a 2FA prompt included) so a stuck sign-in can't hold the
        // session lock forever.
        let res = match tokio::time::timeout(
            LOGIN_TIMEOUT,
            account::login(&self.config(), &account.email, &password, account.team_id.as_deref(), self.two_factor_callback(flag.clone(), allow_prompt)),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(anyhow::anyhow!("Signing in to Apple timed out.")),
        };
        match res {
            Ok(s) => {
                *guard = Some(s.clone());
                self.logged_in.store(true, Ordering::SeqCst);
                self.needs_interactive_login.store(false, Ordering::SeqCst);
                // Keep the saved account in step with what Apple reports now
                // (name, team, free/paid). Done before releasing the session
                // lock, so a sign-out waiting on it can't be undone by this.
                let info = s.account_info();
                let changed = {
                    let mut st = self.state.lock().unwrap();
                    let changed = st.account.as_ref() != Some(&info);
                    st.account = Some(info);
                    changed
                };
                drop(guard);
                if changed {
                    self.save_state();
                }
                self.emit_account(true);
                Ok(s)
            }
            Err(e) => {
                *guard = None;
                self.logged_in.store(false, Ordering::SeqCst);
                drop(guard);
                self.emit_account(false);
                let fl = errors::explain(&e);
                let stop = flag.load(Ordering::SeqCst)
                    || matches!(
                        fl.code.as_str(),
                        "bad_credentials" | "account_locked" | "two_factor_blocked" | "login_cancelled" | "sign_in_refused" | "anisette_rejected"
                    );
                if stop {
                    self.needs_interactive_login.store(true, Ordering::SeqCst);
                    self.notify("Sign in to Loadside again", "Apple needs you to sign in again before apps can be refreshed. Open Loadside.");
                }
                if flag.load(Ordering::SeqCst) {
                    return Err(f("needs_2fa", "Apple is asking for a two-factor code.")
                        .with_hint("Open Loadside and sign in again to enter the code."));
                }
                Err(fl)
            }
        }
    }

    async fn invalidate_session(&self) {
        *self.session.lock().await = None;
        self.logged_in.store(false, Ordering::SeqCst);
    }

    /// Keep token/anisette updates a pipeline run made to its session copy.
    async fn store_session_dev(&self, s: &Session) {
        let mut g = self.session.lock().await;
        if let Some(cur) = g.as_mut() {
            if cur.email == s.email && cur.team.team_id == s.team.team_id {
                cur.dev = s.dev.clone();
            }
        }
    }

    pub async fn teams(self: &Arc<Self>) -> Result<Value, Failure> {
        let s = self.session(false, false).await?;
        Ok(json!({
            "selected": s.team.team_id,
            "teams": s.team_summaries(),
        }))
    }

    pub async fn select_team(self: &Arc<Self>, team_id: &str) -> Result<Value, Failure> {
        self.session(false, true).await?;
        let mut guard = self.session.lock().await;
        let s = guard.as_mut().ok_or_else(|| f("needs_login", "You're not signed in."))?;
        s.select_team(team_id).map_err(|e| errors::explain(&e))?;
        let info = s.account_info();
        self.state.lock().unwrap().account = Some(info.clone());
        drop(guard);
        *self.app_id_budget.lock().unwrap() = None;
        self.save_state();
        self.emit_account(true);
        Ok(json!(info))
    }

    /// Run an account operation, re-authenticating once if the session expired.
    async fn with_session<T, F, Fut>(self: &Arc<Self>, op: F) -> Result<T, Failure>
    where
        F: Fn(Session) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        // Reads like App IDs and certificates are fetched automatically by
        // the app; they must never pop up a 2FA prompt on their own.
        self.with_session_as(false, op).await
    }

    async fn with_session_as<T, F, Fut>(self: &Arc<Self>, interactive: bool, op: F) -> Result<T, Failure>
    where
        F: Fn(Session) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let s = self.session(false, interactive).await?;
        match op(s).await {
            Ok(v) => Ok(v),
            Err(e) => {
                let fl = errors::explain(&e);
                if fl.code == "session_expired" {
                    let s = self.session(true, interactive).await?;
                    op(s).await.map_err(|e| errors::explain(&e))
                } else {
                    Err(fl)
                }
            }
        }
    }

    pub async fn app_ids(self: &Arc<Self>) -> Result<Value, Failure> {
        let list = self.with_session(|mut s| async move { account::list_app_ids(&mut s).await }).await?;
        self.note_app_id_list(&list);
        let mut v = json!(list);
        v["renewals"] = json!(self.renewals());
        v["next_free_at"] = json!(AppIdBudget::from_list(&list, loadside_core::now()).next_free_at);
        Ok(v)
    }

    /// What installing `path` with `options` would cost in App IDs
    /// (prepares the IPA and lists App IDs; registers nothing).
    /// `auto_bundle_id` picks the bundle ID mode as an install would. Someone
    /// asked for this, so it may prompt for a 2FA code, also as an install would.
    pub async fn plan(self: &Arc<Self>, path: &Path, options: &InstallOptions, auto_bundle_id: bool, udid: Option<&str>) -> Result<Value, Failure> {
        if !path.exists() {
            return Err(f("file_not_found", "The IPA file doesn't exist."));
        }
        let mut options = options.clone();
        let mut keep = None;
        if auto_bundle_id && !options.exact_bundle_id {
            keep = self.choose_exact(path, &options, udid, true).await?;
            options.exact_bundle_id = keep.is_some();
        }
        let plan = match self.plan_with(path, &options).await {
            Err(fl) if keep.is_some_and(|k| k.falls_back(&fl)) => {
                options.exact_bundle_id = false;
                self.plan_with(path, &options).await?
            }
            r => r?,
        };
        let mut v = json!(plan);
        v["exact_bundle_id"] = json!(options.exact_bundle_id);
        // In words, so a script or agent needn't know what the mode means.
        v["bundle_id_note"] = json!(if options.exact_bundle_id {
            "Keeps the app's own bundle ID: replaces any copy with that ID on the phone (for example one installed by Xcode) and keeps its data. --suffix-bundle-id installs a separate copy instead."
        } else {
            "Adds the team ID to the bundle ID: updates a copy Loadside installed that way, and leaves a copy installed by Xcode or the App Store alone."
        });
        Ok(v)
    }

    async fn plan_with(self: &Arc<Self>, path: &Path, options: &InstallOptions) -> Result<pipeline::Plan, Failure> {
        let (p, o) = (path.to_path_buf(), options.clone());
        self.with_session_as(true, move |mut s| {
            let (p, o) = (p.clone(), o.clone());
            async move { pipeline::plan(&mut s, &p, &o).await }
        })
        .await
    }

    /// Whether an install that doesn't say should keep the app's own bundle
    /// IDs: as the copy Loadside already tracks, else only when the account
    /// already has all of them (Xcode registered them, say), so it costs no
    /// App IDs. Never switches a tracked app: that'd be a second copy.
    /// Doesn't unpack the IPA, so signing can still find that the app can't
    /// keep its IDs: see `KeepReason::falls_back`.
    async fn choose_exact(self: &Arc<Self>, path: &Path, options: &InstallOptions, udid: Option<&str>, interactive: bool) -> Result<Option<KeepReason>, Failure> {
        // A custom bundle ID isn't the app's own.
        if options.bundle_id.as_deref().is_some_and(|b| !b.trim().is_empty()) {
            return Ok(None);
        }
        let p = path.to_path_buf();
        // An unreadable IPA: signing it says what's wrong.
        let Some(info) = tokio::task::spawn_blocking(move || ipa::inspect(&p).ok()).await.ok().flatten() else { return Ok(None) };
        {
            let st = self.state.lock().unwrap();
            let team = st.account.as_ref().and_then(|a| a.team_id.clone()).unwrap_or_default();
            if let Some(exact) = pipeline::tracked_exact(&st.apps, &info.bundle_id, &team, udid) {
                return Ok(exact.then_some(KeepReason::Tracked));
            }
        }
        let (team, list) = self
            .with_session_as(interactive, |mut s| async move {
                let list = account::list_app_ids(&mut s).await?;
                Ok((s.team.team_id.clone(), list))
            })
            .await?;
        let info = ipa::with_prepared_ids(&info, options);
        let plan = pipeline::plan_app_ids(&info, options, &team, &list, loadside_core::now());
        Ok(plan.prefers_exact().then_some(KeepReason::Registered))
    }

    pub async fn delete_app_id(self: &Arc<Self>, id: &str) -> Result<Value, Failure> {
        let id = id.to_string();
        self.with_session(|mut s| {
            let id = id.clone();
            async move { account::delete_app_id(&mut s, &id).await }
        })
        .await
        .map_err(|fl| {
            if fl.code == "unknown" {
                fl.with_hint("Free accounts can't delete App IDs; they expire on their own 7 days after creation.")
            } else {
                fl
            }
        })?;
        Ok(Value::Null)
    }

    pub async fn certs(self: &Arc<Self>) -> Result<Value, Failure> {
        let machine = self.config().machine_name;
        self.with_session(|mut s| {
            let m = machine.clone();
            async move { account::list_certs(&mut s, &m).await }
        })
        .await
        .map(|v| json!(v))
    }

    pub async fn revoke_cert(self: &Arc<Self>, serial: &str) -> Result<Value, Failure> {
        let serial = serial.to_string();
        self.with_session(|mut s| {
            let serial = serial.clone();
            async move { account::revoke_cert(&mut s, &serial).await }
        })
        .await?;
        Ok(Value::Null)
    }

    // ------------------------------------------------------------------
    // Jobs
    // ------------------------------------------------------------------

    pub(crate) fn update_job(&self, id: &str, upd: impl FnOnce(&mut JobInfo)) {
        let job = {
            let mut jobs = self.jobs.lock().unwrap();
            let Some(j) = jobs.iter_mut().find(|j| j.id == id) else { return };
            upd(j);
            j.clone()
        };
        self.emit(Event::Job { job });
    }

    pub(crate) fn job_active_for_app(&self, app_id: &str) -> bool {
        self.jobs
            .lock()
            .unwrap()
            .iter()
            .any(|j| j.app_id.as_deref() == Some(app_id) && matches!(j.status, JobStatus::Queued | JobStatus::Running))
    }

    pub fn enqueue(&self, spec: JobSpec, background: bool) -> Result<String, Failure> {
        let id = short_id();
        let (kind, title, app_id, udid) = match &spec {
            JobSpec::Install(p) => {
                let name = Path::new(&p.path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                let install = p.install.unwrap_or(true);
                let kind = if install { JobKind::Install } else { JobKind::Export };
                let verb = if install { "Install" } else { "Export" };
                (kind, format!("{verb} {name}"), None, p.device_udid.clone())
            }
            JobSpec::Refresh { app_id, reinstall, .. } => {
                let st = self.state.lock().unwrap();
                let app = st.app(app_id).ok_or_else(|| f("not_found", "Unknown app."))?;
                let verb = if *reinstall { "Reinstall" } else { "Refresh" };
                (JobKind::Refresh, format!("{verb} {}", app.name), Some(app_id.clone()), Some(app.device_udid.clone()))
            }
            JobSpec::Update { app_id } => {
                let st = self.state.lock().unwrap();
                let app = st.app(app_id).ok_or_else(|| f("not_found", "Unknown app."))?;
                let gh = app.github.as_ref().ok_or_else(|| f("no_github", "This app isn't connected to a GitHub repository."))?;
                let tag = gh
                    .available_release
                    .as_ref()
                    .map(|r| format!(" to {}", r.tag))
                    .unwrap_or_default();
                (JobKind::Update, format!("Update {}{tag}", app.name), Some(app_id.clone()), Some(app.device_udid.clone()))
            }
        };
        let job = JobInfo {
            id: id.clone(),
            kind,
            title,
            app_id,
            device_udid: udid,
            status: JobStatus::Queued,
            stage: "Waiting".into(),
            progress: 0.0,
            background,
            created_at: loadside_core::now(),
            finished_at: None,
            error: None,
            output_path: None,
            warnings: vec![],
        };
        {
            // Check-and-insert under one lock so two refreshes can't both pass.
            let mut jobs = self.jobs.lock().unwrap();
            if let Some(aid) = &job.app_id {
                if self.removing.lock().unwrap().contains(aid) {
                    return Err(f("busy", "This app is being removed."));
                }
                if jobs.iter().any(|j| j.app_id.as_deref() == Some(aid) && matches!(j.status, JobStatus::Queued | JobStatus::Running)) {
                    return Err(f("already_queued", "A job for this app is already queued."));
                }
            }
            jobs.push(job.clone());
            while jobs.len() > MAX_JOBS_KEPT {
                match jobs.iter().position(|j| j.finished_at.is_some()) {
                    Some(pos) => {
                        jobs.remove(pos);
                    }
                    None => break,
                }
            }
        }
        if let JobSpec::Install(p) = &spec {
            let mut inputs: Vec<PathBuf> = p.options.inject.clone();
            inputs.push(PathBuf::from(&p.path));
            inputs.extend(p.export_path.as_ref().map(PathBuf::from));
            self.job_inputs.lock().unwrap().insert(id.clone(), inputs);
        }
        self.emit(Event::Job { job });
        self.queue
            .send(QueuedJob { id: id.clone(), spec, background })
            .map_err(|_| f("internal", "job queue closed"))?;
        Ok(id)
    }

    pub fn cancel_job(&self, id: &str) -> Result<Value, Failure> {
        // Status changes happen under the jobs lock, so the worker either sees
        // Cancelled or has already claimed the job (then it's not Queued here).
        let mut ok = false;
        self.update_job(id, |j| {
            if j.status == JobStatus::Queued {
                j.status = JobStatus::Cancelled;
                j.finished_at = Some(loadside_core::now());
                j.stage = "Cancelled".into();
                ok = true;
            }
        });
        if ok { Ok(Value::Null) } else { Err(f("not_cancellable", "Only queued jobs can be cancelled.")) }
    }

    pub fn clear_jobs(&self) {
        self.jobs.lock().unwrap().retain(|j| j.finished_at.is_none());
    }

    pub async fn worker(self: Arc<Self>, mut rx: mpsc::UnboundedReceiver<QueuedJob>) {
        while let Some(job) = rx.recv().await {
            // Atomically claim the job: only a Queued job (not cancelled, not
            // cleared from history) may start.
            let claimed = {
                let mut jobs = self.jobs.lock().unwrap();
                match jobs.iter_mut().find(|j| j.id == job.id) {
                    Some(j) if j.status == JobStatus::Queued => {
                        j.status = JobStatus::Running;
                        j.stage = "Starting".into();
                        Some(j.clone())
                    }
                    _ => None,
                }
            };
            let Some(claimed) = claimed else {
                self.job_inputs.lock().unwrap().remove(&job.id);
                continue;
            };
            self.emit(Event::Job { job: claimed });
            // Run on its own task so a panic fails this job instead of
            // silently killing the queue.
            let engine = self.clone();
            let (id, spec, background) = (job.id.clone(), job.spec.clone(), job.background);
            let handle = tokio::spawn(async move {
                match &spec {
                    JobSpec::Install(p) => engine.run_install(&id, p, background).await,
                    JobSpec::Refresh { app_id, reinstall, skip_update } => engine.run_refresh(&id, app_id, background, *reinstall, *skip_update).await,
                    JobSpec::Update { app_id } => engine.run_update(&id, app_id, background).await,
                }
            });
            let result = handle.await.unwrap_or_else(|e| {
                error!("Job {} crashed: {e}", job.id);
                Err(f("internal", "Loadside hit an internal error while running this job.")
                    .with_hint("Please report it with the log (Activity → Logs, or `loadside logs`). Other jobs keep running."))
            });
            self.job_inputs.lock().unwrap().remove(&job.id);
            let now = loadside_core::now();
            match result {
                Ok(()) => self.update_job(&job.id, |j| {
                    j.status = JobStatus::Succeeded;
                    j.progress = 1.0;
                    j.stage = "Done".into();
                    j.finished_at = Some(now);
                }),
                Err(fl) => {
                    warn!("Job {} failed: {} | {}", job.id, fl.message, fl.detail.clone().unwrap_or_default());
                    let mut shown = fl.clone();
                    shown.detail = shown.detail.map(|d| d.chars().take(4000).collect());
                    self.update_job(&job.id, |j| {
                        j.status = JobStatus::Failed;
                        j.stage = "Failed".into();
                        j.error = Some(shown);
                        j.finished_at = Some(now);
                    });
                }
            }
        }
    }

    pub(crate) fn progress_for(self: &Arc<Self>, job_id: &str) -> pipeline::Progress {
        self.scaled_progress_for(job_id, 0.0, 1.0)
    }

    pub(crate) fn scaled_progress_for(self: &Arc<Self>, job_id: &str, start: f32, end: f32) -> pipeline::Progress {
        let engine = self.clone();
        let id = job_id.to_string();
        let last = Arc::new(Mutex::new((String::new(), -1.0f32)));
        Arc::new(move |stage: &str, p: f32| {
            let scaled = (start + p.clamp(0.0, 1.0) * (end - start)).clamp(0.0, 1.0);
            {
                let mut l = last.lock().unwrap();
                if l.0 == stage && (scaled - l.1).abs() < 0.01 {
                    return;
                }
                *l = (stage.to_string(), scaled);
            }
            engine.update_job(&id, |j| {
                j.stage = stage.to_string();
                j.progress = scaled;
            });
        })
    }

    fn cert_chooser(self: &Arc<Self>, background: bool) -> Option<CertChooser> {
        let engine = self.clone();
        let auto_revoke = self.config().auto_revoke_own_certs;
        if background && !auto_revoke {
            return None;
        }
        Some(Arc::new(move |certs: Vec<CertSummary>| {
            let engine = engine.clone();
            Box::pin(async move {
                if background || !engine.prompts.has_interactive_client() {
                    // Unattended: revoke at most one of our own (the one that
                    // expires first), never more, never someone else's.
                    let oldest = certs
                        .iter()
                        .filter(|c| c.ours)
                        .min_by_key(|c| c.expires_at.unwrap_or(i64::MAX))
                        .map(|c| c.serial_number.clone());
                    return if auto_revoke { oldest.map(|s| vec![s]) } else { None };
                }
                let offered: Vec<String> = certs.iter().map(|c| c.serial_number.clone()).collect();
                let v = engine.prompts.ask("max_certs", json!({ "certificates": certs }), PROMPT_TIMEOUT).await.ok()?;
                let serials: Vec<String> = serde_json::from_value(v.get("revoke").cloned().unwrap_or(Value::Null)).ok()?;
                // Only certificates we actually showed may be revoked.
                if serials.is_empty() || serials.iter().any(|s| !offered.contains(s)) {
                    return None;
                }
                Some(serials)
            })
        }))
    }

    /// Run the pipeline, re-authenticating and retrying once if the session expired.
    pub(crate) async fn sign_with_retry<'r>(
        self: &Arc<Self>,
        req: impl Fn() -> pipeline::Request<'r>,
        job_id: &str,
        background: bool,
    ) -> Result<pipeline::Outcome, Failure> {
        self.sign_with_retry_progress(req, self.progress_for(job_id), background).await
    }

    pub(crate) async fn sign_with_retry_progress<'r>(
        self: &Arc<Self>,
        req: impl Fn() -> pipeline::Request<'r>,
        progress: pipeline::Progress,
        background: bool,
    ) -> Result<pipeline::Outcome, Failure> {
        let config = self.config();
        let mut force = false;
        for attempt in 0..2 {
            let mut session = self.session(force, !background).await?;
            // Bounded: one stuck network or device call mustn't hold the single
            // job queue (and everything waiting behind it) forever.
            let res = match tokio::time::timeout(
                JOB_TIMEOUT,
                pipeline::run(&mut session, &config, req(), progress.clone(), self.cert_chooser(background)),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => {
                    return Err(f("timeout", "Signing or installing took too long and was stopped.")
                        .with_hint("Check that the device stays unlocked and connected, then try again."));
                }
            };
            self.store_session_dev(&session).await;
            match res {
                Ok(o) => return Ok(o),
                Err(e) => {
                    let fl = errors::explain(&e);
                    if fl.code == "session_expired" && attempt == 0 {
                        self.invalidate_session().await;
                        force = true;
                        continue;
                    }
                    return Err(fl);
                }
            }
        }
        unreachable!()
    }

    async fn pick_device(self: &Arc<Self>, wanted: Option<&str>) -> Result<String, Failure> {
        if let Some(u) = wanted.filter(|u| !u.is_empty()) {
            if !self.ensure_device_connected(u).await {
                return Err(self.not_reachable(u, "The selected device isn't connected."));
            }
            return Ok(u.to_string());
        }
        let mut devs = self.devices();
        if devs.is_empty() {
            let _ = self.reconcile_devices(false, Search::User).await;
            devs = self.devices();
        }
        match devs.as_slice() {
            [one] => Ok(one.udid.clone()),
            [] => {
                let known = self.state.lock().unwrap().known_devices.iter().max_by_key(|k| k.last_seen).map(|k| (k.udid.clone(), k.name.clone()));
                Err(match known {
                    Some((udid, name)) => self.not_reachable(&udid, &format!("{name} isn't reachable right now.")),
                    None => f("device_not_found", "No device connected.")
                        .with_hint("Connect your iPhone/iPad with a cable, unlock it and tap \"Trust\". With Wi-Fi sync on, it also shows up over the same Wi-Fi network."),
                })
            }
            _ => Err(f("choose_device", "More than one device is connected.").with_hint("Pick which device to install to.")),
        }
    }

    /// Delete hand-off files (Incoming, Exports) older than `min_age`, except
    /// those an app still refreshes from or a queued/running job will read.
    pub fn sweep_staging(&self, min_age: Duration) {
        let mut keep: Vec<PathBuf> = Vec::new();
        {
            let st = self.state.lock().unwrap();
            for a in &st.apps {
                keep.push(a.source_path.clone());
                keep.extend(a.options.inject.iter().cloned());
            }
        }
        for inputs in self.job_inputs.lock().unwrap().values() {
            keep.extend(inputs.iter().cloned());
        }
        for dir in [paths::incoming_dir(), paths::exports_dir()] {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if keep.iter().any(|k| k.starts_with(&p)) {
                    continue;
                }
                let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > min_age);
                if old {
                    let _ = std::fs::remove_dir_all(&p).or_else(|_| std::fs::remove_file(&p));
                }
            }
        }
    }

    pub(crate) fn library_copy(&self, src: &Path, record_id: &str) -> Result<PathBuf> {
        let lib = paths::library_dir();
        std::fs::create_dir_all(&lib)?;
        let dest = if src.is_dir() { lib.join(format!("{record_id}.app")) } else { lib.join(format!("{record_id}.ipa")) };
        if src == dest {
            return Ok(dest);
        }
        let tmp = dest.with_extension("partial");
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_file(&tmp);
        if src.is_dir() {
            ipa::copy_dir(src, &tmp)?;
            // Swap directories without a moment where neither exists.
            let old = dest.with_extension("old");
            let _ = std::fs::remove_dir_all(&old);
            if dest.exists() {
                std::fs::rename(&dest, &old)?;
            }
            std::fs::rename(&tmp, &dest)?;
            let _ = std::fs::remove_dir_all(&old);
        } else {
            std::fs::copy(src, &tmp).context("copying IPA into the library")?;
            // rename() replaces the old file atomically.
            std::fs::rename(&tmp, &dest)?;
        }
        // Switching between an .ipa and an .app source leaves the other behind.
        let other = if src.is_dir() { lib.join(format!("{record_id}.ipa")) } else { lib.join(format!("{record_id}.app")) };
        let _ = std::fs::remove_file(&other);
        let _ = std::fs::remove_dir_all(&other);
        Ok(dest)
    }

    /// Copy injected tweaks next to the library IPA so refresh keeps working
    /// after the user deletes the originals.
    fn library_inject(&self, items: &[PathBuf], record_id: &str) -> Result<Vec<PathBuf>> {
        let dir = paths::library_dir().join(format!("{record_id}-inject"));
        if items.is_empty() {
            // A reinstall without tweaks: drop the old ones.
            let _ = std::fs::remove_dir_all(&dir);
            return Ok(vec![]);
        }
        if items.iter().all(|i| i.starts_with(&dir)) {
            return Ok(items.to_vec());
        }
        let tmp = dir.with_extension("partial");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        let mut out = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let name = item.file_name().context("bad injection path")?;
            // Prefix keeps two tweaks with the same file name apart.
            let sub = tmp.join(i.to_string());
            std::fs::create_dir_all(&sub)?;
            let to = sub.join(name);
            if item.is_dir() {
                ipa::copy_dir(item, &to)?;
            } else {
                std::fs::copy(item, &to)?;
            }
            out.push(dir.join(i.to_string()).join(name));
        }
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::rename(&tmp, &dir)?;
        Ok(out)
    }

    async fn run_install(self: &Arc<Self>, job_id: &str, p: &InstallParams, background: bool) -> Result<(), Failure> {
        let src = PathBuf::from(&p.path);
        if !src.exists() {
            return Err(f("file_not_found", "The IPA file doesn't exist anymore.").with_hint("It may have been moved or deleted."));
        }
        let install = p.install.unwrap_or(true);
        let udid = if install {
            Some(self.pick_device(p.device_udid.as_deref()).await?)
        } else {
            p.device_udid.clone().filter(|u| !u.is_empty() && self.device_connected(u))
        };

        let mut resolved = p.clone();
        let mut keep = None;
        if p.auto_bundle_id && !p.options.exact_bundle_id {
            let progress = self.progress_for(job_id);
            progress("Checking App IDs", 0.01);
            keep = self.choose_exact(&src, &p.options, udid.as_deref(), !background).await?;
            resolved.options.exact_bundle_id = keep.is_some();
            if let Some(k) = keep {
                progress("Keeping the app's own bundle ID", 0.02);
                self.update_job(job_id, |j| j.warnings.push(k.note().into()));
            }
        }
        let mut p = &resolved;

        let ipa_id = if install {
            let s2 = src.clone();
            tokio::task::spawn_blocking(move || ipa::inspect(&s2).ok().map(|i| i.bundle_id)).await.ok().flatten()
        } else {
            None
        };
        // Heads-up about the free-account 3 app limit.
        if install {
            let ipa_id = ipa_id.clone();
            let st = self.state.lock().unwrap();
            // What this install will be signed as: the custom bundle ID if one
            // was given, plus the team suffix. Same final ID = an update.
            let team = st.account.as_ref().and_then(|a| a.team_id.clone()).unwrap_or_default();
            let base = p.options.bundle_id.as_deref().map(str::trim).filter(|b| !b.is_empty()).map(str::to_string).or(ipa_id);
            let final_id = base.map(|b| if p.options.exact_bundle_id { b } else { format!("{b}.{team}") });
            if st.account.as_ref().and_then(|a| a.is_free) == Some(true) {
                let now = loadside_core::now();
                let active = st
                    .apps
                    .iter()
                    .filter(|a| Some(&a.device_udid) == udid.as_ref())
                    .filter(|a| a.on_device != Some(false) && a.expires_at.is_none_or(|e| e > now))
                    // Updating an app that's already there doesn't take a slot.
                    .filter(|a| final_id.as_deref() != Some(a.bundle_id.as_str()))
                    .count();
                if active >= 3 {
                    let w = "This device already has 3 active apps from Loadside; free accounts allow 3 at a time.".to_string();
                    self.update_job(job_id, |j| j.warnings.push(w));
                }
            }
        }

        let export = p.export_path.as_ref().map(PathBuf::from);
        let target = udid.as_deref().map(|u| self.target(u));
        let sign = |options: &InstallOptions| {
            let (options, target, export, src) = (options.clone(), &target, &export, &src);
            async move {
                self.sign_with_retry(
                    || pipeline::Request {
                        source: src,
                        options: &options,
                        device: target.as_ref(),
                        export_to: export.as_deref(),
                        install,
                        expect_bundle_id: None,
                        background,
                    },
                    job_id,
                    background,
                )
                .await
            }
        };
        let mut outcome = sign(&p.options).await;
        let suffixed;
        if let (Some(k), Err(fl)) = (keep, &outcome) {
            if k.falls_back(fl) {
                info!("Can't keep the app's own bundle ID ({}); adding the team ID instead", fl.code);
                self.update_job(job_id, |j| j.warnings.retain(|w| w != k.note()));
                let options = InstallOptions { exact_bundle_id: false, ..p.options.clone() };
                suffixed = InstallParams { options, ..p.clone() };
                p = &suffixed;
                outcome = sign(&p.options).await;
            }
        }
        let outcome = match outcome {
            Ok(o) => o,
            Err(fl) => {
                return Err(match (udid.as_deref(), ipa_id.as_deref()) {
                    // In exact mode the unmodified ID is the one being installed.
                    (Some(u), Some(orig)) if install && !p.options.exact_bundle_id => self.note_original_copy(fl, u, orig).await,
                    _ => fl,
                });
            }
        };
        if let Some(list) = &outcome.app_id_list {
            self.note_app_id_list(list);
        }
        let warnings = outcome.warnings.clone();
        let out = outcome.exported.as_ref().map(|p| p.display().to_string());
        self.update_job(job_id, |j| {
            j.warnings.extend(warnings);
            j.output_path = out;
            j.app_id = None;
        });

        if !install {
            if let Some(path) = &outcome.exported {
                self.notify("Signed IPA ready", &format!("{} → {}", outcome.name, path.display()));
            }
            return Ok(());
        }

        let udid = udid.unwrap_or_default();
        let now = loadside_core::now();
        let existing_id = {
            let st = self.state.lock().unwrap();
            st.apps.iter().find(|a| a.bundle_id == outcome.bundle_id && a.device_udid == udid).map(|a| a.id.clone())
        };
        let record_id = existing_id.clone().unwrap_or_else(short_id);
        let mut options = p.options.clone();
        // Files the app staged for this job live in Incoming, which is swept;
        // an app must never refresh from there, whatever the setting says.
        let staged = src.starts_with(paths::incoming_dir()) || options.inject.iter().any(|i| i.starts_with(paths::incoming_dir()));
        let source_path = if self.config().keep_library_copy || staged {
            let (eng, s2, rid, inj) = (self.clone(), src.clone(), record_id.clone(), options.inject.clone());
            let copied = tokio::task::spawn_blocking(move || -> Result<(PathBuf, Vec<PathBuf>)> {
                Ok((eng.library_copy(&s2, &rid)?, eng.library_inject(&inj, &rid)?))
            })
            .await;
            match copied {
                Ok(Ok((path, inject))) => {
                    options.inject = inject;
                    path
                }
                Ok(Err(e)) => {
                    // The record then points at the staged files; the sweep and
                    // the app both leave files an app refers to alone.
                    warn!("Couldn't keep a library copy ({e:#}); refreshes will use the original files");
                    src.clone()
                }
                Err(e) => {
                    warn!("Library copy task failed: {e}");
                    src.clone()
                }
            }
        } else {
            src.clone()
        };
        {
            let mut st = self.state.lock().unwrap();
            let existing_prev = st.app(&record_id).cloned();
            let github = match p.github.clone() {
                Some(mut gh) => {
                    // Only stamp last_checked_at if this install actually came from a fetched release.
                    if gh.installed_release_id.is_some() {
                        gh.last_checked_at = gh.last_checked_at.or(Some(now));
                    }
                    gh.available_release = None;
                    gh.last_check_error = None;
                    gh.consecutive_update_failures = 0;
                    gh.last_update_attempt_at = None;
                    Some(gh)
                }
                None => existing_prev.and_then(|prev| {
                    let mut gh = prev.github?;
                    // User installed a local IPA over an already-tracked app: keep the GitHub
                    // connection, clear ETag so the next check reconciles cleanly, and clear
                    // stale installed release IDs if the version changed.
                    gh.etag = None;
                    if prev.version != outcome.version {
                        gh.installed_release_id = None;
                        gh.installed_tag = None;
                        gh.installed_asset_name = None;
                    }
                    if let Some(avail) = gh.available_release.clone()
                        && !loadside_core::github::is_newer_release(None, None, outcome.version.as_deref(), &avail)
                    {
                        // The pending release is no longer an update. Only claim
                        // it's what's installed if the versions actually match:
                        // a newer local build must not inherit an older tag (a
                        // later hotfix of that older line would then look newer).
                        gh.available_release = None;
                        if outcome.version.as_deref().is_some_and(|v| loadside_core::github::release_matches_version(&avail.tag, v)) {
                            gh.installed_release_id = Some(avail.release_id);
                            gh.installed_tag = Some(avail.tag.clone());
                        }
                    }
                    Some(gh)
                }),
            };
            let rec = AppRecord {
                id: record_id.clone(),
                name: outcome.name.clone(),
                version: outcome.version.clone(),
                original_bundle_id: outcome.original_bundle_id.clone(),
                bundle_id: outcome.bundle_id.clone(),
                source_path,
                options,
                device_udid: udid.clone(),
                device_name: outcome.device_name.clone().unwrap_or_default(),
                // The identity that actually signed it, not whatever is selected now.
                team_id: outcome.team_id.clone(),
                email: outcome.email.clone(),
                installed_at: now,
                last_refreshed_at: Some(now),
                expires_at: outcome.expires_at,
                last_attempt_at: Some(now),
                last_error: None,
                consecutive_failures: 0,
                on_device: Some(true),
                github,
                app_ids: outcome.app_ids.clone(),
            };
            match st.app_mut(&record_id) {
                Some(r) => *r = AppRecord { installed_at: r.installed_at, ..rec },
                None => st.apps.push(rec),
            }
        }
        self.persist().map_err(|fl| fl.with_hint("The app was installed, but Loadside couldn't record it, so it won't be refreshed automatically. Free some disk space and install it again."))?;
        self.emit_apps();
        self.pin_repo_id_soon(&record_id);
        self.update_job(job_id, |j| j.app_id = Some(record_id.clone()));
        if background || !self.prompts.has_interactive_client() {
            let until = outcome.expires_at.map(|e| format!(" Valid until {}.", fmt_date(e))).unwrap_or_default();
            self.notify("Installed", &format!("{} is on {}.{until}", outcome.name, outcome.device_name.unwrap_or_default()));
        }
        Ok(())
    }

    /// When an install fails without a clear reason, say whether the IPA's
    /// unmodified bundle ID (typically a copy installed by Xcode or another
    /// tool) is on the device too: it's a separate app (Loadside appends the
    /// team ID), but it is the first thing worth ruling out.
    async fn note_original_copy(self: &Arc<Self>, mut fl: Failure, udid: &str, original_id: &str) -> Failure {
        if !matches!(fl.code.as_str(), "install_failed" | "unknown" | "entitlements_invalid") {
            return fl;
        }
        let check = async {
            let mut c = self.connect(udid).await.ok()?;
            c.installed(vec![original_id.to_string()]).await.ok()
        };
        if let Ok(Some(set)) = tokio::time::timeout(Duration::from_secs(20), check).await
            && set.contains(original_id)
        {
            {
                let note = format!(
                    "{original_id} (the unmodified app, probably installed by Xcode or another tool) is also on this device. Loadside installs its own copy under a team-suffixed bundle ID, so the two are separate apps; if this keeps failing, try deleting that copy and retry."
                );
                fl.hint = Some(match fl.hint.take() {
                    Some(h) => format!("{h} {note}"),
                    None => note,
                });
            }
        }
        fl
    }

    async fn run_refresh(self: &Arc<Self>, job_id: &str, app_id: &str, background: bool, reinstall: bool, skip_update: bool) -> Result<(), Failure> {
        let rec = self.state.lock().unwrap().app(app_id).cloned().ok_or_else(|| f("not_found", "Unknown app."))?;
        let now = loadside_core::now();
        self.mutate_app(app_id, |a| a.last_attempt_at = Some(now));

        let result = async {
            // Refreshing under another Apple ID / team would sign a different
            // bundle ID and install a second copy.
            if !rec.team_id.is_empty() || !rec.email.is_empty() {
                let s = self.session(false, !background).await?;
                let email_ok = rec.email.is_empty() || rec.email.eq_ignore_ascii_case(&s.email);
                let team_ok = rec.team_id.is_empty() || rec.team_id == s.team.team_id;
                if !email_ok || !team_ok {
                    return Err(f("team_mismatch", &format!("{} was installed with a different Apple ID or team.", rec.name))
                        .with_hint(format!(
                            "Switch back to {} (team {}) in Account to refresh it, or remove it and install it again with the current account.",
                            if rec.email.is_empty() { "that account" } else { &rec.email },
                            if rec.team_id.is_empty() { "?" } else { &rec.team_id }
                        )));
                }
            }
            if !self.ensure_device_connected(&rec.device_udid).await {
                let name = if rec.device_name.is_empty() { "The device" } else { &rec.device_name };
                return Err(self.not_reachable(&rec.device_udid, &format!("{name} isn't connected.")));
            }
            let can_fetch_github = !reinstall
                && !skip_update
                && rec.github.as_ref().is_some_and(|g| {
                    matches!(g.policy, loadside_core::state::UpdatePolicy::OnRefresh | loadside_core::state::UpdatePolicy::Immediate)
                });
            if !rec.source_path.exists() && !can_fetch_github {
                return Err(f("source_missing", "The original IPA for this app is gone.")
                    .with_hint("Install it again from an IPA file (Install → choose file)."));
            }
            self.progress_for(job_id)("Checking device", 0.01);
            // Unattended refreshes must not resurrect an app the user deleted;
            // a click on Refresh/Reinstall should.
            // Refresh only re-signs what's there: a missing app is reinstalled
            // only by an explicit Reinstall. Unattended runs also need a
            // positive answer from the device before they install anything.
            if !reinstall {
                let present = tokio::time::timeout(Duration::from_secs(60), async {
                    match self.connect(&rec.device_udid).await {
                        Ok(mut c) => c.installed(vec![rec.bundle_id.clone()]).await.ok().map(|set| set.contains(&rec.bundle_id)),
                        Err(_) => None,
                    }
                })
                .await
                .ok()
                .flatten();
                match present {
                    Some(false) => {
                        self.mutate_app(app_id, |a| a.on_device = Some(false));
                        self.emit_apps();
                        return Err(f("not_on_device", "The app was deleted from the device, so it wasn't refreshed.")
                            .with_hint("Use Reinstall to put it back (or `loadside refresh --reinstall <id>`), or Remove to forget it."));
                    }
                    None => {
                        return Err(f("device_not_found", "Couldn't check the device, so the refresh was skipped.")
                            .with_hint(crate::checklist::NOT_CONNECTED_HINT));
                    }
                    _ => {}
                }
            }
            // If this app tracks GitHub releases with "on refresh" (or "immediate"),
            // check for and pull the new release IPA right now so refreshing also
            // updates it in one go. If GitHub download, validation, or signing fails,
            // fall back to the local library IPA so the app never expires.
            let mut fetched_release: Option<(loadside_core::state::ReleaseInfo, crate::github::TempDownload, crate::github::StagedLibraryFile)> = None;
            let mut extra_warnings: Vec<String> = Vec::new();
            if !reinstall && !skip_update {
                if let Some((rel, dl_res)) = self.maybe_fetch_release_for_refresh(job_id, &rec, background).await {
                    match dl_res {
                        Ok((tmp, staged_lib)) => fetched_release = Some((rel, tmp, staged_lib)),
                        Err(fl) => {
                            if rec.source_path.exists() {
                                let w = format!(
                                    "Couldn't fetch {} from GitHub ({}); refreshed the installed version instead.",
                                    rel.tag, fl.message
                                );
                                warn!("{w}");
                                extra_warnings.push(w);
                                let now_ts = loadside_core::now();
                                let transient = matches!(fl.code.as_str(), "network" | "github_rate_limit");
                                self.mutate_app(app_id, |a| {
                                    if let Some(g) = a.github.as_mut() {
                                        g.last_check_error = Some(Failure { detail: None, ..fl.clone() });
                                        g.last_update_attempt_at = Some(now_ts);
                                        if !transient {
                                            g.consecutive_update_failures += 1;
                                        }
                                    }
                                });
                            } else {
                                return Err(fl);
                            }
                        }
                    }
                }
            }

            if fetched_release.is_none() && !rec.source_path.exists() {
                return Err(f("source_missing", "The original IPA for this app is gone.")
                    .with_hint("Install it again from an IPA file (Install → choose file)."));
            }
            let target = self.target(&rec.device_udid);
            let outcome = if let Some((ref rel, ref tmp, _)) = fetched_release {
                let source_to_sign = tmp.path().to_path_buf();
                let res = self
                    .sign_with_retry_progress(
                        || pipeline::Request {
                            source: &source_to_sign,
                            options: &rec.options,
                            device: Some(&target),
                            export_to: None,
                            install: true,
                            expect_bundle_id: Some(&rec.bundle_id),
                            background,
                        },
                        self.scaled_progress_for(job_id, 0.28, 1.0),
                        background,
                    )
                    .await;
                match res {
                    Ok(o) => o,
                    Err(fl) if rec.source_path.exists() && !matches!(fl.code.as_str(), "device_not_found" | "device_locked" | "device_disconnected" | "device_timeout" | "device_unreachable" | "needs_2fa" | "needs_login" | "team_mismatch") => {
                        let w = format!(
                            "Couldn't install {} from GitHub ({}); refreshed the installed version instead.",
                            rel.tag, fl.message
                        );
                        warn!("{w}");
                        extra_warnings.push(w);
                        let now_ts = loadside_core::now();
                        self.mutate_app(app_id, |a| {
                            if let Some(g) = a.github.as_mut() {
                                g.last_check_error = Some(Failure { detail: None, ..fl.clone() });
                                g.last_update_attempt_at = Some(now_ts);
                                g.consecutive_update_failures += 1;
                            }
                        });
                        fetched_release = None;
                        self.sign_with_retry_progress(
                            || pipeline::Request {
                                source: &rec.source_path,
                                options: &rec.options,
                                device: Some(&target),
                                export_to: None,
                                install: true,
                                expect_bundle_id: Some(&rec.bundle_id),
                                background,
                            },
                            self.progress_for(job_id),
                            background,
                        )
                        .await?
                    }
                    Err(fl) => return Err(fl),
                }
            } else {
                self.sign_with_retry_progress(
                    || pipeline::Request {
                        source: &rec.source_path,
                        options: &rec.options,
                        device: Some(&target),
                        export_to: None,
                        install: true,
                        expect_bundle_id: Some(&rec.bundle_id),
                        background,
                    },
                    self.progress_for(job_id),
                    background,
                )
                .await?
            };
            Ok((outcome, fetched_release, extra_warnings))
        }
        .await;

        match result {
            Ok((outcome, fetched_release, mut extra_warnings)) => {
                let now = loadside_core::now();
                let mut updated_tag: Option<String> = None;
                let expected_repo = rec.github.as_ref().map(|g| g.repo.clone());
                let (applied_release, new_source_path) = if let Some((rel, _tmp, staged_lib)) = fetched_release {
                    let committed = tokio::task::spawn_blocking(move || staged_lib.commit())
                        .await
                        .ok()
                        .and_then(|r| match r {
                            Ok(p) => Some(p),
                            Err(e) => {
                                warn!("Updated {} on device, but couldn't finalize library IPA: {e:#}", rec.name);
                                None
                            }
                        });
                    if committed.is_some() {
                        updated_tag = Some(rel.tag.clone());
                    } else {
                        extra_warnings.push("Updated on the device, but couldn't update Loadside's local library copy.".into());
                    }
                    (Some(rel), committed)
                } else {
                    (None, None)
                };
                self.mutate_app(app_id, |a| {
                    a.last_refreshed_at = Some(now);
                    a.app_ids = outcome.app_ids.clone();
                    a.expires_at = outcome.expires_at.or(a.expires_at);
                    a.last_error = None;
                    a.consecutive_failures = 0;
                    a.on_device = Some(true);
                    a.name = outcome.name.clone();
                    a.version = outcome.version.clone().or(a.version.clone());
                    a.original_bundle_id = outcome.original_bundle_id.clone();
                    a.bundle_id = outcome.bundle_id.clone();
                    if let Some(p) = &new_source_path {
                        a.source_path = p.clone();
                    }
                    if new_source_path.is_some() {
                        if let Some(ref rel) = applied_release {
                            if let Some(gh) = a.github.as_mut() {
                                if expected_repo.as_deref().is_none_or(|r| gh.repo.eq_ignore_ascii_case(r)) {
                                    gh.installed_release_id = Some(rel.release_id);
                                    gh.installed_tag = Some(rel.tag.clone());
                                    gh.installed_asset_name = Some(rel.asset.name.clone());
                                    if gh.available_release.as_ref().map(|r| r.release_id) == Some(rel.release_id) {
                                        gh.available_release = None;
                                    }
                                    gh.consecutive_update_failures = 0;
                                    gh.last_check_error = None;
                                }
                            }
                        }
                    }
                });
                if let Some(list) = &outcome.app_id_list {
                    self.note_app_id_list(list);
                }
                self.save_state();
                self.emit_apps();
                let mut ws = extra_warnings;
                ws.extend(outcome.warnings.clone());
                self.update_job(job_id, |j| j.warnings.extend(ws));
                if background {
                    let until = outcome.expires_at.map(|e| format!(" Valid until {}.", fmt_date(e))).unwrap_or_default();
                    if let Some(tag) = updated_tag {
                        self.notify("Updated", &format!("{} {tag} is on {}.{until}", outcome.name, rec.device_name));
                    } else {
                        self.notify("Refreshed", &format!("{}.{until}", rec.name));
                    }
                }
                Ok(())
            }
            Err(fl) => {
                // Device-away / locked / transient Wi-Fi drop / sign-in-needed aren't signing
                // failures: they shouldn't push the next attempt out with 30m->12h backoff.
                let transient = matches!(
                    fl.code.as_str(),
                    "not_on_device" | "device_not_found" | "device_locked" | "device_disconnected" | "device_timeout" | "device_unreachable"
                        | "timeout" | "network" | "needs_2fa" | "needs_login"
                );
                if transient && fl.code != "not_on_device" {
                    // due_apps allows a retry after 5 minutes; make sure a
                    // check actually happens then.
                    let tx = self.check_tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(305)).await;
                        let _ = tx.send(());
                    });
                }
                self.mutate_app(app_id, |a| {
                    a.last_error = Some(Failure { detail: None, ..fl.clone() });
                    if !transient {
                        a.consecutive_failures += 1;
                    }
                });
                self.save_state();
                self.emit_apps();
                // Tell the user once per kind of problem, not on every retry.
                let repeat = rec.last_error.as_ref().is_some_and(|e| e.code == fl.code);
                if background && !repeat && !matches!(fl.code.as_str(), "not_on_device" | "device_not_found" | "needs_2fa") {
                    self.notify(&format!("Couldn't refresh {}", rec.name), &fl.hint.clone().unwrap_or(fl.message.clone()));
                }
                Err(fl)
            }
        }
    }

    pub(crate) fn mutate_app(&self, id: &str, m: impl FnOnce(&mut AppRecord)) {
        let mut st = self.state.lock().unwrap();
        if let Some(a) = st.app_mut(id) {
            m(a);
        }
    }

    pub fn update_app(&self, id: &str, auto_refresh: Option<bool>) -> Result<Value, Failure> {
        let mut found = false;
        self.mutate_app(id, |a| {
            found = true;
            if let Some(v) = auto_refresh {
                a.options.auto_refresh = v;
            }
        });
        if !found {
            return Err(f("not_found", "Unknown app."));
        }
        self.persist()?;
        self.emit_apps();
        Ok(Value::Null)
    }

    pub async fn remove_app(&self, id: &str, uninstall: bool) -> Result<Value, Failure> {
        let rec = self.state.lock().unwrap().app(id).cloned().ok_or_else(|| f("not_found", "Unknown app."))?;
        // Block new jobs for this app first, then check none is running, so a
        // refresh can't start while we uninstall (and put the app back).
        {
            let jobs = self.jobs.lock().unwrap();
            let mut removing = self.removing.lock().unwrap();
            if !removing.insert(id.to_string()) {
                return Err(f("busy", "This app is already being removed."));
            }
            if jobs.iter().any(|j| j.app_id.as_deref() == Some(id) && matches!(j.status, JobStatus::Queued | JobStatus::Running)) {
                removing.remove(id);
                return Err(f("busy", "This app is being refreshed right now.")
                    .with_hint("Wait for the job to finish (or cancel it in Activity), then remove it."));
            }
        }
        let r = self.remove_app_inner(id, &rec, uninstall).await;
        self.removing.lock().unwrap().remove(id);
        r
    }

    async fn remove_app_inner(&self, id: &str, rec: &AppRecord, uninstall: bool) -> Result<Value, Failure> {
        if uninstall {
            let res = tokio::time::timeout(Duration::from_secs(90), async {
                let mut c = self.connect(&rec.device_udid).await?;
                if let Err(e) = c.uninstall(&rec.bundle_id).await {
                    let fl = errors::explain(&e);
                    // Already gone is fine.
                    if !fl.detail.as_deref().unwrap_or("").contains("not installed") {
                        return Err(fl);
                    }
                }
                Ok(())
            })
            .await;
            match res {
                Ok(r) => r?,
                Err(_) => return Err(f("timeout", "The device didn't answer in time, so the app wasn't removed.").with_hint(crate::checklist::NOT_CONNECTED_HINT)),
            }
            info!("Uninstalled {}", rec.bundle_id);
        }
        self.state.lock().unwrap().apps.retain(|a| a.id != id);
        self.persist()?;
        if rec.source_path.starts_with(paths::library_dir()) {
            // A library copy can be a whole .app folder: off the async workers.
            let (src, inject) = (rec.source_path.clone(), paths::library_dir().join(format!("{id}-inject")));
            let _ = tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_file(&src);
                let _ = std::fs::remove_dir_all(&src);
                let _ = std::fs::remove_dir_all(&inject);
            })
            .await;
        }
        self.emit_apps();
        Ok(Value::Null)
    }

    // ------------------------------------------------------------------
    // Devices
    // ------------------------------------------------------------------

    pub async fn device_attached(self: &Arc<Self>, dev: AttachedDevice) {
        let (skip_probe, upgraded_to_usb) = {
            let mut reg = self.device_registry.lock().unwrap();
            reg.mux.insert(dev.device_id, (dev.udid.clone(), dev.connection.clone()));
            let existing = reg.devices.get_mut(&dev.udid);
            match existing {
                // Already known & healthy over USB: a concurrent Wi-Fi attach doesn't need re-probing.
                Some(d) if d.paired && d.connection == "usb" && dev.connection == "wifi" => (true, false),
                // Already known & healthy over Wi-Fi and USB was plugged in: upgrade connection immediately.
                Some(d) if d.paired && d.connection == "wifi" && dev.connection == "usb" => {
                    d.connection = "usb".into();
                    d.direct = false;
                    reg.direct.remove(&dev.udid);
                    (true, true)
                }
                _ => (false, false),
            }
        };
        if upgraded_to_usb {
            info!("Device switched to USB: {}", dev.udid);
            self.emit(Event::Devices { devices: self.devices() });
            self.trigger_check();
        }
        if skip_probe {
            return;
        }
        // Brief settle pause (pairing/lockdown can lag the attach event slightly) without
        // wasting short Wi-Fi wake windows.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let info = device::describe(&dev).await;
        let paired = info.paired;
        let inserted = {
            let mut reg = self.device_registry.lock().unwrap();
            if !reg.mux.contains_key(&dev.device_id) {
                return;
            }
            let effective = reg.effective_connection(&dev.udid).unwrap_or_else(|| dev.connection.clone());
            if dev.connection == "wifi"
                && effective == "usb"
                && reg.devices.get(&dev.udid).is_some_and(|d| d.paired && d.connection == "usb")
            {
                return;
            }
            let mut info = info;
            info.connection = effective;
            info!("Device connected: {} ({}, {}{})", info.name, info.udid, info.connection, if info.paired { "" } else { ", needs attention" });
            reg.last_probe.insert(info.udid.clone(), Instant::now());
            reg.devices.insert(info.udid.clone(), info);
            true
        };
        if inserted {
            self.emit(Event::Devices { devices: self.devices() });
            self.remember_devices();
            if paired {
                // Wake the scheduler immediately so short Wi-Fi windows aren't lost waiting on
                // a 60s installation_proxy sync; run sync_on_device concurrently in the background.
                self.trigger_check();
                let eng = self.clone();
                let udid = dev.udid.clone();
                tokio::spawn(async move { eng.sync_on_device(&udid).await });
            }
        }
    }

    pub fn device_detached(&self, mux_id: u32) {
        let changed = {
            let mut reg = self.device_registry.lock().unwrap();
            let Some((udid, _)) = reg.mux.remove(&mux_id) else { return };
            let remaining = reg.effective_connection(&udid);
            match remaining {
                Some(conn) => {
                    if let Some(d) = reg.devices.get_mut(&udid) {
                        if d.connection != conn {
                            d.connection = conn;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                None if reg.core.contains(&udid) || reg.direct.contains_key(&udid) => match reg.devices.get_mut(&udid) {
                    Some(d) if d.connection != "wifi" => {
                        d.connection = "wifi".into();
                        true
                    }
                    _ => false,
                },
                None => {
                    reg.last_probe.remove(&udid);
                    if let Some(d) = reg.devices.remove(&udid) {
                        info!("Device disconnected: {} ({})", d.name, d.udid);
                        true
                    } else {
                        false
                    }
                }
            }
        };
        if changed {
            self.emit(Event::Devices { devices: self.devices() });
        }
    }

    pub async fn refresh_devices(self: &Arc<Self>) -> Result<Vec<DeviceInfo>, Failure> {
        self.reconcile_devices(true, Search::User).await
    }

    /// Reconcile cached device state against live `usbmuxd` `ListDevices`.
    ///
    /// When `force_describe` is false, this is a sub-millisecond local socket check when
    /// nothing changed, and only probes newly-seen devices or previously locked/problem
    /// devices (at most once per 25s) concurrently.
    ///
    /// `search` says how hard to look for a known device that neither usbmuxd
    /// nor CoreDevice lists (see [`crate::reach`]).
    pub async fn reconcile_devices(self: &Arc<Self>, force_describe: bool, search: Search<'_>) -> Result<Vec<DeviceInfo>, Failure> {
        let _guard = self.reconcile_lock.lock().await;
        // CoreDevice first: `devicectl list` takes seconds, usbmuxd ~1 ms. A
        // usbmuxd snapshot taken before a slow devicectl call would overwrite
        // devices that attached in the meantime (the registry is replaced
        // with this snapshot below), so take it right before using it.
        let core_list = loadside_core::coredevice::list().await;
        // Same reason: this can take seconds too, but only runs for devices
        // the other two routes don't list.
        let direct = self.find_directly(&core_list, force_describe, search).await;
        let mux_res = device::list_all().await;
        let all = match mux_res {
            Ok(a) => a,
            Err(e) if !core_list.is_empty() || !direct.is_empty() => {
                debug!("usbmuxd listing failed ({e:#}); using the other routes only");
                Vec::new()
            }
            Err(e) => return Err(errors::explain(&e)),
        };
        let best = device::prefer_best_connections(all.clone());
        let mux_udids: HashSet<String> = best.iter().map(|d| d.udid.clone()).collect();
        // Network-paired devices macOS only exposes through CoreDevice.
        let core_only: Vec<DeviceInfo> = core_list.into_iter().filter(|d| !mux_udids.contains(&d.udid)).collect();
        // `find_directly` already left out what CoreDevice lists.
        let direct: Vec<_> = direct.into_iter().filter(|(d, _)| !mux_udids.contains(&d.udid)).collect();

        let mut newly_wireless: Vec<String> = Vec::new();
        let (to_probe, mut list_changed) = {
            let mut reg = self.device_registry.lock().unwrap();
            let mut new_mux = HashMap::with_capacity(all.len());
            for d in &all {
                new_mux.insert(d.device_id, (d.udid.clone(), d.connection.clone()));
            }
            reg.mux = new_mux;

            reg.core = core_only.iter().map(|d| d.udid.clone()).collect();
            reg.direct = direct.iter().map(|(d, addr)| (d.udid.clone(), *addr)).collect();
            let present: HashSet<String> = mux_udids.iter().chain(&reg.core).chain(reg.direct.keys()).cloned().collect();
            reg.missing.retain(|u, _| !present.contains(u));
            let before_len = reg.devices.len();
            reg.devices.retain(|u, d| {
                let keep = present.contains(u);
                if !keep {
                    info!("Device no longer reachable: {} ({})", d.name, d.udid);
                }
                keep
            });
            reg.last_probe.retain(|u, _| present.contains(u));
            let mut changed = reg.devices.len() != before_len;

            for info in core_only.iter().chain(direct.iter().map(|(d, _)| d)) {
                let prev = reg.devices.get(&info.udid);
                if prev != Some(info) {
                    if !prev.is_some_and(|d| d.paired) {
                        let route = if info.direct { "directly (macOS can't discover it on this network)" } else { "via CoreDevice" };
                        info!("Device reachable over Wi-Fi {route}: {} ({})", info.name, info.udid);
                        newly_wireless.push(info.udid.clone());
                    }
                    changed = true;
                    reg.devices.insert(info.udid.clone(), info.clone());
                }
            }

            let mut probe_list = Vec::new();
            let retry_interval = Duration::from_secs(25);
            for d in best {
                let effective = reg.effective_connection(&d.udid).unwrap_or_else(|| d.connection.clone());
                if let Some(existing) = reg.devices.get_mut(&d.udid) {
                    if existing.connection != effective {
                        existing.connection = effective;
                        changed = true;
                    }
                    if existing.direct {
                        existing.direct = false;
                        changed = true;
                    }
                    let needs_retry = (!existing.paired || existing.problem.is_some())
                        && reg.last_probe.get(&d.udid).is_none_or(|t| t.elapsed() >= retry_interval);
                    if force_describe || needs_retry {
                        probe_list.push(d);
                    }
                } else {
                    probe_list.push(d);
                }
            }
            (probe_list, changed)
        };

        let mut newly_usable: Vec<String> = newly_wireless;
        if !to_probe.is_empty() {
            let probed = futures::future::join_all(to_probe.iter().map(|d| async move {
                let info = device::describe(d).await;
                (d.device_id, info)
            }))
            .await;

            let mut reg = self.device_registry.lock().unwrap();
            let now_inst = Instant::now();
            for (device_id, mut info) in probed {
                // Only commit if the device is still listed in mux (avoid resurrecting a
                // device that detached while lockdown probe was in flight).
                let still_present = reg.mux.contains_key(&device_id) || reg.mux.values().any(|(u, _)| *u == info.udid);
                if !still_present {
                    continue;
                }
                if let Some(effective) = reg.effective_connection(&info.udid) {
                    info.connection = effective;
                }
                let prev = reg.devices.get(&info.udid);
                let was_paired = prev.is_some_and(|d| d.paired);
                if prev != Some(&info) {
                    if prev.is_none() || (!was_paired && info.paired) {
                        info!("Device discovered via sync: {} ({}, {})", info.name, info.udid, info.connection);
                    }
                    list_changed = true;
                }
                if !was_paired && info.paired {
                    newly_usable.push(info.udid.clone());
                }
                reg.last_probe.insert(info.udid.clone(), now_inst);
                reg.devices.insert(info.udid.clone(), info);
            }
        }

        let list = self.devices();
        if list_changed || force_describe {
            self.emit(Event::Devices { devices: list.clone() });
            self.remember_devices();
        }
        if !newly_usable.is_empty() {
            self.trigger_check();
            for udid in newly_usable {
                let eng = self.clone();
                tokio::spawn(async move { eng.sync_on_device(&udid).await });
            }
        }
        Ok(list)
    }

    /// Periodically reconcile `usbmuxd` device state (catching missed events, Mac wake
    /// from sleep, and unlocked iPhones) and gently nudge Bonjour discovery when an
    /// auto-refresh app is due but its device isn't listed yet.
    pub async fn device_reconciler(self: Arc<Self>) {
        let mut last_wall = loadside_core::now();
        let mut last_nudge = Instant::now() - Duration::from_secs(3600);
        loop {
            tokio::time::sleep(Duration::from_secs(45)).await;
            let now_wall = loadside_core::now();
            let woke_from_sleep = now_wall - last_wall > 90;
            last_wall = now_wall;

            if woke_from_sleep {
                info!("Mac woke from sleep; reconciling connected devices");
                *self.last_sweep.lock().unwrap() = None;
            }
            if let Err(fl) = self.reconcile_devices(false, Search::Background).await {
                warn!("Periodic device sync failed: {}", fl.message);
            }

            // If an app is due for auto-refresh (or within 24h of expiry) and its device
            // isn't currently connected, run a brief Bonjour browse (at most every 3 min)
            // to nudge an unlocked iPhone on the same Wi-Fi to re-announce to usbmuxd.
            if self.has_missing_due_device() && last_nudge.elapsed() >= Duration::from_secs(180) {
                last_nudge = Instant::now();
                device::nudge_wifi_discovery().await;
                let _ = self.reconcile_devices(false, Search::Background).await;
            }
        }
    }

    pub(crate) fn has_missing_due_device(&self) -> bool {
        let cfg = self.config();
        if !cfg.auto_refresh || self.needs_interactive_login.load(Ordering::SeqCst) {
            return false;
        }
        let now = loadside_core::now();
        let threshold = cfg.refresh_threshold_hours as i64 * 3600;
        let st = self.state.lock().unwrap();
        if st.account.is_none() {
            return false;
        }
        st.apps.iter().any(|a| {
            if !a.options.auto_refresh || a.on_device == Some(false) {
                return false;
            }
            let due = match a.expires_at {
                Some(e) => e - now < threshold,
                None => now - a.last_refreshed_at.unwrap_or(a.installed_at) > 6 * 24 * 3600,
            };
            due && !self.device_usable(&a.device_udid)
        })
    }

    /// Notify once (at most every 12h per app) when an auto-refresh app is within
    /// 24 hours of expiring and its device isn't reachable/unlocked.
    fn check_expiring_reminders(&self) {
        let cfg = self.config();
        if !cfg.auto_refresh || self.needs_interactive_login.load(Ordering::SeqCst) {
            return;
        }
        let now = loadside_core::now();
        let urgent: Vec<(String, String, String, i64)> = {
            let st = self.state.lock().unwrap();
            if st.account.is_none() {
                return;
            }
            st.apps
                .iter()
                .filter(|a| a.options.auto_refresh && a.on_device != Some(false))
                .filter_map(|a| {
                    let exp = a.expires_at?;
                    let left = exp - now;
                    if left > 0 && left <= 24 * 3600 && !self.device_usable(&a.device_udid) {
                        Some((a.id.clone(), a.name.clone(), a.device_name.clone(), left))
                    } else {
                        None
                    }
                })
                .collect()
        };
        if urgent.is_empty() {
            return;
        }
        let mut reminded = self.expiry_reminded.lock().unwrap();
        for (id, name, dev, left) in urgent {
            if reminded.get(&id).is_some_and(|&ts| now - ts < 12 * 3600) {
                continue;
            }
            reminded.insert(id, now);
            let hours = (left / 3600).max(1);
            let dev_label = if dev.is_empty() { "your iPhone" } else { &dev };
            self.notify(
                &format!("{name} expires in ~{hours}h"),
                &format!("Unlock {dev_label} near this Mac (or plug it in) so Loadside can refresh it."),
            );
        }
    }

    /// Record paired devices (and what we learned about them) in the state so
    /// Setup knows a phone that's merely asleep has already been set up.
    pub(crate) fn remember_devices(&self) {
        let now = loadside_core::now();
        let seen: Vec<DeviceInfo> = self.devices().into_iter().filter(|d| d.paired && d.problem.is_none()).collect();
        if seen.is_empty() {
            return;
        }
        let mut changed = false;
        {
            let mut st = self.state.lock().unwrap();
            for d in seen {
                let wifi_sync = if d.connection == "wifi" { Some(true) } else { d.wifi_sync };
                let k = match st.known_devices.iter_mut().position(|k| k.udid == d.udid) {
                    Some(i) => &mut st.known_devices[i],
                    None => {
                        st.known_devices.push(loadside_core::state::KnownDevice { udid: d.udid.clone(), ..Default::default() });
                        changed = true;
                        st.known_devices.last_mut().unwrap()
                    }
                };
                let before = k.clone();
                k.name = d.name.clone();
                k.model = d.model.clone().or(k.model.take());
                k.ios_version = d.ios_version.clone().or(k.ios_version.take());
                k.developer_mode = d.developer_mode.or(k.developer_mode);
                k.wifi_sync = wifi_sync.or(k.wifi_sync);
                // Don't rewrite state.json on every attach just for the time.
                if now - k.last_seen > 3600 {
                    k.last_seen = now;
                }
                changed |= *k != before;
            }
        }
        if changed {
            self.save_state();
        }
    }

    /// Update `on_device` for our records on this device.
    pub(crate) async fn sync_on_device(&self, udid: &str) {
        let started = loadside_core::now();
        let ids: Vec<String> = self.state.lock().unwrap().apps.iter().filter(|a| a.device_udid == udid).map(|a| a.bundle_id.clone()).collect();
        if ids.is_empty() {
            return;
        }
        let queried = ids.clone();
        let Ok(Some(set)) = tokio::time::timeout(Duration::from_secs(60), async {
            let mut c = self.connect(udid).await.ok()?;
            c.installed(ids).await.ok()
        })
        .await
        else {
            return;
        };
        let mut changed = false;
        {
            let mut st = self.state.lock().unwrap();
            // Only records we asked about, and not ones an install or refresh
            // touched while the query ran (the answer may predate them).
            let busy: Vec<String> = st.apps.iter().filter(|a| self.job_active_for_app(&a.id)).map(|a| a.id.clone()).collect();
            for a in st.apps.iter_mut().filter(|a| {
                a.device_udid == udid
                    && queried.contains(&a.bundle_id)
                    && a.last_refreshed_at.unwrap_or(a.installed_at) < started
                    && !busy.contains(&a.id)
            }) {
                let now_on = Some(set.contains(&a.bundle_id));
                if a.on_device != now_on {
                    a.on_device = now_on;
                    changed = true;
                }
            }
        }
        if changed {
            self.save_state();
            self.emit_apps();
        }
    }

    // ------------------------------------------------------------------
    // Auto refresh
    // ------------------------------------------------------------------

    pub(crate) fn set_devices(&self, upd: impl FnOnce(&mut BTreeMap<String, DeviceInfo>) -> bool) {
        let changed = upd(&mut self.device_registry.lock().unwrap().devices);
        if changed {
            self.emit(Event::Devices { devices: self.devices() });
        }
    }

    pub fn trigger_check(&self) {
        let _ = self.check_tx.send(());
    }

    pub async fn scheduler(self: Arc<Self>, mut rx: mpsc::UnboundedReceiver<()>) {
        loop {
            let cfg = self.config();
            let refresh_interval = cfg.check_interval_minutes as i64 * 60;
            let has_github = self.state.lock().unwrap().apps.iter().any(|a| a.github.is_some());
            let interval = if has_github {
                refresh_interval.min(cfg.release_check_interval_minutes as i64 * 60)
            } else {
                refresh_interval
            };
            let deadline = loadside_core::now() + interval;
            self.next_check_at.store(deadline, Ordering::Relaxed);
            self.emit(Event::Schedule { next_check_at: Some(deadline) });
            // Wait by the wall clock: tokio's timer stops while the Mac sleeps,
            // so one long sleep would run the check hours late after a night
            // asleep. Short ticks catch up within a minute of waking.
            let until_deadline = async {
                while loadside_core::now() < deadline {
                    let left = (deadline - loadside_core::now()).clamp(1, 60) as u64;
                    tokio::time::sleep(Duration::from_secs(left)).await;
                }
            };
            tokio::select! {
                _ = until_deadline => {}
                Some(_) = rx.recv() => {
                    // Brief debounce for bursts (several attach events at once), kept short
                    // so we don't miss brief Wi-Fi wake windows.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    while rx.try_recv().is_ok() {}
                }
            }
            // Reconcile against live usbmuxd before evaluating due refreshes/updates.
            let _ = self.reconcile_devices(false, Search::Background).await;
            // Queue urgent expiry refreshes & ready immediate updates FIRST so GitHub
            // network I/O can never stall an expiring app's refresh.
            self.check_refreshes();
            self.check_expiring_reminders();
            // Run due GitHub release checks in the background (if new immediate updates
            // are discovered, check_updates triggers check_refreshes itself).
            let eng = self.clone();
            tokio::spawn(async move {
                eng.check_updates_due().await;
            });
            // A daemon can run for months: keep hand-off folders tidy too
            // (on the blocking pool: it can delete whole unpacked apps).
            let eng = self.clone();
            tokio::task::spawn_blocking(move || eng.sweep_staging(Duration::from_secs(3 * 24 * 3600)));
        }
    }

    pub fn due_apps(&self) -> Vec<String> {
        let cfg = self.config();
        if !cfg.auto_refresh {
            return vec![];
        }
        let now = loadside_core::now();
        let threshold = cfg.refresh_threshold_hours as i64 * 3600;
        // Waiting for the user to sign in again: queuing jobs would just fail.
        // Background work never prompts, so an open window doesn't help here.
        if self.needs_interactive_login.load(Ordering::SeqCst) {
            return vec![];
        }
        let st = self.state.lock().unwrap();
        if st.account.is_none() {
            return vec![];
        }
        st.apps
            .iter()
            .filter(|a| a.options.auto_refresh && a.on_device != Some(false))
            .filter(|a| match a.expires_at {
                Some(e) => e - now < threshold,
                // Unknown expiry: assume the free-account 7 days and refresh
                // a day early, instead of every 30 minutes.
                None => now - a.last_refreshed_at.unwrap_or(a.installed_at) > 6 * 24 * 3600,
            })
            .filter(|a| {
                // Backoff after failures: 30m, 1h, 2h, 4h ... capped at 12h.
                // Transient misses (device away, locked, Wi-Fi timeout, sign-in needed)
                // don't count as failures and only wait a few minutes.
                let Some(last) = a.last_attempt_at else { return true };
                let backoff = match a.consecutive_failures {
                    0 => 300,
                    n => (1800i64 << (n - 1).min(5)).min(12 * 3600),
                };
                now - last > backoff
            })
            .filter(|a| self.device_usable(&a.device_udid))
            .filter(|a| !self.job_active_for_app(&a.id))
            .map(|a| a.id.clone())
            .collect()
    }

    pub(crate) fn check_refreshes(&self) {
        for id in self.due_updates() {
            match self.enqueue(JobSpec::Update { app_id: id.clone() }, true) {
                Ok(j) => info!("Auto-update queued for app {id} (job {j})"),
                Err(e) => warn!("Couldn't queue auto-update for {id}: {}", e.message),
            }
        }
        for id in self.due_apps() {
            match self.enqueue(JobSpec::Refresh { app_id: id.clone(), reinstall: false, skip_update: false }, true) {
                Ok(j) => info!("Auto-refresh queued for app {id} (job {j})"),
                Err(e) => warn!("Couldn't queue auto-refresh for {id}: {}", e.message),
            }
        }
    }

    pub async fn refresh_all(self: &Arc<Self>) -> Vec<String> {
        let missing_any = {
            let st = self.state.lock().unwrap();
            st.apps
                .iter()
                .any(|a| a.on_device != Some(false) && !self.device_connected(&a.device_udid))
        };
        if missing_any {
            let _ = self.reconcile_devices(false, Search::User).await;
        }
        // Apps deleted from their device stay deleted: only Reinstall brings one back.
        let ids: Vec<String> = self
            .state
            .lock()
            .unwrap()
            .apps
            .iter()
            .filter(|a| a.on_device != Some(false) && self.device_connected(&a.device_udid))
            .map(|a| a.id.clone())
            .collect();
        ids.into_iter().filter_map(|id| self.enqueue(JobSpec::Refresh { app_id: id, reinstall: false, skip_update: false }, false).ok()).collect()
    }

    pub fn set_config(self: &Arc<Self>, patch: Value) -> Result<Value, Failure> {
        if let Some(url) = patch.get("anisette_url").and_then(Value::as_str) {
            let url = url.trim().trim_end_matches('/');
            if !loadside_core::config::anisette_url_ok(url) {
                return Err(f("bad_request", "The anisette server must use https:// (plain http only for localhost)."));
            }
        }
        // Merge, save and publish under one lock so concurrent patches don't
        // overwrite each other.
        let (old, new) = {
            let mut cfg = self.config.lock().unwrap();
            let mut cur = serde_json::to_value(&*cfg).unwrap_or(Value::Null);
            if let (Value::Object(c), Value::Object(p)) = (&mut cur, patch) {
                for (k, v) in p {
                    c.insert(k, v);
                }
            }
            let new: Config = serde_json::from_value(cur).map_err(|e| f("bad_request", &format!("Invalid settings: {e}")))?;
            let new = new.sanitized();
            new.save().map_err(|e| errors::explain(&e))?;
            let old = std::mem::replace(&mut *cfg, new.clone());
            (old, new)
        };
        if old.anisette_url != new.anisette_url || old.modern_client_identity != new.modern_client_identity {
            // The live session was made with the old machine identity.
            info!("Sign-in identity changed; the next Apple request signs in again");
            let engine = self.clone();
            tokio::spawn(async move { engine.invalidate_session().await });
        }
        self.emit(Event::Config { config: new.clone() });
        self.trigger_check();
        Ok(json!(new))
    }
}
