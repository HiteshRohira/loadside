<p align="center"><img src="assets/AppIcon.png" width="128" alt="Loadside icon"></p>

# Loadside

An IPA sideloader for macOS. Sign iOS apps with your free or paid Apple ID, install them over USB or Wi-Fi, and keep them signed automatically in the background.

**[Download](https://github.com/HiteshRohira/loadside/releases/latest/download/Loadside-macOS-arm64.zip)** · [Releases](https://github.com/HiteshRohira/loadside/releases) · [Issues](https://github.com/HiteshRohira/loadside/issues)

<p align="center"><img src="docs/screenshots/main-devices.png" width="760" alt="Loadside main window"></p>

## Highlights

- **Lightweight native app and CLI:** SwiftUI app with a menu bar panel, a `loadside` CLI with the same capabilities, and a Rust background daemon (~9 MB RAM idle).
- **Unattended auto-refresh:** Re-signs apps automatically before their 7-day free profiles expire, triggering as soon as your device attaches over USB or Wi-Fi. Keeps a copy of each original IPA so refreshes still work if you delete the download.
- **Direct Wi-Fi fallback:** Works over macOS Wi-Fi sync, Xcode's `devicectl` on newer iOS/macOS releases, or an encrypted direct connection to your paired device when your router blocks Bonjour discovery.
- **GitHub Releases tracking:** Install IPAs directly from GitHub repositories and update automatically or on refresh.
- **Clear free-account budgeting:** Shows your weekly 10 App ID limit and 3 per-device app slots upfront, checks what an install or refresh will cost before registering anything, and lets you reuse existing App IDs or strip extensions when slots are tight.
- **Tweak injection and export:** Inject `.dylib`, `.framework`, `.deb`, and `.bundle` tweaks (rewriting CydiaSubstrate references automatically), detect encrypted App Store IPAs before signing, or export a signed IPA without installing.
- **Safer defaults and actionable errors:** Reuses one signing certificate without silently revoking other tools' certs, requires explicit opt-in before handing your signing key to apps like AltStore or SideStore, and turns Apple and installd errors into plain next steps.

## Install

Requires macOS 14 or later. No paid Apple Developer membership is needed.

### Download (Apple silicon)

1. Download [Loadside-macOS-arm64.zip](https://github.com/HiteshRohira/loadside/releases/latest/download/Loadside-macOS-arm64.zip), unzip it, and move `Loadside.app` to `/Applications`.
2. Because the app isn't notarized, macOS blocks downloaded copies on first launch. Remove the quarantine attribute and open it:

   ```bash
   xattr -dr com.apple.quarantine /Applications/Loadside.app
   open /Applications/Loadside.app
   ```

3. Optional: link the `loadside` CLI onto your `PATH`:

   ```bash
   mkdir -p ~/.local/bin
   ln -sf /Applications/Loadside.app/Contents/MacOS/loadside-cli ~/.local/bin/loadside
   ```

To update, quit Loadside, replace the app, repeat step 2, and restart the background service:

```bash
/Applications/Loadside.app/Contents/MacOS/loadside-cli daemon restart
```

(Or `loadside daemon restart` if you linked the CLI; reopening Loadside also updates its background service configuration automatically.) macOS asks for Keychain access again after ad-hoc signed updates.

### Build from source

For Intel Macs or local builds (requires Rust and Xcode or Command Line Tools 26+):

```bash
git clone https://github.com/HiteshRohira/loadside.git
cd loadside
./scripts/install.sh
open ~/Applications/Loadside.app
```

See [docs/development.md](docs/development.md) for prerequisites, code-signing options, and development instructions.

## First run

Loadside opens a setup guide on first launch (reopen it anytime from **Help → Setup Guide**, or run `loadside doctor` in the terminal):

1. **System check:** verifies the background service and server connectivity.
2. **Apple ID:** sign in with your Apple ID (a secondary free account is recommended). Keep **Remember password** enabled so background refreshes run unattended using the macOS Keychain.
3. **Connect device:** plug in over USB, unlock, and tap **Trust**.
4. **Developer Mode** (iOS 16+): reveal the switch from Loadside, then enable **Settings → Privacy & Security → Developer Mode** on the device and restart.
5. **Wi-Fi sync** (optional): turn on wireless installs and refreshes without a cable.

After your first install, trust your Apple ID on the device under **Settings → General → VPN & Device Management**.

## Wi-Fi

Turn on **Show this iPhone when on Wi-Fi** from the setup guide, **Settings → Devices**, or `loadside wifi-sync` (requires USB once). USB installs do not need Xcode; newer iOS and macOS versions require Xcode (opened once) for `devicectl` Wi-Fi discovery.

If your router blocks Bonjour discovery and macOS cannot find an already-paired device, Loadside probes your local private network (up to `/22`, never VPNs or public networks), verifies the device's pairing tag, paired certificate, and UDID before connecting, and talks to it directly over TLS (shown as `[wifi, direct]` in `loadside devices`). Allow **Local Network** access when macOS prompts (or under **System Settings → Privacy & Security → Local Network**).

## Documentation

- [CLI, App IDs and scripting](docs/cli.md): full CLI reference, free-account App ID budget, exact bundle IDs, JSON output, exit codes, and Wi-Fi troubleshooting
- [Building from source and development](docs/development.md): architecture, data locations, anisette notes, building, testing, and releasing

## Credits

Built on [isideload](https://github.com/nab138/isideload) and [idevice](https://github.com/jkcoxson/idevice). The modern client-identity workaround comes from [iloader#1203](https://github.com/nab138/iloader/issues/1203).

## License

MIT ([LICENSE](LICENSE))
