//! prepare → register device → sign → (export) → install.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use futures::future::BoxFuture;
use isideload::{
    dev::developer_session::DevicesApi,
    sideload::{
        SideloaderBuilder, TeamSelection,
        builder::{ExactBundleIds, ExtensionsBehavior, ExtensionsBehaviorSelection, MaxCertsBehavior},
    },
    util::callbacks::{ExtensionsBehaviorCallbackBox, MaxCertsCallbackBox},
};
use tracing::{info, warn};

use crate::{
    account::{self, CertSummary, Session},
    config::Config,
    device,
    errors::RcExt,
    ipa, paths, profile,
    protocol::Failure,
    state::{AppIdUse, AppRecord, ExtensionsMode, InstallOptions},
};

/// (stage, fraction 0..=1)
pub type Progress = Arc<dyn Fn(&str, f32) + Send + Sync>;

/// Decides which certificates to revoke when the account is at its limit.
/// Returning None aborts.
pub type CertChooser = Arc<dyn Fn(Vec<CertSummary>) -> BoxFuture<'static, Option<Vec<String>>> + Send + Sync>;

/// Opens a connection to the target device (USB or Wi-Fi sync).
pub type Connector = Arc<dyn Fn() -> BoxFuture<'static, Result<device::Conn>> + Send + Sync>;

/// The device an app is signed for / installed on.
#[derive(Clone)]
pub struct Target {
    pub udid: String,
    pub name: String,
    pub connect: Connector,
}

pub struct Request<'a> {
    pub source: &'a Path,
    pub options: &'a InstallOptions,
    pub device: Option<&'a Target>,
    pub export_to: Option<&'a Path>,
    pub install: bool,
    /// For refreshes: the bundle ID the installed app has. Signing must
    /// produce exactly this, or we'd install a second copy instead.
    pub expect_bundle_id: Option<&'a str>,
    /// Unattended (scheduled) run: failures say Loadside will retry.
    pub background: bool,
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub name: String,
    pub version: Option<String>,
    pub original_bundle_id: String,
    pub bundle_id: String,
    pub expires_at: Option<i64>,
    pub device_udid: Option<String>,
    pub device_name: Option<String>,
    pub exported: Option<PathBuf>,
    pub warnings: Vec<String>,
    /// The account and team that actually signed it.
    pub email: String,
    pub team_id: String,
    /// The App IDs it's signed with (app first, then extensions).
    pub app_ids: Vec<AppIdUse>,
    /// The ones this run had to register (each took a free-account slot).
    pub new_app_ids: Vec<String>,
    /// The account's App ID list after signing, for the budget view.
    pub app_id_list: Option<account::AppIdList>,
}

/// What signing will cost in App IDs, checked before anything is registered.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct AppIdPlan {
    /// Every App ID the signer needs (app first, then extensions).
    pub needed: Vec<String>,
    /// The ones the team already has: reused, free.
    pub reused: Vec<String>,
    /// The ones it will register, each taking a slot.
    pub new: Vec<String>,
    pub available: Option<i64>,
    pub max: Option<u64>,
    /// When the next slot frees up (earliest expiry on the account).
    pub next_free_at: Option<i64>,
    /// Not exact mode, but the team has App IDs for the app's own bundle IDs
    /// (registered by Xcode, say): `--exact-bundle-id` would reuse these.
    pub exact_would_reuse: Vec<String>,
    /// How many new App IDs `--exact-bundle-id` would need instead.
    pub exact_would_need: Option<usize>,
}

impl AppIdPlan {
    pub fn fits(&self) -> bool {
        self.available.is_none_or(|a| self.new.len() as i64 <= a.max(0))
    }

    /// Not exact mode, but the (free) account already has every one of the
    /// app's own App IDs, so signing with those registers nothing.
    pub fn prefers_exact(&self) -> bool {
        self.available.is_some() && self.exact_would_need == Some(0)
    }

