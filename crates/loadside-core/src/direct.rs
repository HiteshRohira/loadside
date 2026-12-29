//! Direct Wi-Fi route: reach a paired iPhone by its address when macOS can't
//! discover it.
//!
//! usbmuxd and CoreDevice both find iPhones through Bonjour, which needs the
//! phone's multicast packets to reach this Mac. Some networks drop them while
//! ordinary (unicast) traffic still gets through, and then macOS reports a
//! phone that's awake and on the same Wi-Fi as unavailable.
//!
//! So, only for a device this Mac has already paired with:
//! 1. **Find it.** Send the phone's own Bonjour question straight to its last
//!    address, then to each address of this Mac's small private networks.
//!    The answer carries an `authTag` only a device paired with this Mac can
//!    compute, so other people's iPhones on the network are ignored.
//! 2. **Verify it.** Open an initial lockdown session with this Mac's pair
//!    record, accept only the certificate stored when the two were paired, and
//!    compare the UDID.
//! 3. **Use it.** Talk to the normal lockdown services over TLS/TCP via
//!    `idevice`, with the heartbeat iOS expects from a Wi-Fi host (usbmuxd
//!    normally sends it; without it iOS closes every service connection). Note:
//!    `idevice` 0.1.68 does not yet expose a pinned TLS verifier for these
//!    subsequent service connections, so certificate pinning currently applies
//!    to the initial `identify()` check only.
//!
//! Nothing is announced on the network and nothing about the phone except its
//! last address is remembered, so there are no stale records to clean up.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use idevice::{
    Idevice, IdeviceError, IdeviceService, heartbeat::HeartbeatClient, lockdown::LockdownClient, mdns,
    pairing_file::PairingFile, provider::IdeviceProvider,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tracing::debug;

use crate::device::{DeviceInfo, LABEL};

const SERVICE: [&str; 3] = ["_apple-mobdev2", "_tcp", "local"];
const MDNS_PORT: u16 = 5353;
const LOCKDOWN_PORT: u16 = 62078;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IDENTIFY_TIMEOUT: Duration = Duration::from_secs(8);
/// Largest network searched address by address: a /22 (1022 addresses, what
/// some home routers hand out). Bigger ones are offices and campuses.
const MIN_PREFIX: u8 = 22;
/// A phone in Wi-Fi power save can miss the first packets, so ask repeatedly.
const ROUNDS: u32 = 4;
const ROUND_GAP: Duration = Duration::from_millis(900);

// ---------------------------------------------------------------------------
// Why a known device isn't connected
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MissingState {
    /// Nothing on this Mac's network answered as this device: it's elsewhere,
    /// or asleep (a sleeping iPhone doesn't answer anything).
    NotOnNetwork,
    /// It answered here, but macOS can't discover it and connecting failed.
    Undiscoverable,
    /// macOS doesn't let Loadside talk to devices on the local network.
    Blocked,
    /// This Mac has no private Wi-Fi or Ethernet network to look on.
    NoNetwork,
    /// The network is too big to ask every address.
    NetworkTooLarge,
    /// No pair record, so the device can't be recognized without a cable.
    NotPaired,
}

/// A device this Mac knows that isn't connected, and what Loadside found out.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MissingDevice {
    pub udid: String,
    pub name: String,
    pub state: MissingState,
    /// What's going on, as one sentence.
    pub summary: String,
    /// What to do about it.
    pub hint: String,
    pub checked_at: i64,
}

