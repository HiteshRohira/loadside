//! When and how hard to look for a known device that neither usbmuxd nor
//! CoreDevice lists, using the direct route in [`loadside_core::direct`].

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use loadside_core::{
    device::{self, DeviceInfo},
    direct::{self, DirectConn, MissingDevice, MissingState, Subnet, Target},
    errors,
    protocol::Failure,
};
use tracing::{debug, info};

use crate::engine::Engine;

pub const DIRECT_NOTE: &str =
    "macOS can't discover it on this network (its Bonjour announcements don't arrive), so Loadside connects to it directly. Installs and refreshes work as usual.";

/// Who wants the device, which decides how much effort finding it is worth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Search<'a> {
    /// The daemon's periodic checks.
    Background,
    /// The user asked what's connected.
    User,
    /// Something needs this device now.
    For(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effort {
    Skip,
    /// One question to the address it had last time.
    LastAddress,
    /// Every address on the local network, that one first.
    Sweep,
}

/// A known device the normal routes don't list.
#[derive(Debug, Clone, Copy)]
struct Wanted<'a> {
    udid: &'a str,
    /// Connected through the direct route so far.
    connected: bool,
    has_last_address: bool,
    /// Loadside keeps an app on it refreshed.
    has_apps: bool,
}

/// `others`: a device was found normally, so the user isn't left with nothing.
/// `sweep_due`: enough time has passed since the last background sweep.
fn effort(w: Wanted, search: Search, others: bool, sweep_due: bool) -> Effort {
    match search {
        Search::For(udid) if udid == w.udid => Effort::Sweep,
        // Being connected is worth keeping (and checking) whoever asks. If its
        // address changed, `find_directly` sweeps for the new one.
        _ if w.connected => Effort::LastAddress,
        Search::For(_) => Effort::Skip,
        // Don't make `loadside devices` slow because an old iPad is away.
        Search::User if others => Effort::Skip,
        Search::User => Effort::Sweep,
        Search::Background if !w.has_apps => Effort::Skip,
        Search::Background if sweep_due => Effort::Sweep,
        Search::Background if w.has_last_address => Effort::LastAddress,
        Search::Background => Effort::Skip,
    }
}

#[derive(Debug, Clone)]
pub struct LastSweep {
    at: Instant,
    subnets: Vec<Subnet>,
}

/// A sweep is a few hundred tiny packets: do it at once on a new network,
/// every 3 minutes while an app is waiting for its device, else every 15.
fn sweep_due(last: Option<&LastSweep>, subnets: &[Subnet], app_waiting: bool) -> bool {
    let every = Duration::from_secs(if app_waiting { 3 * 60 } else { 15 * 60 });
    last.is_none_or(|l| l.subnets != subnets || l.at.elapsed() >= every)
}

/// What a sweep that didn't find the device says about it.
fn not_found_state(subnets: &[Subnet], blocked: bool) -> MissingState {
    if subnets.is_empty() {
        MissingState::NoNetwork
    } else if blocked {
        MissingState::Blocked
    } else if !direct::any_small(subnets) {
        MissingState::NetworkTooLarge
    } else {
        MissingState::NotOnNetwork
    }
}

impl Engine {
    /// Known devices that aren't connected, and why.
    pub(crate) fn missing_devices(&self) -> Vec<MissingDevice> {
        let reg = self.device_registry.lock().unwrap();
        reg.missing.values().filter(|m| !reg.devices.contains_key(&m.udid)).cloned().collect()
    }

    /// Ask for Local Network permission up front if this Mac has a device the
    /// direct route could be needed for.
    pub(crate) async fn prepare_direct_route(self: Arc<Self>) {
        let useful = self.state.lock().unwrap().known_devices.iter().any(|k| k.wifi_sync == Some(true));
        if useful {
            direct::ask_for_permission().await;
        }
    }

    /// A "device isn't connected" error that says what the last search found.
    pub(crate) fn not_reachable(&self, udid: &str, fallback: &str) -> Failure {
        match self.device_registry.lock().unwrap().missing.get(udid) {
            Some(m) => Failure::new("device_not_found", &m.summary).with_hint(&m.hint),
            None => Failure::new("device_not_found", fallback).with_hint(crate::checklist::NOT_CONNECTED_HINT),
        }
    }