    /// One line for the job log / CLI.
    pub fn summary(&self) -> String {
        let avail = match (self.available, self.max) {
            (Some(a), Some(m)) => format!("{a} of {m} available"),
            (Some(a), None) => format!("{a} available"),
            _ => "availability unknown".into(),
        };
        if self.new.is_empty() {
            format!("App IDs: reuses {} already on the account, needs 0 new ({avail})", self.needed.len())
        } else {
            format!(
                "App IDs: needs {} new ({}){} ({avail})",
                self.new.len(),
                self.new.join(", "),
                if self.reused.is_empty() { String::new() } else { format!(", reuses {}", self.reused.len()) }
            )
        }
    }

    /// The failure for a plan that doesn't fit, with what to do instead.
    pub fn failure(&self, refresh: bool, background: bool) -> Failure {
        let n = self.new.len();
        let avail = self.available.unwrap_or(0).max(0);
        let what = if refresh { "This refresh" } else { "This install" };
        let msg = format!(
            "{what} needs {n} new App ID{} ({}), but the account has {avail} free.",
            if n == 1 { "" } else { "s" },
            self.new.join(", ")
        );
        let mut hint: Vec<String> = Vec::new();
        if refresh {
            hint.push("Its App IDs expired (Apple deletes them 7 days after they were created), so they have to be registered again.".into());
        }
        if let Some(t) = self.next_free_at {
            hint.push(format!("The next App ID frees up at {}.", crate::fmt_local(t)));
        }
        if !refresh && !self.exact_would_reuse.is_empty() {
            if let Some(k) = self.exact_would_need.filter(|k| (*k as i64) <= avail) {
                hint.push(format!(
                    "Your team already has App IDs for the app's own bundle IDs ({}). Install with --exact-bundle-id to reuse them ({k} new needed); that replaces a copy from Xcode, but is a separate app from one Loadside installed with the team ID added.",
                    self.exact_would_reuse.join(", ")
                ));
            }
        }
        // Stripping extensions leaves just the app's own App ID to find.
        let app_only = usize::from(self.new.first() == self.needed.first());
        // `refresh` has no such option: it signs the app as it was installed.
        if !refresh && self.needed.len() > 1 && (app_only as i64) <= avail {
            hint.push(format!(
                "Leaving extensions out (--extensions strip) needs {}.",
                if app_only == 0 { "no new App IDs" } else { "only 1 new App ID" }
            ));
        }
        if refresh && background {
            hint.push("Loadside retries on its own; it works again once enough App IDs have expired.".into());
        }
        Failure::new("app_id_limit", msg).with_hint(hint.join(" "))
    }
}

/// Why an install that didn't say keeps the app's own bundle IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepReason {
    /// Loadside already signs this app that way.
    Tracked,
    /// The account already has all of its App IDs.
    Registered,
}

impl KeepReason {
    /// What the job tells the user.
    pub fn note(self) -> &'static str {
        match self {
            KeepReason::Tracked => "Kept the app's own bundle ID, because that's how Loadside already signs this app. It updates a copy on the device in place and keeps its data.",
            KeepReason::Registered => "Kept the app's own bundle ID, because its App IDs are already on your account. It replaces a copy installed by Xcode and keeps that copy's data.",
        }
    }

    /// Whether `fl` means this app can't keep its own IDs (AltStore and the
    /// like), so an automatic choice should add the team ID instead. Both
    /// are reported before anything is registered. A tracked app never
    /// switches: that'd be a second copy.
    pub fn falls_back(self, fl: &Failure) -> bool {
        self == KeepReason::Registered && matches!(fl.code.as_str(), "exact_bundle_id_unsupported" | "invalid_app_group")
    }
}

/// How an app Loadside already tracks was signed: installing it again must
/// keep that bundle ID, or it'd be a second copy without the app's data.
/// `udid` None (no device picked yet) looks at every device.
pub fn tracked_exact(apps: &[AppRecord], original_bundle_id: &str, team_id: &str, udid: Option<&str>) -> Option<bool> {
    apps.iter()
        .filter(|a| a.original_bundle_id == original_bundle_id && a.options.bundle_id.as_deref().is_none_or(|b| b.trim().is_empty()))
        .filter(|a| udid.is_none_or(|u| a.device_udid == u))
        .filter(|a| a.options.exact_bundle_id || a.team_id == team_id)
        .max_by_key(|a| a.last_refreshed_at.unwrap_or(a.installed_at))
        .map(|a| a.options.exact_bundle_id)
}