impl MissingDevice {
    /// `reason`: why connecting failed (for [`MissingState::Undiscoverable`]).
    pub fn new(udid: &str, name: &str, state: MissingState, reason: Option<&str>) -> Self {
        let name = if name.is_empty() { "Your device" } else { name };
        let (summary, hint) = match state {
            MissingState::NotOnNetwork => (
                format!("{name} isn't on this network, or it's asleep: macOS doesn't see it, and it didn't answer when Loadside asked for it directly."),
                "Unlock it (a locked iPhone stops answering on Wi-Fi after a while) and check that it's on the same Wi-Fi as this Mac, then try again. If both are true, the network may keep devices apart, as guest networks do. Or plug it in.".to_string(),
            ),
            MissingState::Undiscoverable => (
                format!(
                    "{name} is on this network, but macOS can't discover it and Loadside couldn't connect to it directly{}",
                    reason.map(|r| format!(": {}.", r.trim_end_matches('.'))).unwrap_or_else(|| ".".into())
                ),
                "Unlock it and try again. If that doesn't help, turn Wi-Fi off and on on the iPhone, then restart the Wi-Fi router: it isn't passing on the phone's Bonjour (multicast) announcements. A cable works meanwhile.".to_string(),
            ),
            MissingState::Blocked => (
                format!("macOS can't discover {name}, and it doesn't let Loadside look for it on this network."),
                "Allow it in System Settings → Privacy & Security → Local Network (turn on Loadside or \"loadsided\"), then try again. Or plug the device in.".to_string(),
            ),
            MissingState::NoNetwork => (
                format!("{name} isn't reachable: this Mac isn't on a Wi-Fi or Ethernet network where Loadside could look for it."),
                "Connect this Mac to the same Wi-Fi as the device, or plug the device in.".to_string(),
            ),
            MissingState::NetworkTooLarge => (
                format!("macOS can't discover {name}, and this network is too big for Loadside to look for it address by address, so it may or may not be here."),
                "Unlock it and check that it's on the same Wi-Fi as this Mac. If it is, this network probably blocks Bonjour: use a cable or another network.".to_string(),
            ),
            MissingState::NotPaired => (
                format!("macOS can't discover {name}, and this Mac has no pairing with it, so Loadside can't tell whether it's on this network."),
                "Connect it with a cable once, unlock it and tap Trust.".to_string(),
            ),
        };
        Self { udid: udid.into(), name: name.into(), state, summary, hint, checked_at: crate::now() }
    }
}

// ---------------------------------------------------------------------------
// DNS: one question, and just enough parsing for its answer
// ---------------------------------------------------------------------------

/// "Which `_apple-mobdev2._tcp` instances are you?", as plain DNS.
fn ptr_query() -> Vec<u8> {
    let mut q = vec![0x4c, 0x53, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in SERVICE {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 12, 0, 1]); // root, PTR, IN
    q
}

/// What a device says about itself in `_apple-mobdev2._tcp`.
#[derive(Debug, Clone, Default, PartialEq)]
struct Advert {
    /// `<mac>@<address>[-supportsRP-<n>]`
    instance: Vec<u8>,
    identifier: Vec<u8>,
    auth_tags: Vec<Vec<u8>>,
}

fn be16(p: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_be_bytes([*p.get(at)?, *p.get(at + 1)?]) as usize)
}

/// Read a possibly compressed name; returns its labels and the offset after it.
fn read_name(p: &[u8], start: usize) -> Option<(Vec<Vec<u8>>, usize)> {
    let (mut labels, mut at, mut end, mut total) = (Vec::new(), start, None, 0usize);
    loop {
        let len = *p.get(at)? as usize;
        match len {
            0 => return Some((labels, end.unwrap_or(at + 1))),
            1..=63 => {
                labels.push(p.get(at + 1..at + 1 + len)?.to_vec());
                at += 1 + len;
                total += 1 + len;
                if total > 255 {
                    return None;
                }
            }
            0xC0.. => {
                let target = be16(p, at)? & 0x3FFF;
                // Only ever jump backwards, so a crafted packet can't loop.
                if target >= at {
                    return None;
                }
                end.get_or_insert(at + 2);
                at = target;
            }
            _ => return None,
        }
    }
}

fn is_service(labels: &[Vec<u8>]) -> bool {
    labels.len() == SERVICE.len() && labels.iter().zip(SERVICE).all(|(l, s)| l.eq_ignore_ascii_case(s.as_bytes()))
}

/// The adverts in a DNS response. None if it isn't a well-formed response.
fn parse_adverts(p: &[u8]) -> Option<Vec<Advert>> {
    if *p.get(2)? & 0x80 == 0 {
        return None; // a question, not an answer
    }
    let questions = be16(p, 4)?;
    let records = be16(p, 6)? + be16(p, 8)? + be16(p, 10)?;
    let mut at = 12;
    for _ in 0..questions {
        at = read_name(p, at)?.1 + 4;
    }
    let mut instances: Vec<Vec<u8>> = Vec::new();
    let mut txts: HashMap<Vec<u8>, Vec<Vec<u8>>> = HashMap::new();
    for _ in 0..records {
        let (name, next) = read_name(p, at)?;
        let (rtype, len) = (be16(p, next)?, be16(p, next + 8)?);
        let start = next + 10;
        let data = p.get(start..start + len)?;
        at = start + len;
        match rtype {
            12 if is_service(&name) => {
                let (target, _) = read_name(p, start)?;
                if let Some((first, _)) = target.split_first().filter(|(_, rest)| is_service(rest)) {
                    instances.push(first.clone());
                }
            }
            16 if name.len() == SERVICE.len() + 1 && is_service(&name[1..]) => {
                let (mut strings, mut i) = (Vec::new(), 0);
                while i < data.len() {
                    let n = data[i] as usize;
                    strings.push(data.get(i + 1..i + 1 + n)?.to_vec());
                    i += 1 + n;
                }
                txts.insert(name[0].clone(), strings);
            }
            _ => {}
        }
    }
    let adverts = instances.into_iter().map(|instance| {
        let mut a = Advert { instance, ..Default::default() };
        for s in txts.get(&a.instance).into_iter().flatten() {
            if let Some(v) = s.strip_prefix(b"identifier=") {
                a.identifier = v.to_vec();
            } else if let Some(v) = s.strip_prefix(b"authTag=") {
                a.auth_tags.push(v.to_vec());
            }
        }
        a
    });
    Some(adverts.collect())
}

