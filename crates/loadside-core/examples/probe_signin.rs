//! Does Apple accept Loadside's sign-in requests? Asks with no address, then
//! with a random one that doesn't exist, using a fresh in-memory machine
//! identity, so it never touches a real account or the Keychain. Run it before
//! suspecting a password, or after Apple changes something.
//!
//! `cargo run -p loadside-core --example probe_signin`
use isideload::{
    anisette::{AnisetteClientInfo, remote_v3::RemoteV3AnisetteProvider},
    auth::builder::AppleAccountBuilder,
    util::storage::InMemoryStorage,
};
use loadside_core::{
    account::{MODERN_CLIENT_INFO, MODERN_USER_AGENT, TwoFactorCallbackResponse},
    config::Config,
    errors::{AppleError, from_report},
};

#[tokio::main]
async fn main() {
    loadside_core::init();
    let provider = RemoteV3AnisetteProvider::new(&Config::default().anisette_url, Box::new(InMemoryStorage::new()), "0".into())
        .unwrap()
        .set_client_info_override(Some(AnisetteClientInfo {
            client_info: MODERN_CLIENT_INFO.into(),
            user_agent: MODERN_USER_AGENT.into(),
        }));
    let mut account = AppleAccountBuilder::new("").anisette_provider(provider).build().await.expect("reaching Apple and the anisette server");
    let mut ok = true;
    // Apple says -20970 both for an unknown address and for a request it turns
    // away, so ask without an address first: a good request gets -80002.
    // (Not example.com: Apple answers it with -1 whatever the request.)
    let nobody = format!("zz{}@icloud.com", uuid::Uuid::new_v4().simple());
    for (what, email, good) in [("request", String::new(), -80002), ("machine identity", nobody, -20970)] {
        account.email = email;
        let err = account.login("not-a-password", |_| async { Ok(TwoFactorCallbackResponse::Abort) }).await.map_err(from_report).expect_err("no account");
        let accepted = err.downcast_ref::<AppleError>().and_then(|e| e.auth_code) == Some(good);
        ok &= accepted;
        println!("{what}: {} ({err})", if accepted { "accepted" } else { "REFUSED" });
    }
    std::process::exit(if ok { 0 } else { 1 });
}