/// Compare what signing needs with what the account has.
pub fn plan_app_ids(info: &ipa::IpaInfo, opts: &InstallOptions, team_id: &str, list: &account::AppIdList, now: i64) -> AppIdPlan {
    let have = |id: &str| list.app_ids.iter().any(|a| a.identifier == id);
    let needed = ipa::signed_bundle_ids(info, opts, team_id);
    let (reused, new): (Vec<String>, Vec<String>) = needed.iter().cloned().partition(|id| have(id));
    let (exact_would_reuse, exact_would_need) = if opts.exact_bundle_id {
        (Vec::new(), None)
    } else {
        let exact = InstallOptions { exact_bundle_id: true, ..opts.clone() };
        let ids = ipa::signed_bundle_ids(info, &exact, team_id);
        let reuse: Vec<String> = ids.iter().filter(|id| have(id)).cloned().collect();
        let need = ids.len() - reuse.len();
        (reuse, Some(need))
    };
    AppIdPlan {
        needed,
        reused,
        new,
        available: list.available_quantity,
        max: list.max_quantity,
        next_free_at: list.app_ids.iter().filter_map(|a| a.expires_at).filter(|e| *e > now).min(),
        exact_would_reuse,
        exact_would_need,
    }
}

/// Removes the scratch directory however we leave.
struct WorkDir(PathBuf);
impl Drop for WorkDir {
    fn drop(&mut self) {
        // An unpacked app can be tens of thousands of files: delete it on the
        // blocking pool instead of stalling an async worker thread.
        let dir = std::mem::take(&mut self.0);
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn_blocking(move || {
                    let _ = std::fs::remove_dir_all(&dir);
                });
            }
            Err(_) => {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }
}