/// Whether this advert is the device the pair record belongs to. Newer iOS
/// proves it with an auth tag; older versions only name their Wi-Fi MAC.
/// Either way [`identify`] has the last word.
fn advert_matches(a: &Advert, host_id: &str, wifi_mac: &str) -> bool {
    if !a.auth_tags.is_empty() {
        let tags: Vec<&[u8]> = a.auth_tags.iter().map(Vec::as_slice).collect();
        return mdns::txt_record_matches(host_id.as_bytes(), &a.identifier, &tags);
    }
    let mac = a.instance.split(|b| *b == b'@').next().unwrap_or_default();
    !wifi_mac.is_empty() && mac.eq_ignore_ascii_case(wifi_mac.as_bytes())
}

// ---------------------------------------------------------------------------
// Which addresses to ask
// ---------------------------------------------------------------------------

/// An IPv4 network this Mac is directly on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Subnet {
    addr: Ipv4Addr,
    prefix: u8,
    ifindex: u32,
}

impl Subnet {
    /// A network not tied to an interface (for tests).
    pub fn new(addr: Ipv4Addr, prefix: u8) -> Self {
        Self { addr, prefix, ifindex: 0 }
    }

    fn mask(&self) -> u32 {
        u32::MAX.checked_shl(32 - self.prefix as u32).unwrap_or(0)
    }

    fn contains(&self, a: Ipv4Addr) -> bool {
        u32::from(a) & self.mask() == u32::from(self.addr) & self.mask()
    }

    fn is_small(&self) -> bool {
        self.prefix >= MIN_PREFIX
    }

    /// Every other host address (none for a network that isn't small).
    fn hosts(&self) -> Vec<Ipv4Addr> {
        if !self.is_small() {
            return Vec::new();
        }
        let first = u32::from(self.addr) & self.mask();
        let last = first | !self.mask();
        (first + 1..last).map(Ipv4Addr::from).filter(|a| *a != self.addr).collect()
    }
}

/// Private networks on this Mac's own Wi-Fi and Ethernet interfaces. Leaves
/// out VPNs (point-to-point), virtual machine and Internet Sharing bridges,
/// and anything with a public address.
pub fn local_subnets() -> Vec<Subnet> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return out;
    }
    let mut cur = head;
    while !cur.is_null() {
        // Safety: getifaddrs returned this list and it's freed only below.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() || unsafe { (*ifa.ifa_addr).sa_family } as i32 != libc::AF_INET {
            continue;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) };
        let v4 = |sa: *const libc::sockaddr| Ipv4Addr::from(u32::from_be(unsafe { (*(sa as *const libc::sockaddr_in)).sin_addr.s_addr }));
        let (addr, mask) = (v4(ifa.ifa_addr), v4(ifa.ifa_netmask));
        if usable_interface(&name.to_string_lossy(), ifa.ifa_flags as i32, addr) {
            let ifindex = unsafe { libc::if_nametoindex(ifa.ifa_name) };
            out.push(Subnet { addr, prefix: u32::from(mask).leading_ones() as u8, ifindex });
        }
    }
    unsafe { libc::freeifaddrs(head) };
    out.sort();
    out
}

fn usable_interface(name: &str, flags: i32, addr: Ipv4Addr) -> bool {
    let up = libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST;
    flags & up == up
        && flags & (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) == 0
        && !["bridge", "vmnet", "vmenet", "feth", "awdl", "llw", "ap"].iter().any(|v| name.starts_with(v))
        && addr.is_private()
}

// ---------------------------------------------------------------------------
// Finding the device
// ---------------------------------------------------------------------------

