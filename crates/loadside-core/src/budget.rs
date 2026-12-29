//! Free-account App ID budget over time.
//!
//! A free team can hold 10 App IDs, and Apple deletes each one 7 days after
//! it was created. Signing reuses an App ID that still exists, so a refresh
//! inside that window costs nothing. A refresh after it has to register the
//! App ID again, which takes a slot like a new app would. With the default
//! refresh threshold (2 days left) that's every other refresh: each app
//! registers its App IDs (1, plus 1 per extension) about every 10 days.

use serde::{Deserialize, Serialize};

use crate::account::AppIdList;
use crate::state::{AppIdUse, AppRecord};

/// The account's App ID headroom, as last seen.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct AppIdBudget {
    pub available: Option<i64>,
    pub max: Option<u64>,
    /// When the next App ID expires (and frees a slot).
    pub next_free_at: Option<i64>,
    pub checked_at: i64,
}

impl AppIdBudget {
    pub fn from_list(list: &AppIdList, now: i64) -> Self {
        Self {
            available: list.available_quantity,
            max: list.max_quantity,
            next_free_at: list.app_ids.iter().filter_map(|a| a.expires_at).filter(|e| *e > now).min(),
            checked_at: now,
        }
    }
}

/// The App IDs a tracked app's next refresh reuses or has to register again.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Renewal {
    /// Loadside's app record id.
    pub app_id: String,
    pub name: String,
    /// The App IDs it's signed with, as last seen on the account.
    pub app_ids: Vec<AppIdUse>,
    /// When its first App ID expires.
    pub ids_expire_at: Option<i64>,
    /// When the next automatic refresh is due (None: auto-refresh is off or
    /// the app isn't on its device).
    pub next_refresh_at: Option<i64>,
    /// App IDs that will be gone by then, so that refresh registers them
    /// again (without auto-refresh: the ones that already expired).
    pub reregister: Vec<String>,
    /// Some(false): it was deleted from the device, so nothing refreshes it.
    pub on_device: Option<bool>,
}

/// When the next automatic refresh of `a` is due, as `due_apps` decides it.
pub fn next_refresh_at(a: &AppRecord, auto_refresh: bool, threshold_hours: u32, now: i64) -> Option<i64> {
    if !auto_refresh || !a.options.auto_refresh || a.on_device == Some(false) {
        return None;
    }
    let due = match a.expires_at {
        Some(e) => e - threshold_hours as i64 * 3600,
        None => a.last_refreshed_at.unwrap_or(a.installed_at) + 6 * 24 * 3600,
    };
    Some(due.max(now))
}

pub fn renewals(apps: &[AppRecord], auto_refresh: bool, threshold_hours: u32, now: i64) -> Vec<Renewal> {
    apps.iter()
        .filter(|a| !a.app_ids.is_empty())
        .map(|a| {
            let next = next_refresh_at(a, auto_refresh, threshold_hours, now);
            let by = next.unwrap_or(now);
            Renewal {
                app_id: a.id.clone(),
                name: a.name.clone(),
                app_ids: a.app_ids.clone(),
                ids_expire_at: a.app_ids.iter().filter_map(|i| i.expires_at).min(),
                next_refresh_at: next,
                reregister: a
                    .app_ids
                    .iter()
                    .filter(|i| i.expires_at.is_some_and(|e| e <= by))
                    .map(|i| i.identifier.clone())
                    .collect(),
                on_device: a.on_device,
            }
        })
        .collect()
}

/// Which tracked app each App ID on the account belongs to: the record
/// whose own list names it, else the one whose bundle ID it equals or
/// extends (`<bundle id>.<extension>`), longest match first so
/// `com.x.app.beta` isn't taken for an extension of `com.x.app`.
pub fn owner<'a>(apps: &'a [AppRecord], identifier: &str) -> Option<&'a AppRecord> {
    if let Some(a) = apps.iter().find(|a| a.app_ids.iter().any(|i| i.identifier == identifier)) {
        return Some(a);
    }
    apps.iter()
        .filter(|a| !a.bundle_id.is_empty())
        .filter(|a| identifier == a.bundle_id || identifier.strip_prefix(&a.bundle_id).is_some_and(|r| r.starts_with('.')))
        .max_by_key(|a| a.bundle_id.len())
}