pub async fn run(
    session: &mut Session,
    config: &Config,
    req: Request<'_>,
    progress: Progress,
    certs: Option<CertChooser>,
) -> Result<Outcome> {
    let src_path = req.source.to_path_buf();
    let original = tokio::task::spawn_blocking(move || ipa::inspect(&src_path)).await??;
    let work = WorkDir(paths::work_dir().join(uuid::Uuid::new_v4().to_string()));
    std::fs::create_dir_all(&work.0)?;

    progress("Preparing app", 0.02);
    let (src, w, opts) = (req.source.to_path_buf(), work.0.clone(), req.options.clone());
    let prepared = tokio::task::spawn_blocking(move || ipa::prepare(&src, &w, &opts)).await??;
    let mut warnings = prepared.warnings.clone();
    for w in &warnings {
        tracing::warn!("{w}");
    }

    // Preflight: what this costs in App IDs, before anything is registered.
    progress("Checking App IDs", 0.05);
    let list = account::list_app_ids(session).await.context("listing the account's App IDs")?;
    let plan = plan_app_ids(&prepared.info, req.options, &session.team.team_id, &list, crate::now());
    info!("{}", plan.summary());
    progress(&plan.summary(), 0.06);
    if !plan.fits() {
        return Err(plan.failure(req.expect_bundle_id.is_some(), req.background).into());
    }
    if req.options.exact_bundle_id {
        info!(
            "Exact bundle IDs: signing as {}{}",
            plan.needed.join(", "),
            if prepared.app_groups.is_empty() { String::new() } else { format!(" with app group(s) {}", prepared.app_groups.join(", ")) }
        );
    }

    // Device registration (needed so the profile includes this device).
    if let Some(t) = req.device {
        progress("Registering device", 0.08);
        let team = session.team.clone();
        session.dev.ensure_device_registered(&team, &t.name, &t.udid, None).await.rc()?;
    }
    let device_udid = req.device.map(|t| t.udid.as_str());

    progress("Preparing certificate & App IDs", 0.12);
    let max_certs: MaxCertsBehavior<MaxCertsCallbackBox> = match certs {
        None => MaxCertsBehavior::Error,
        Some(chooser) => {
            let machine = config.machine_name.clone();
            MaxCertsBehavior::Prompt(Box::new(move |list| {
                let chooser = chooser.clone();
                let summaries = account::summarize_certs(&list, &machine);
                Box::pin(async move { Ok(chooser(summaries).await) })
            }))
        }
    };
    let ext = match req.options.extensions {
        ExtensionsMode::ReuseMain => ExtensionsBehavior::ReuseMain,
        _ => ExtensionsBehavior::RegisterAll,
    };
    let mut sideloader = SideloaderBuilder::<MaxCertsCallbackBox, ExtensionsBehaviorCallbackBox>::new(
        session.dev.clone(),
        session.email.clone(),
    )
    .team_selection(TeamSelection::First)
    .storage(Box::new(account::storage()))
    .machine_name(config.machine_name.clone())
    .max_certs_behavior(max_certs)
    .extensions_behavior(ExtensionsBehaviorSelection::Fixed(ext))
    .delete_app_after_install(false)
    .exact_bundle_ids(req.options.exact_bundle_id.then(|| ExactBundleIds { app_groups: prepared.app_groups.clone() }))
    .build();

    let p2 = progress.clone();
    let sign_progress = move |f: f32| {
        let p = p2.clone();
        async move { p("Signing", 0.12 + f * 0.48) }
    };
    let (signed, _special) = sideloader
        .sign_app(
            prepared.app_dir.clone(),
            Some(session.team.clone()),
            req.options.increased_memory_limit,
            Some(sign_progress),
            None,
            device_udid,
        )
        .await
        .rc()
        .context("signing failed")?;
    // The sideloader may have refreshed anisette / tokens; keep its session.
    session.dev = sideloader.get_dev_session().clone();

    let signed_path = signed.clone();
    let final_info = tokio::task::spawn_blocking(move || ipa::inspect(&signed_path)).await??;
    if let Some(expected) = req.expect_bundle_id {
        if final_info.bundle_id != expected {
            return Err(crate::protocol::Failure::new(
                "team_mismatch",
                format!("Signing now produces {} instead of {expected}, so this would install a second copy.", final_info.bundle_id),
            )
            .with_hint("This app was installed with a different Apple ID or team. Switch back to it in Account, or remove the app and install it again.")
            .into());
        }
    }
    if final_info.bundle_id != plan.needed[0] {
        return Err(Failure::new(
            "bundle_id_mismatch",
            format!("Signing produced {} instead of {}.", final_info.bundle_id, plan.needed[0]),
        )
        .with_hint("Nothing was installed. Run `loadside logs` and report this.")
        .into());
    }
    let main_profile = profile::parse_file(&signed.join("embedded.mobileprovision")).ok();
    // Exact mode keeps the app's own group names, so the profile must grant
    // every one, or the app and its extensions would silently lose access
    // to their shared data.
    if req.options.exact_bundle_id && !prepared.app_groups.is_empty() {
        let granted = main_profile.as_ref().map(|p| p.app_groups.clone()).unwrap_or_default();
        let missing: Vec<&String> = prepared.app_groups.iter().filter(|g| !granted.contains(g)).collect();
        if !missing.is_empty() {
            return Err(Failure::new(
                "app_group_missing",
                format!(
                    "Apple's profile for {} doesn't include the app group {}.",
                    final_info.bundle_id,
                    missing.iter().map(|g| g.as_str()).collect::<Vec<_>>().join(", ")
                ),
            )
            .with_hint(format!(
                "The profile grants {}. Nothing was installed. Check that the group belongs to this team (build the app once in Xcode with this Apple ID), or install with --suffix-bundle-id.",
                if granted.is_empty() { "no app groups".to_string() } else { granted.join(", ") }
            ))
            .into());
        }
    }
    let expires_at = main_profile.and_then(|p| p.expires_at);

    // The new App IDs' expiry is only known once they exist.
    let list_after = if plan.new.is_empty() {
        Some(list)
    } else {
        match account::list_app_ids(session).await {
            Ok(l) => Some(l),
            Err(e) => {
                warn!("Couldn't list App IDs after signing: {e:#}");
                None
            }
        }
    };
    if !plan.new.is_empty() {
        let left = list_after.as_ref().and_then(|l| l.available_quantity).map(|a| format!(" {a} left.")).unwrap_or_default();
        warnings.push(format!(
            "Registered {} new App ID{} ({}).{left}",
            plan.new.len(),
            if plan.new.len() == 1 { "" } else { "s" },
            plan.new.join(", ")
        ));
    }
    let app_ids: Vec<AppIdUse> = plan
        .needed
        .iter()
        .map(|id| AppIdUse {
            identifier: id.clone(),
            expires_at: list_after.as_ref().and_then(|l| l.app_ids.iter().find(|a| &a.identifier == id)).and_then(|a| a.expires_at),
        })
        .collect();

    let exported = match req.export_to {
        Some(out) => {
            progress("Packaging IPA", 0.62);
            let (s, o) = (signed.clone(), out.to_path_buf());
            tokio::task::spawn_blocking(move || ipa::package(&s, &o)).await??;
            Some(out.to_path_buf())
        }
        None => None,
    };

    if req.install {
        let t = req.device.context("no device selected to install on")?;
        progress("Connecting to device", 0.64);
        let mut conn = (t.connect)().await?;
        let first_route = conn.describe();
        info!("Installing over {first_route}");
        progress("Installing", 0.65);
        let p3 = progress.clone();
        let on_progress = move |pct: u64| {
            let stage = if pct < 70 { "Uploading to device" } else { "Installing" };
            p3(stage, 0.65 + (pct as f32 / 100.0) * 0.35)
        };
        let first = conn.install(&signed, on_progress.clone()).await;
        match first {
            Ok(()) => {}
            // The link dropped (phone locked/slept, Wi-Fi blip, usbmuxd lost
            // it). Installing again is safe (it's an upgrade), so wait for the
            // device to come back on any route (CoreDevice included) and retry
            // once instead of failing the whole job.
            Err(e) if crate::errors::is_connection_drop(&e) => {
                warn!("Lost the connection to {} while installing over {first_route} ({e:#}); waiting for it to come back", t.name);
                progress("Connection dropped, reconnecting", 0.66);
                match reconnect(&t.connect, RECONNECT_WINDOW).await {
                    Some(mut c2) => {
                        let route = c2.describe();
                        info!("Retrying install over {route}");
                        progress("Installing (retry)", 0.66);
                        c2.install(&signed, on_progress).await.with_context(|| {
                            format!("installation failed (the connection over {first_route} dropped mid-install: {e:#}; the retry over {route} failed too)")
                        })?;
                        warnings.push(format!(
                            "The connection to {} dropped during the install over {first_route}; it finished on a retry over {route}.",
                            t.name
                        ));
                    }
                    None => {
                        return Err(e.context(format!(
                            "installation failed: the device disconnected (over {first_route}) and didn't come back within {} s",
                            RECONNECT_WINDOW.as_secs()
                        )));
                    }
                }
            }
            Err(e) => return Err(e.context("installation failed")),
        }
        info!("Installed {} ({})", final_info.name, final_info.bundle_id);
    }

    if original.encrypted == Some(true) {
        warnings.push("The original binary was encrypted.".into());
    }
    progress("Done", 1.0);
    Ok(Outcome {
        name: final_info.name,
        version: final_info.version,
        original_bundle_id: original.bundle_id,
        bundle_id: final_info.bundle_id,
        expires_at,
        device_udid: req.device.map(|t| t.udid.clone()),
        device_name: req.device.map(|t| t.name.clone()),
        exported,
        warnings,
        email: session.email.clone(),
        team_id: session.team.team_id.clone(),
        app_ids,
        new_app_ids: plan.new,
        app_id_list: list_after,
    })
}

