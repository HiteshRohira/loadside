# Building from source and development

## Architecture

```text
crates/loadside-core   IPA prep, Mach-O injection, .deb extraction, error mapping,
                       direct Wi-Fi fallback, state/config, IPC protocol, client.
                       Uses `isideload` (Apple auth, developer API, signing) and
                       `idevice` (usbmuxd, lockdown, AFC, installation_proxy).
crates/loadsided       Background daemon: Unix socket (NDJSON), job queue, device
                       watcher, refresh scheduler, 2FA/cert prompts, logging.
crates/loadside-cli    `loadside` CLI client.
app/                   SwiftUI macOS app (SwiftPM), communicates over the daemon socket.
third_party/isideload  Vendored isideload with Loadside patches (see LOADSIDE_PATCHES.md).
```

### Local data and secrets

- **Data:** `~/Library/Application Support/Loadside` (state, config, IPA library, Unix socket)
- **Logs:** `~/Library/Logs/Loadside`
- **Secrets:** macOS Keychain (`dev.loadside.*`)

The daemon socket only accepts connections from the current user, and IPA / `.deb` extraction rejects path traversal and symlink escapes with entry count and size caps.

### Anisette

Apple requires machine-provisioning headers at sign-in. Generating them locally on macOS requires entitlements unavailable to unsigned apps (AOSKit fails with `-45070`), so Loadside uses an anisette-v3 server (default `https://ani.iloader.app`, configurable to a self-hosted server). The anisette server never sees your Apple ID credentials.

Because public servers report an older macOS identity (10.12) that triggers SMS-only 2FA errors (HTTP 403), Loadside overrides the client identity to a current Mac by default (**Sign in as a current Mac** in Settings) so Apple sends standard trusted-device prompts.

## Building from source

Requires macOS 14+, [Rust](https://rustup.rs), and Apple's Command Line Tools or Xcode 26+:

```bash
xcode-select --install
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

git clone https://github.com/HiteshRohira/loadside.git
cd loadside
./scripts/install.sh        # builds everything, installs ~/Applications/Loadside.app,
                            # links ~/.local/bin/loadside, registers the LaunchAgent
open ~/Applications/Loadside.app
```

To update an existing source install, run `git pull && ./scripts/install.sh`.

### Code signing

`scripts/build-app.sh` signs with the first matching code-signing certificate in your Keychain (such as an "Apple Development" certificate from Xcode) so macOS Keychain remembers **Always Allow** across rebuilds. Set `LOADSIDE_SIGN_IDENTITY` to select a specific identity, or `-` for ad-hoc signing (macOS prompts for Keychain access again after each rebuild).

## Testing and local development

Run the Rust test suites:

```bash
cargo test --locked --workspace
cargo test -p isideload
```

Run a separate daemon and UI against a temporary data directory (note: macOS Keychain items under `dev.loadside.*` are still shared with any installed copy):

```bash
LOADSIDE_HOME=/tmp/loadside-dev LOADSIDE_SOCKET=/tmp/loadside-dev.sock cargo run -p loadsided -- -f
LOADSIDE_HOME=/tmp/loadside-dev LOADSIDE_SOCKET=/tmp/loadside-dev.sock ./scripts/dev/run.sh
```

Connectivity and protocol diagnostics (no Apple account required):

```bash
cargo run -p loadside-core --example probe_anisette
cargo run -p loadside-core --example probe_signin
cargo run -p loadside-core --example probe_direct -- <UDID>
```

## Releasing

1. Update `version` in `Cargo.toml` (and `Cargo.lock`), commit, and push `main`.
2. Create and push an annotated tag matching `v<version>`. Its tag message becomes the GitHub release notes, and [`.github/workflows/release.yml`](../.github/workflows/release.yml) runs tests, builds `Loadside-macOS-arm64.zip`, and publishes the release:

```bash
git tag -a v0.2.0 -m "Release notes..."
git push origin v0.2.0
```

To test a release build without publishing, trigger the **Release** workflow manually via `workflow_dispatch` in GitHub Actions.