/// Bring each record's App IDs up to date with the account's list: known
/// ones get Apple's current expiry (ones no longer listed keep theirs, which
/// has passed), and records that never stored any (older versions) adopt
/// the listed IDs they own. Returns whether anything changed.
pub fn sync_records(apps: &mut [AppRecord], list: &AppIdList) -> bool {
    let snapshot: Vec<AppRecord> = apps.to_vec();
    let mut changed = false;
    for a in apps.iter_mut() {
        let mut ids = a.app_ids.clone();
        if ids.is_empty() {
            ids = list
                .app_ids
                .iter()
                .filter(|l| owner(&snapshot, &l.identifier).is_some_and(|o| o.id == a.id))
                .map(|l| AppIdUse { identifier: l.identifier.clone(), expires_at: l.expires_at })
                .collect();
            // Main App ID first.
            ids.sort_by_key(|i| (i.identifier != a.bundle_id, i.identifier.clone()));
        } else {
            for i in ids.iter_mut() {
                if let Some(l) = list.app_ids.iter().find(|l| l.identifier == i.identifier) {
                    i.expires_at = l.expires_at;
                }
            }
        }
        if ids != a.app_ids {
            a.app_ids = ids;
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::AppIdSummary;

    const DAY: i64 = 24 * 3600;

    fn rec(id: &str, bundle: &str, expires_at: i64) -> AppRecord {
        AppRecord { id: id.into(), name: id.into(), bundle_id: bundle.into(), expires_at: Some(expires_at), ..Default::default() }
    }

    fn summary(identifier: &str, expires_at: i64) -> AppIdSummary {
        AppIdSummary { app_id_id: identifier.into(), identifier: identifier.into(), name: identifier.into(), expires_at: Some(expires_at) }
    }

    #[test]
    fn a_refresh_after_the_app_ids_expire_registers_them_again() {
        let now = 1_000 * DAY;
        let mut apps = vec![rec("alpha", "com.example.alpha.TEAM", now + 5 * DAY), rec("beta", "com.example.beta", now + 7 * DAY)];
        let list = AppIdList {
            app_ids: vec![
                summary("com.example.alpha.TEAM", now + DAY),
                summary("com.example.alpha.TEAM.Widget", now + DAY),
                summary("com.example.beta", now + 6 * DAY),
                summary("com.example.beta.share", now + 6 * DAY),
            ],
            max_quantity: Some(10),
            available_quantity: Some(5),
        };
        assert!(sync_records(&mut apps, &list));
        assert_eq!(apps[0].app_ids.len(), 2);
        assert_eq!(apps[0].app_ids[0].identifier, "com.example.alpha.TEAM");
        assert_eq!(apps[1].app_ids.len(), 2);

        let r = renewals(&apps, true, 72, now);
        // Alpha refreshes in 2 days; its App IDs are gone after 1.
        assert_eq!(r[0].next_refresh_at, Some(now + 2 * DAY));
        assert_eq!(r[0].reregister.len(), 2);
        // Beta refreshes in 4 days and its App IDs last 6: reused.
        assert_eq!(r[1].next_refresh_at, Some(now + 4 * DAY));
        assert!(r[1].reregister.is_empty());
        assert_eq!(r[1].ids_expire_at, Some(now + 6 * DAY));

        // Auto-refresh off: only already expired ones count.
        let r = renewals(&apps, false, 72, now + 2 * DAY);
        assert_eq!(r[0].next_refresh_at, None);
        assert_eq!(r[0].reregister.len(), 2);
    }

    #[test]
    fn longest_bundle_id_wins_and_stored_ids_are_kept() {
        let mut apps = vec![rec("app", "com.x.app", 0), rec("beta", "com.x.app.beta", 0)];
        assert_eq!(owner(&apps, "com.x.app.beta.widget").map(|a| a.id.as_str()), Some("beta"));
        assert_eq!(owner(&apps, "com.x.app.share").map(|a| a.id.as_str()), Some("app"));
        assert!(owner(&apps, "com.x.application").is_none());

        apps[0].app_ids = vec![AppIdUse { identifier: "com.x.app".into(), expires_at: Some(5) }];
        let list = AppIdList { app_ids: vec![summary("com.x.app", 9)], max_quantity: None, available_quantity: None };
        sync_records(&mut apps, &list);
        assert_eq!(apps[0].app_ids, vec![AppIdUse { identifier: "com.x.app".into(), expires_at: Some(9) }]);
        // An ID no longer listed (expired) keeps its last known expiry.
        let empty = AppIdList { app_ids: vec![], max_quantity: None, available_quantity: None };
        assert!(!sync_records(&mut apps, &empty));
        assert_eq!(apps[0].app_ids[0].expires_at, Some(9));
    }
}