/// What an install would do, without signing or registering anything.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Plan {
    pub info: ipa::IpaInfo,
    pub app_ids: AppIdPlan,
    /// Exact mode: the app groups that would be reused as named.
    pub app_groups: Vec<String>,
    pub warnings: Vec<String>,
}

/// Prepare `source` with `options` and check its App ID cost (read-only on
/// the account).
pub async fn plan(session: &mut Session, source: &Path, options: &InstallOptions) -> Result<Plan> {
    let work = WorkDir(paths::work_dir().join(uuid::Uuid::new_v4().to_string()));
    std::fs::create_dir_all(&work.0)?;
    let (src, w, opts) = (source.to_path_buf(), work.0.clone(), options.clone());
    let prepared = tokio::task::spawn_blocking(move || ipa::prepare(&src, &w, &opts)).await??;
    let list = account::list_app_ids(session).await.context("listing the account's App IDs")?;
    let app_ids = plan_app_ids(&prepared.info, options, &session.team.team_id, &list, crate::now());
    Ok(Plan { info: prepared.info, app_ids, app_groups: prepared.app_groups, warnings: prepared.warnings })
}

/// How long to wait for a device that dropped mid-install to come back.
const RECONNECT_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

/// Poll `connect` until it hands back a connection or `window` runs out.
/// The first try waits a moment, so a usbmuxd entry that's about to be
/// removed isn't picked up again.
pub(crate) async fn reconnect(connect: &Connector, window: std::time::Duration) -> Option<device::Conn> {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2).min(window)).await;
        if let Ok(c) = connect().await {
            return Some(c);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
    }
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn fake_connector(fail_times: usize, calls: Arc<AtomicUsize>) -> Connector {
        Arc::new(move || {
            let calls = calls.clone();
            Box::pin(async move {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n < fail_times { anyhow::bail!("not back yet") } else { Ok(device::Conn::CoreDevice("UDID".into())) }
            })
        })
    }

    fn sample_app() -> ipa::IpaInfo {
        ipa::IpaInfo {
            name: "SampleApp".into(),
            bundle_id: "com.example.app".into(),
            version: None,
            build: None,
            minimum_os: None,
            executable: "SampleApp".into(),
            sub_bundles: vec![ipa::SubBundle { name: "Share".into(), bundle_id: "com.example.app.share".into(), kind: "extension".into() }],
            restricts_devices: false,
            encrypted: Some(false),
            size_bytes: 0,
        }
    }

    fn list(ids: &[&str], available: i64) -> account::AppIdList {
        account::AppIdList {
            app_ids: ids
                .iter()
                .enumerate()
                .map(|(n, id)| account::AppIdSummary { app_id_id: n.to_string(), identifier: id.to_string(), name: id.to_string(), expires_at: Some(500 + n as i64) })
                .collect(),
            max_quantity: Some(10),
            available_quantity: Some(available),
        }
    }

    #[test]
    fn preflight_counts_new_app_ids_and_points_at_exact_mode() {
        let l = list(&["com.example.app", "com.example.app.share"], 0);
        // Suffixed: both would be new, and none are free.
        let p = plan_app_ids(&sample_app(), &InstallOptions::default(), "TEAM", &l, 100);
        assert_eq!(p.new, vec!["com.example.app.TEAM", "com.example.app.TEAM.share"]);
        assert!(!p.fits());
        assert_eq!(p.exact_would_reuse.len(), 2);
        assert_eq!(p.exact_would_need, Some(0));
        let f = p.failure(false, false);
        assert_eq!(f.code, "app_id_limit");
        assert!(f.hint.as_deref().unwrap().contains("--exact-bundle-id"));
        assert_eq!(p.next_free_at, Some(500));

        // Exact: reuses both, costs nothing.
        let exact = InstallOptions { exact_bundle_id: true, ..Default::default() };
        let p = plan_app_ids(&sample_app(), &exact, "TEAM", &l, 100);
        assert!(p.new.is_empty() && p.fits());
        assert_eq!(p.reused, vec!["com.example.app", "com.example.app.share"]);

        // A refresh whose App IDs expired: no exact-mode advice (it'd be a second copy).
        let p = plan_app_ids(&sample_app(), &InstallOptions::default(), "TEAM", &list(&["com.example.app"], 1), 100);
        assert_eq!(p.new.len(), 2);
        let f = p.failure(true, true);
        assert!(!f.hint.as_deref().unwrap().contains("--exact-bundle-id"));
        assert!(f.hint.as_deref().unwrap().contains("retries"));
        // One slot would fit the app alone, but `refresh` can't strip extensions.
        assert!(!f.hint.as_deref().unwrap().contains("--extensions"));
        assert!(p.failure(false, false).hint.as_deref().unwrap().contains("--extensions strip"));
    }

    #[test]
    fn only_a_new_app_falls_back_to_the_team_id() {
        let cant = Failure::new("exact_bundle_id_unsupported", "x");
        assert!(KeepReason::Registered.falls_back(&cant));
        assert!(KeepReason::Registered.falls_back(&Failure::new("invalid_app_group", "x")));
        assert!(!KeepReason::Registered.falls_back(&Failure::new("app_id_limit", "x")));
        assert!(!KeepReason::Tracked.falls_back(&cant));
        // A tracked app's App IDs may have expired: don't claim they're there.
        assert!(!KeepReason::Tracked.note().contains("on your account"));
    }

    #[test]
    fn a_tracked_app_keeps_the_bundle_id_it_was_signed_with() {
        let rec = |exact: bool, udid: &str, team: &str, at: i64| AppRecord {
            original_bundle_id: "com.example.app".into(),
            options: InstallOptions { exact_bundle_id: exact, ..Default::default() },
            device_udid: udid.into(),
            team_id: team.into(),
            installed_at: at,
            ..Default::default()
        };
        let pick = |apps: &[AppRecord], udid| tracked_exact(apps, "com.example.app", "TEAM", udid);
        assert_eq!(pick(&[], Some("A")), None);
        assert_eq!(pick(&[rec(false, "A", "TEAM", 1)], Some("A")), Some(false));
        assert_eq!(pick(&[rec(true, "A", "TEAM", 1)], Some("A")), Some(true));
        // Another device's copy doesn't decide, unless no device is picked.
        assert_eq!(pick(&[rec(false, "B", "TEAM", 1)], Some("A")), None);
        assert_eq!(pick(&[rec(false, "B", "TEAM", 1)], None), Some(false));
        // Signed by another team: that copy can't be updated in place anyway.
        assert_eq!(pick(&[rec(false, "A", "OTHER", 1)], Some("A")), None);
        // Both copies: the one used last.
        assert_eq!(pick(&[rec(false, "A", "TEAM", 1), rec(true, "A", "TEAM", 2)], Some("A")), Some(true));
        // A custom bundle ID is a different app.
        let mut custom = rec(false, "A", "TEAM", 1);
        custom.options.bundle_id = Some("com.me.copy".into());
        assert_eq!(pick(&[custom], Some("A")), None);
    }

    #[test]
    fn own_bundle_ids_are_kept_only_when_all_are_registered() {
        let keeps = |ids: &[&str]| plan_app_ids(&sample_app(), &InstallOptions::default(), "TEAM", &list(ids, 5), 100).prefers_exact();
        assert!(keeps(&["com.example.app", "com.example.app.share"]));
        assert!(!keeps(&["com.example.app"]));
        assert!(!keeps(&[]));
        // Paid accounts have no App ID budget to save.
        let mut l = list(&["com.example.app", "com.example.app.share"], 5);
        l.available_quantity = None;
        assert!(!plan_app_ids(&sample_app(), &InstallOptions::default(), "TEAM", &l, 100).prefers_exact());
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_waits_for_the_device_to_come_back() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = reconnect(&fake_connector(3, calls.clone()), Duration::from_secs(30)).await;
        assert!(matches!(c, Some(device::Conn::CoreDevice(ref u)) if u == "UDID"));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_gives_up_after_the_window() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = reconnect(&fake_connector(usize::MAX, calls.clone()), Duration::from_secs(10)).await;
        assert!(c.is_none());
        assert!(calls.load(Ordering::SeqCst) >= 5);
    }
}