/// A paired device to look for.
#[derive(Debug, Clone)]
pub struct Target {
    pub udid: String,
    /// Where it answered last time.
    pub last_address: Option<Ipv4Addr>,
    pub pairing: PairingFile,
}

#[derive(Debug, Default)]
pub struct Found {
    /// udid -> address
    pub addresses: HashMap<String, Ipv4Addr>,
    /// macOS refused every packet: no Local Network permission.
    pub blocked: bool,
}

/// Ask each target's last address (up to ~2 s; answers normally take a few ms).
pub async fn find_at_last_address(targets: &[Target], subnets: &[Subnet]) -> Found {
    let mut found = Found::default();
    let asks = subnets.iter().map(|s| {
        let hosts: Vec<Ipv4Addr> = targets.iter().filter_map(|t| t.last_address).filter(|a| s.contains(*a)).collect();
        ask(*s, hosts, targets, Duration::from_millis(500))
    });
    for f in futures::future::join_all(asks).await {
        found.addresses.extend(f.addresses);
    }
    found
}

/// Ask every address on this Mac's small private networks, last addresses
/// first (about 4 s when nothing answers). On bigger networks, ask only the
/// last addresses.
pub async fn sweep(targets: &[Target], subnets: &[Subnet]) -> Found {
    let asks = subnets.iter().map(|s| (*s, sweep_order(s, targets))).filter(|(_, hosts)| !hosts.is_empty());
    let results = futures::future::join_all(asks.map(|(s, hosts)| ask(s, hosts, targets, ROUND_GAP))).await;
    let blocked = !results.is_empty() && results.iter().all(|f| f.blocked);
    let mut found = Found { blocked, ..Default::default() };
    for f in results {
        found.addresses.extend(f.addresses);
    }
    found
}

fn sweep_order(s: &Subnet, targets: &[Target]) -> Vec<Ipv4Addr> {
    let mut hosts: Vec<Ipv4Addr> = targets.iter().filter_map(|t| t.last_address).filter(|a| s.contains(*a)).collect();
    let rest: Vec<Ipv4Addr> = s.hosts().into_iter().filter(|h| !hosts.contains(h)).collect();
    hosts.extend(rest);
    hosts
}

/// Whether [`sweep`] can search a whole network.
pub fn any_small(subnets: &[Subnet]) -> bool {
    subnets.iter().any(Subnet::is_small)
}

fn bind_to(subnet: &Subnet) -> std::io::Result<UdpSocket> {
    use std::os::fd::AsRawFd;
    let s = std::net::UdpSocket::bind((subnet.addr, 0))?;
    // Stay on this interface even if a VPN claims the same address range.
    let idx = subnet.ifindex as libc::c_int;
    let r = unsafe {
        libc::setsockopt(s.as_raw_fd(), libc::IPPROTO_IP, libc::IP_BOUND_IF, &idx as *const _ as *const libc::c_void, size_of_val(&idx) as libc::socklen_t)
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s)
}

async fn ask(subnet: Subnet, hosts: Vec<Ipv4Addr>, targets: &[Target], gap: Duration) -> Found {
    let mut found = Found::default();
    if hosts.is_empty() || targets.is_empty() {
        return found;
    }
    let sock = match bind_to(&subnet) {
        Ok(s) => s,
        Err(e) => {
            debug!("Couldn't open a socket to look for devices: {e}");
            return found;
        }
    };
    let query = ptr_query();
    let asked: HashSet<Ipv4Addr> = hosts.iter().copied().collect();
    let (mut sent, mut refused) = (0usize, 0usize);
    let send = async {
        for _ in 0..ROUNDS {
            for burst in hosts.chunks(8) {
                for h in burst {
                    match sock.send_to(&query, (*h, MDNS_PORT)).await {
                        Ok(_) => sent += 1,
                        Err(e) if e.raw_os_error() == Some(libc::EHOSTUNREACH) => refused += 1,
                        Err(_) => {} // e.g. "host is down": nobody has that address
                    }
                }
                tokio::time::sleep(Duration::from_millis(4)).await;
            }
            // Refused everywhere: asking again gets the same answer.
            if is_blocked(sent, refused) {
                return;
            }
            tokio::time::sleep(gap).await;
        }
    };
    let receive = async {
        let mut buf = vec![0u8; 9000];
        loop {
            let Ok((n, SocketAddr::V4(from))) = sock.recv_from(&mut buf).await else { continue };
            if from.port() != MDNS_PORT || !asked.contains(from.ip()) {
                continue;
            }
            for advert in parse_adverts(&buf[..n]).unwrap_or_default() {
                for t in targets {
                    if advert_matches(&advert, &t.pairing.host_id, &t.pairing.wifi_mac_address) {
                        found.addresses.insert(t.udid.clone(), *from.ip());
                    }
                }
            }
            if targets.iter().all(|t| found.addresses.contains_key(&t.udid)) {
                return;
            }
        }
    };
    tokio::select! {
        _ = send => {}
        _ = receive => {}
    }
    found.blocked = is_blocked(sent, refused);
    found
}