    /// Look for known devices that neither usbmuxd nor `core` (CoreDevice's
    /// list) has. Returns the reachable ones with their addresses, and records
    /// why the others aren't. Does nothing when every device was found.
    pub(crate) async fn find_directly(self: &Arc<Self>, core: &[DeviceInfo], force: bool, search: Search<'_>) -> Vec<(DeviceInfo, Ipv4Addr)> {
        let mut listed: HashSet<String> = core.iter().map(|d| d.udid.clone()).collect();
        listed.extend(device::list_raw().await.unwrap_or_default().into_iter().map(|d| d.udid));

        let (known, with_apps) = {
            let st = self.state.lock().unwrap();
            let known: Vec<_> = st
                .known_devices
                .iter()
                // With Wi-Fi sync off it only ever connects over USB.
                .filter(|k| !listed.contains(&k.udid) && k.wifi_sync != Some(false))
                .cloned()
                .collect();
            let with_apps: HashSet<String> =
                st.apps.iter().filter(|a| a.on_device != Some(false)).map(|a| a.device_udid.clone()).collect();
            (known, with_apps)
        };
        if known.is_empty() {
            return Vec::new();
        }
        let connected = self.device_registry.lock().unwrap().direct.clone();
        let subnets = direct::local_subnets();
        let due = sweep_due(self.last_sweep.lock().unwrap().as_ref(), &subnets, self.has_missing_due_device());

        let (mut targets, mut sweep_now) = (Vec::new(), HashSet::new());
        for k in &known {
            let w = Wanted {
                udid: &k.udid,
                connected: connected.contains_key(&k.udid),
                has_last_address: k.last_address.is_some(),
                has_apps: with_apps.contains(&k.udid),
            };
            let effort = effort(w, search, !listed.is_empty(), due);
            if effort == Effort::Skip {
                continue;
            }
            let pairing = match device::pair_record(&k.udid).await {
                Ok(p) => p,
                Err(e) => {
                    debug!("No pair record for {}: {e:#}", k.udid);
                    self.note_missing(MissingDevice::new(&k.udid, &k.name, MissingState::NotPaired, None));
                    continue;
                }
            };
            if effort == Effort::Sweep {
                sweep_now.insert(k.udid.clone());
            }
            targets.push(Target { udid: k.udid.clone(), last_address: k.last_address, pairing });
        }
        if targets.is_empty() {
            return Vec::new();
        }

        let quick: Vec<Target> = targets.iter().filter(|t| !sweep_now.contains(&t.udid)).cloned().collect();
        let mut found = direct::find_at_last_address(&quick, &subnets).await.addresses;
        // A connected device that stopped answering may just have a new address.
        let rest: Vec<Target> = targets
            .iter()
            .filter(|t| sweep_now.contains(&t.udid) || (connected.contains_key(&t.udid) && !found.contains_key(&t.udid)))
            .cloned()
            .collect();
        if !rest.is_empty() {
            let s = direct::sweep(&rest, &subnets).await;
            *self.last_sweep.lock().unwrap() = Some(LastSweep { at: Instant::now(), subnets: subnets.clone() });
            for t in rest.iter().filter(|t| !s.addresses.contains_key(&t.udid)) {
                let name = known.iter().find(|k| k.udid == t.udid).map(|k| k.name.as_str()).unwrap_or_default();
                self.note_missing(MissingDevice::new(&t.udid, name, not_found_state(&subnets, s.blocked), None));
            }
            found.extend(s.addresses);
        }

        let mut out = Vec::new();
        for t in &targets {
            let Some(addr) = found.get(&t.udid).copied() else { continue };
            // Still answering where it was: no need to open a session each time.
            let cached = self.device_registry.lock().unwrap().devices.get(&t.udid).filter(|d| d.direct).cloned();
            if let Some(d) = cached.filter(|_| !force && connected.get(&t.udid) == Some(&addr)) {
                out.push((d, addr));
                continue;
            }
            match direct::identify(addr, &t.udid, &t.pairing).await {
                Ok(d) => {
                    self.remember_address(&t.udid, addr);
                    out.push((d, addr));
                }
                Err(e) => {
                    info!("{} answered on this network, but connecting to it failed: {e:#}", t.udid);
                    let name = known.iter().find(|k| k.udid == t.udid).map(|k| k.name.as_str()).unwrap_or_default();
                    self.note_missing(MissingDevice::new(&t.udid, name, MissingState::Undiscoverable, Some(direct::identify_problem(&e))));
                }
            }
        }
        out
    }

    fn note_missing(&self, m: MissingDevice) {
        self.device_registry.lock().unwrap().missing.insert(m.udid.clone(), m);
    }

