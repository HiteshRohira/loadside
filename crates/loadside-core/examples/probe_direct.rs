//! Try the direct Wi-Fi route on a paired device, read-only:
//! `cargo run -p loadside-core --example probe_direct -- <UDID> [bundle id]...`
use std::time::Instant;

use loadside_core::{
    device::{self, Conn},
    direct,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    loadside_core::init();
    let mut args = std::env::args().skip(1);
    let udid = args.next().ok_or_else(|| anyhow::anyhow!("usage: probe_direct <UDID> [bundle id]..."))?;
    let pairing = device::pair_record(&udid).await?;
    let subnets = direct::local_subnets();
    let mut target = direct::Target { udid: udid.clone(), last_address: None, pairing: pairing.clone() };

    let t = Instant::now();
    let found = direct::sweep(std::slice::from_ref(&target), &subnets).await;
    println!("searched {} network(s) in {:?}: found {}, blocked {}", subnets.len(), t.elapsed(), found.addresses.len(), found.blocked);
    let Some(addr) = found.addresses.get(&udid).copied() else { return Ok(()) };

    target.last_address = Some(addr);
    let t = Instant::now();
    let found = direct::find_at_last_address(&[target], &subnets).await;
    println!("asked its last address in {:?}: found {}", t.elapsed(), found.addresses.len());

    let t = Instant::now();
    let info = direct::identify(addr, &udid, &pairing).await?;
    println!("identified {:?} iOS {:?} in {:?}", info.model, info.ios_version, t.elapsed());

    let t = Instant::now();
    let mut conn = Conn::Direct(direct::DirectConn::open(addr, &udid, pairing).await?);
    let installed = conn.installed(args.collect()).await?;
    println!("{} of the given apps are installed ({:?})", installed.len(), t.elapsed());
    Ok(())
}