/// Without Local Network permission macOS answers "no route to host" for
/// every address. A few of those alone can also be addresses nobody has.
fn is_blocked(sent: usize, refused: usize) -> bool {
    sent == 0 && refused >= 8
}

/// Have macOS ask for Local Network permission now, while someone is likely
/// at the Mac, instead of when a refresh first needs it. Connecting a UDP
/// socket is enough and sends nothing (Apple's TN3179). No-op once answered.
pub async fn ask_for_permission() {
    for s in local_subnets() {
        if let (Ok(sock), Some(host)) = (bind_to(&s), s.hosts().first()) {
            let _ = sock.connect((*host, MDNS_PORT)).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Proving it's the right device
// ---------------------------------------------------------------------------

/// Accepts exactly the certificate the device gave this Mac when they paired.
#[derive(Debug)]
struct PinnedCert {
    cert: CertificateDer<'static>,
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl rustls::client::danger::ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if end_entity.as_ref() == self.cert.as_ref() {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("not the certificate this device paired with".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn pinned_tls(pairing: &PairingFile) -> Result<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let algorithms = provider.signature_verification_algorithms;
    let key = PrivateKeyDer::from_pem_slice(&pairing.host_private_key).context("reading the pair record's key")?;
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCert { cert: pairing.device_certificate.clone(), algorithms }))
        .with_client_auth_cert(vec![pairing.host_certificate.clone()], key)?)
}

/// One lockdown request/response: a big-endian length, then an XML plist.
async fn lockdown_request(s: &mut TcpStream, req: plist::Dictionary) -> Result<plist::Dictionary> {
    let mut body = Vec::new();
    plist::Value::Dictionary(req).to_writer_xml(&mut body)?;
    let mut packet = (body.len() as u32).to_be_bytes().to_vec();
    packet.extend_from_slice(&body);
    s.write_all(&packet).await?;
    let len = s.read_u32().await? as usize;
    if len > 1024 * 1024 {
        bail!("invalid lockdown packet size: {len}");
    }
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).await?;
    plist::from_bytes::<plist::Value>(&body)?.into_dictionary().context("lockdown's answer wasn't a dictionary")
}

/// Open a lockdown session at `addr` and return the device's details, only if
/// it really is `udid`.
pub async fn identify(addr: Ipv4Addr, udid: &str, pairing: &PairingFile) -> Result<DeviceInfo> {
    let go = async {
        let mut tcp = tcp_connect(addr, LOCKDOWN_PORT).await.context("connecting to lockdown")?;
        let mut req = plist::Dictionary::new();
        for (k, v) in [("Label", LABEL), ("Request", "StartSession"), ("HostID", &pairing.host_id), ("SystemBUID", &pairing.system_buid)] {
            req.insert(k.into(), v.into());
        }
        let reply = lockdown_request(&mut tcp, req).await.context("starting lockdown session")?;
        if let Some(e) = reply.get("Error").and_then(|v| v.as_string()) {
            bail!("lockdown refused the session: {e}");
        }
        if reply.get("EnableSessionSSL").and_then(|v| v.as_boolean()) != Some(true) {
            bail!("lockdown offered an unencrypted session");
        }
        let tls = tokio_rustls::TlsConnector::from(Arc::new(pinned_tls(pairing)?))
            .connect(ServerName::try_from("Device")?, tcp)
            .await
            .context("securing the lockdown session")?;
        let mut lockdown = LockdownClient::new(Idevice::new(Box::new(tls), LABEL));
        let actual = lockdown.get_value(Some("UniqueDeviceID"), None).await.context("reading the device's UDID")?;
        if actual.as_string() != Some(udid) {
            bail!("a different device answered");
        }
        let v = crate::device::read_values(&mut lockdown).await;
        Ok(DeviceInfo {
            udid: udid.into(),
            name: v.0.unwrap_or_else(|| "iOS device".into()),
            model: v.1,
            ios_version: v.2,
            connection: "wifi".into(),
            paired: true,
            developer_mode: v.3,
            problem: None,
            wifi_sync: v.4,
            direct: true,
        })
    };
    tokio::time::timeout(IDENTIFY_TIMEOUT, go).await.map_err(|_| anyhow::anyhow!("lockdown didn't answer in time"))?
}

/// Why [`identify`] failed, in words for a [`MissingDevice`].
pub fn identify_problem(e: &anyhow::Error) -> &'static str {
    let t = format!("{e:#}").to_lowercase();
    if t.contains("invalidhostid") || t.contains("not the certificate") {
        "it no longer accepts this Mac's pairing (connect it with a cable and tap Trust)"
    } else if t.contains("passwordprotected") {
        "it's locked"
    } else if t.contains("connecting to lockdown") {
        "it answers, but refuses the connection (is \"Show this iPhone when on Wi-Fi\" on?)"
    } else {
        "the connection failed"
    }
}