    fn remember_address(&self, udid: &str, addr: Ipv4Addr) {
        let changed = {
            let mut st = self.state.lock().unwrap();
            match st.known_devices.iter_mut().find(|k| k.udid == udid) {
                Some(k) if k.last_address != Some(addr) => {
                    k.last_address = Some(addr);
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.save_state();
        }
    }

    /// Open a direct connection to a device the other routes don't have.
    pub(crate) async fn connect_directly(&self, udid: &str) -> Result<DirectConn, Failure> {
        let (addr, last, wifi_disabled) = {
            let st = self.state.lock().unwrap();
            let known = st.known_devices.iter().find(|k| k.udid == udid);
            let wifi_disabled = known.is_some_and(|k| k.wifi_sync == Some(false));
            let last = known.and_then(|k| k.last_address);
            (self.device_registry.lock().unwrap().direct.get(udid).copied(), last, wifi_disabled)
        };
        let gone = || self.not_reachable(udid, "The device isn't reachable right now.");
        if wifi_disabled {
            return Err(gone());
        }
        let pairing = device::pair_record(udid).await.map_err(|_| gone())?;
        let target = [Target { udid: udid.into(), last_address: addr.or(last), pairing: pairing.clone() }];
        let subnets = direct::local_subnets();
        let addr = direct::sweep(&target, &subnets).await.addresses.get(udid).copied().ok_or_else(gone)?;
        DirectConn::open(addr, udid, pairing).await.map_err(|e| {
            debug!("Direct connection to {udid} failed: {e:#}");
            errors::explain(&e.context("connecting to the device directly over Wi-Fi"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: Wanted = Wanted { udid: "PHONE", connected: false, has_last_address: true, has_apps: true };

    #[test]
    fn looks_hardest_when_someone_is_waiting() {
        // Nothing found normally and the user is asking: search the network.
        assert_eq!(effort(W, Search::User, false, false), Effort::Sweep);
        assert_eq!(effort(W, Search::For("PHONE"), true, false), Effort::Sweep);
        // Something was found normally: an absent device must not slow that down.
        assert_eq!(effort(W, Search::User, true, true), Effort::Skip);
        assert_eq!(effort(W, Search::For("IPAD"), false, true), Effort::Skip);
    }

    #[test]
    fn idles_cheaply_in_the_background() {
        assert_eq!(effort(W, Search::Background, false, true), Effort::Sweep);
        assert_eq!(effort(W, Search::Background, false, false), Effort::LastAddress);
        assert_eq!(effort(Wanted { has_last_address: false, ..W }, Search::Background, false, false), Effort::Skip);
        // No app to refresh on it: nothing to gain unattended.
        assert_eq!(effort(Wanted { has_apps: false, ..W }, Search::Background, false, true), Effort::Skip);
    }

    #[test]
    fn keeps_checking_a_directly_connected_device() {
        let w = Wanted { connected: true, has_apps: false, ..W };
        for s in [Search::Background, Search::User, Search::For("IPAD")] {
            assert_eq!(effort(w, s, true, false), Effort::LastAddress, "{s:?}");
        }
    }

    #[test]
    fn sweeps_again_on_a_schedule_or_a_new_network() {
        let ago = |s| Instant::now().checked_sub(Duration::from_secs(s)).unwrap();
        let last = |s| Some(LastSweep { at: ago(s), subnets: vec![] });
        assert!(sweep_due(None, &[], false));
        assert!(!sweep_due(last(60).as_ref(), &[], true));
        assert!(sweep_due(last(200).as_ref(), &[], true));
        assert!(!sweep_due(last(200).as_ref(), &[], false));
        assert!(sweep_due(last(1000).as_ref(), &[], false));
        let subnets = [Subnet::new([192, 168, 50, 7].into(), 24)];
        assert!(sweep_due(last(1).as_ref(), &subnets, false));
    }

    #[test]
    fn says_not_here_only_after_really_looking() {
        let home = [Subnet::new([192, 168, 50, 7].into(), 24)];
        let campus = [Subnet::new([10, 1, 2, 3].into(), 16)];
        assert_eq!(not_found_state(&home, false), MissingState::NotOnNetwork);
        assert_eq!(not_found_state(&home, true), MissingState::Blocked);
        assert_eq!(not_found_state(&campus, false), MissingState::NetworkTooLarge);
        assert_eq!(not_found_state(&[], false), MissingState::NoNetwork);
    }
}