// ---------------------------------------------------------------------------
// Using it
// ---------------------------------------------------------------------------

async fn tcp_connect(addr: Ipv4Addr, port: u16) -> std::io::Result<TcpStream> {
    tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((addr, port)))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out connecting to the device"))?
}

#[derive(Debug, Clone)]
pub struct DirectProvider {
    addr: Ipv4Addr,
    pairing: PairingFile,
}

impl IdeviceProvider for DirectProvider {
    fn connect(&self, port: u16) -> Pin<Box<dyn Future<Output = Result<Idevice, IdeviceError>> + Send>> {
        let addr = self.addr;
        Box::pin(async move { Ok(Idevice::new(Box::new(tcp_connect(addr, port).await?), LABEL)) })
    }

    fn label(&self) -> &str {
        LABEL
    }

    fn get_pairing_file(&self) -> Pin<Box<dyn Future<Output = Result<PairingFile, IdeviceError>> + Send>> {
        let p = self.pairing.clone();
        Box::pin(async move { Ok(p) })
    }
}

/// An open direct connection. iOS closes a Wi-Fi host's service connections
/// unless that host answers its heartbeat, so one runs until this is dropped.
#[derive(Debug)]
pub struct DirectConn {
    provider: DirectProvider,
    heartbeat: tokio::task::JoinHandle<()>,
    alive: tokio::sync::watch::Receiver<()>,
}

impl Drop for DirectConn {
    fn drop(&mut self) {
        self.heartbeat.abort();
    }
}

impl DirectConn {
    /// Check that `addr` is still this device, then start the heartbeat.
    pub async fn open(addr: Ipv4Addr, udid: &str, pairing: PairingFile) -> Result<Self> {
        identify(addr, udid, &pairing).await?;
        let provider = DirectProvider { addr, pairing };
        let start = async {
            let mut hb = HeartbeatClient::connect(&provider).await?;
            let every = hb.get_marco(CONNECT_TIMEOUT.as_secs()).await?;
            hb.send_polo().await?;
            Ok::<_, IdeviceError>((hb, every))
        };
        let (mut hb, mut every) = tokio::time::timeout(IDENTIFY_TIMEOUT, start)
            .await
            .map_err(|_| anyhow::anyhow!("the device's heartbeat didn't answer in time"))?
            .context("starting the device heartbeat")?;
        // The sender lives in the task: it's gone once the heartbeat is.
        let (tx, alive) = tokio::sync::watch::channel(());
        let heartbeat = tokio::spawn(async move {
            let _tx = tx;
            loop {
                match hb.get_marco((every * 3).clamp(30, 120)).await {
                    Ok(i) => every = i,
                    Err(e) => {
                        debug!("Device heartbeat ended: {e}");
                        return;
                    }
                }
                if hb.send_polo().await.is_err() {
                    return;
                }
            }
        });
        Ok(Self { provider, heartbeat, alive })
    }

    pub fn provider(&self) -> &DirectProvider {
        &self.provider
    }

    /// Run `op`, giving up as soon as the heartbeat stops: the device has left
    /// or gone to sleep, and `op` could otherwise wait on a dead socket.
    pub async fn while_alive<T>(&self, op: impl Future<Output = Result<T>>) -> Result<T> {
        let mut alive = self.alive.clone();
        tokio::select! {
            r = op => r,
            _ = async { while alive.changed().await.is_ok() {} } => bail!("lost connection to the device (Wi-Fi heartbeat stopped)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST_ID: &str = "11111111-2222-3333-4444-555555555555";
    const IDENTIFIER: &str = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";
    const INSTANCE: &[u8] = b"02:00:00:00:00:01@fe80::1-supportsRP-26";

    fn b64(bytes: &[u8]) -> String {
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        bytes
            .chunks(3)
            .map(|c| {
                let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
                (0..4).map(|i| if i <= c.len() { A[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' }).collect::<String>()
            })
            .collect()
    }

    fn tag_for(host_id: &str) -> String {
        b64(&mdns::derive_auth_tag(host_id.as_bytes(), IDENTIFIER.as_bytes()))
    }

    /// The shape an iPhone answers with: the question echoed, a PTR in the
    /// answers, and SRV + TXT in the additionals, with compressed names.
    fn response(txt: &[String]) -> Vec<u8> {
        let mut p = ptr_query();
        p[2] = 0x84;
        p[7] = 1; // one answer
        p[11] = 2; // two additionals
        let rec = |p: &mut Vec<u8>, rtype: u8, data: &[u8]| {
            p.extend_from_slice(&[0, rtype, 0x80, 1, 0, 0, 0, 10]);
            p.extend_from_slice(&(data.len() as u16).to_be_bytes());
            p.extend_from_slice(data);
        };
        p.extend_from_slice(&[0xC0, 12]);
        let instance_at = p.len() + 10;
        let mut name = vec![INSTANCE.len() as u8];
        name.extend_from_slice(INSTANCE);
        name.extend_from_slice(&[0xC0, 12]);
        rec(&mut p, 12, &name);
        let ptr = [0xC0 | (instance_at >> 8) as u8, instance_at as u8];
        p.extend_from_slice(&ptr);
        rec(&mut p, 33, &[0, 0, 0, 0, 0x7E, 0xF2, 0xC0, 12]);
        p.extend_from_slice(&ptr);
        let strings: Vec<u8> = txt.iter().flat_map(|s| [&[s.len() as u8], s.as_bytes()].concat()).collect();
        rec(&mut p, 16, &strings);
        p
    }

    #[test]
    fn recognizes_only_the_paired_device() {
        let other = tag_for("99999999-0000-0000-0000-000000000000");
        let txt = |tags: &[&String]| {
            let mut v = vec![format!("identifier={IDENTIFIER}")];
            v.extend(tags.iter().map(|t| format!("authTag={t}")));
            v
        };
        let mine = tag_for(HOST_ID);

        // The phone lists a tag per Mac it's paired with; ours can be any of them.
        let a = &parse_adverts(&response(&txt(&[&other, &mine]))).unwrap()[0];
        assert_eq!(a.instance, INSTANCE);
        assert_eq!(a.auth_tags.len(), 2);
        assert!(advert_matches(a, HOST_ID, ""));

        // Someone else's iPhone. A matching MAC doesn't outweigh a wrong tag.
        let a = &parse_adverts(&response(&txt(&[&other]))).unwrap()[0];
        assert!(!advert_matches(a, HOST_ID, "02:00:00:00:00:01"));

        // Older iOS has no tag: fall back to the MAC in the pair record.
        let a = &parse_adverts(&response(&[])).unwrap()[0];
        assert!(advert_matches(a, HOST_ID, "02:00:00:00:00:01"));
        assert!(!advert_matches(a, HOST_ID, "02:00:00:00:00:02"));
        assert!(!advert_matches(a, HOST_ID, ""));
    }

    #[test]
    fn survives_malformed_answers() {
        let good = response(&[format!("identifier={IDENTIFIER}")]);
        for n in 0..good.len() {
            assert!(parse_adverts(&good[..n]).is_none(), "cut at {n}");
        }
        assert_eq!(parse_adverts(&ptr_query()), None); // a question
        // Any single corrupted byte may change the result, but never panics or hangs.
        for i in 0..good.len() {
            for b in [0x00, 0x3F, 0x7F, 0xC0, 0xFF] {
                let mut p = good.clone();
                p[i] = b;
                let _ = parse_adverts(&p);
            }
        }
        // A name that points at itself.
        let mut p = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0xC0, 12];
        p.extend_from_slice(&[0, 12, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(parse_adverts(&p), None);
        // Another service's answer has nothing for us.
        let mut p = good.clone();
        p[13] = b'X';
        assert_eq!(parse_adverts(&p), Some(vec![]));
    }

    #[test]
    fn searches_only_small_private_networks() {
        let net = |a: [u8; 4], prefix| Subnet::new(a.into(), prefix);
        let home = net([192, 168, 50, 7], 24);
        let hosts = home.hosts();
        assert_eq!(hosts.len(), 253); // not the network, broadcast or our own address
        assert!(!hosts.contains(&home.addr));
        assert_eq!((hosts[0], hosts[252]), (Ipv4Addr::new(192, 168, 50, 1), Ipv4Addr::new(192, 168, 50, 254)));
        assert!(home.contains(Ipv4Addr::new(192, 168, 50, 200)));
        assert!(!home.contains(Ipv4Addr::new(192, 168, 51, 200)));

        assert_eq!(net([192, 168, 4, 9], 22).hosts().len(), 1021);
        assert!(net([10, 1, 2, 3], 21).hosts().is_empty());
        assert!(net([10, 1, 2, 3], 0).hosts().is_empty());
        assert!(net([10, 1, 2, 3], 32).hosts().is_empty());
        assert!(!any_small(&[net([10, 1, 2, 3], 16)]));

        let up = libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST;
        let private = Ipv4Addr::new(192, 168, 50, 7);
        assert!(usable_interface("en0", up, private));
        assert!(!usable_interface("en0", up, Ipv4Addr::new(203, 0, 113, 7)));
        assert!(!usable_interface("en0", up & !libc::IFF_RUNNING, private));
        assert!(!usable_interface("utun4", up | libc::IFF_POINTOPOINT, private));
        assert!(!usable_interface("bridge100", up, private));
    }

    #[test]
    fn messages_tell_absent_from_undiscoverable() {
        let m = |s, r| MissingDevice::new("U", "Test iPhone", s, r);
        let absent = m(MissingState::NotOnNetwork, None);
        assert!(absent.summary.contains("isn't on this network"), "{}", absent.summary);
        let hidden = m(MissingState::Undiscoverable, Some("it's locked"));
        assert!(hidden.summary.contains("is on this network, but macOS can't discover it"), "{}", hidden.summary);
        assert!(hidden.summary.ends_with("directly: it's locked."), "{}", hidden.summary);
        assert!(m(MissingState::Undiscoverable, None).summary.ends_with("directly."));
        assert!(m(MissingState::Blocked, None).hint.contains("Local Network"));

        assert!(is_blocked(0, 253));
        assert!(!is_blocked(1, 252)); // one packet got out
        assert!(!is_blocked(0, 1)); // could just be an unused address

        let why = |s: &str| identify_problem(&anyhow::anyhow!("{s}"));
        assert!(why("lockdown refused the session: InvalidHostID").contains("pairing"));
        assert!(why("connecting to lockdown: Connection refused").contains("refuses"));
        assert_eq!(why("weird"), "the connection failed");
    }

    fn pairing() -> PairingFile {
        let pem = b"unused".to_vec();
        let cert = CertificateDer::from(vec![0u8]);
        PairingFile {
            device_certificate: cert.clone(),
            host_private_key: pem.clone(),
            host_certificate: cert.clone(),
            root_private_key: pem,
            root_certificate: cert,
            system_buid: String::new(),
            host_id: HOST_ID.into(),
            escrow_bag: None,
            wifi_mac_address: String::new(),
            udid: None,
        }
    }

    #[test]
    fn asks_the_last_address_first() {
        let target = |a: [u8; 4]| [Target { udid: "U".into(), last_address: Some(a.into()), pairing: pairing() }];
        let home = Subnet::new([192, 168, 50, 7].into(), 24);
        let order = sweep_order(&home, &target([192, 168, 50, 90]));
        assert_eq!((order.len(), order[0]), (253, Ipv4Addr::new(192, 168, 50, 90)));
        // An address from another network is not asked here.
        assert_eq!(sweep_order(&home, &target([192, 168, 60, 90])), home.hosts());
        // Too big to search, but the last address is still worth one question.
        let campus = Subnet::new([10, 1, 2, 3].into(), 16);
        assert_eq!(sweep_order(&campus, &target([10, 1, 9, 9])), [Ipv4Addr::new(10, 1, 9, 9)]);
    }

    #[tokio::test]
    async fn stops_waiting_when_the_heartbeat_stops() {
        let (tx, alive) = tokio::sync::watch::channel(());
        let conn = DirectConn {
            provider: DirectProvider { addr: Ipv4Addr::LOCALHOST, pairing: pairing() },
            heartbeat: tokio::spawn(async {}),
            alive,
        };
        assert_eq!(conn.while_alive(async { Ok(7) }).await.unwrap(), 7);
        drop(tx);
        let e = conn.while_alive(std::future::pending::<Result<()>>()).await.unwrap_err();
        // Classified as a dropped connection, so installs retry.
        assert!(crate::errors::is_connection_drop(&e));
    }
}
