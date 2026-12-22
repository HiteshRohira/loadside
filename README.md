<p align="center"><img src="assets/AppIcon.png" width="128" alt="Loadside icon"></p>

# Loadside

A Sideloadly-style IPA sideloader for macOS: sign iOS apps with your (free or paid) Apple ID and install them over USB or Wi-Fi, then keep them signed in the background. USB installs don't need Xcode; [Wi-Fi may](#wi-fi).

<p align="center"><img src="docs/screenshots/main-devices.png" width="720" alt="Loadside main window"></p>

- **`loadsided`**: Rust background daemon (~9 MB RAM idle). It owns the Apple session, signs and installs, watches for devices, and auto-refreshes apps before their 7-day free profiles expire.
- **`Loadside.app`**: SwiftUI front end with a menu bar panel (devices, app expiry, one-click refresh). Closing the window leaves just the menu bar icon; turn the icon off in Settings and the app quits with its window instead.
- **`loadside`**: CLI client with the same features.

## Install

Needs macOS 14 or later. No paid Apple developer membership is required.

### Download (Apple silicon)

1. Download [Loadside-macOS-arm64.zip](https://github.com/HiteshRohira/loadside/releases/latest/download/Loadside-macOS-arm64.zip), unzip it and move `Loadside.app` to your Applications folder.
2. The app isn't notarized (that takes a paid Apple developer account), so macOS blocks a downloaded copy. If you trust it, allow the app and its background service, then open it:

   ```bash
   xattr -dr com.apple.quarantine /Applications/Loadside.app
   open /Applications/Loadside.app
   ```

3. For the `loadside` command (optional), link it somewhere on your `PATH`:

   ```bash
   mkdir -p ~/.local/bin
   ln -sf /Applications/Loadside.app/Contents/MacOS/loadside-cli ~/.local/bin/loadside
   ```

To update, quit Loadside, replace the app, repeat step 2 and run `loadside daemon restart`. macOS asks for Keychain access again after each update.

### Build from source

On an Intel Mac, or if you'd rather build it yourself. You need [Rust](https://rustup.rs) and Apple's command-line tools or Xcode, version 26 or later:

```bash
xcode-select --install                                          # Apple's command-line tools
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh  # Rust; open a new terminal afterwards

git clone https://github.com/HiteshRohira/loadside.git
cd loadside
./scripts/install.sh        # builds everything, installs ~/Applications/Loadside.app,
                            # links ~/.local/bin/loadside, registers the LaunchAgent
open ~/Applications/Loadside.app
```

To update, run `git pull` and `./scripts/install.sh` again.

The build signs with the first code-signing certificate in your Keychain (an "Apple Development" one from Xcode works) so the Keychain remembers "Always Allow" across rebuilds; set `LOADSIDE_SIGN_IDENTITY` to pick one, or `-` for ad-hoc signing (macOS then asks again for Keychain access after every rebuild).

## First run

The app opens a setup guide on first launch (reopen it any time from **Help → Setup Guide**, or **Settings → Open Setup Guide**). Every step shows a live check and the button that fixes it:

1. **System check:** background service running, Apple and anisette servers reachable.
2. **Apple ID:** sign in. A free Apple ID works; a secondary one is recommended. Keep "Remember password" on so refreshes run unattended (it goes into the macOS Keychain).
3. **Connect device:** cable, unlock, tap **Trust**.
4. **Developer Mode** (iOS 16+): "Show the switch" makes the toggle appear on the device; then Settings → Privacy & Security → Developer Mode → On, restart.
5. **Wi-Fi sync** (optional), see below.

After the first install, if the app says "Untrusted Developer": Settings → General → VPN & Device Management → your Apple ID → Trust.

`loadside doctor` prints the same checklist in the terminal.

| Welcome | Device | Wi-Fi sync |
| --- | --- | --- |
| ![Welcome](docs/screenshots/onboarding-1-welcome.png) | ![Device](docs/screenshots/onboarding-3-device.png) | ![Wi-Fi sync](docs/screenshots/onboarding-5-wifi.png) |

Two-factor codes are entered in the app (or with `loadside login` in the terminal); Apple sends them to your trusted devices.

<p align="center"><img src="docs/screenshots/prompt-2fa.png" width="520" alt="2FA prompt"> <img src="docs/screenshots/menubar.png" width="340" alt="Menu bar panel"></p>

## Wi-Fi

Loadside uses macOS's own Wi-Fi sync: with **"Show this iPhone when on Wi-Fi"** on, the device appears over Wi-Fi whenever it's on the same network as this Mac, and installs and refreshes work without the cable. Turn it on from the setup guide, Settings → Devices → **Turn On Wi-Fi Sync**, or `loadside wifi-sync` (needs the cable once).

**Newer iOS and macOS versions need Xcode for this.** There (seen with iOS 27 and macOS 27), macOS no longer offers the iPhone through Wi-Fi sync, so Loadside uses Apple's `devicectl`, which comes with Xcode. If your iPhone only shows up over USB, install Xcode and open it once. USB works without it.

### When macOS can't find the iPhone

macOS finds iPhones through Bonjour, which needs the phone's multicast announcements to reach the Mac. Some routers and access points drop them, and then macOS says a phone that's awake and on the same Wi-Fi is unavailable. When neither Wi-Fi sync nor `devicectl` lists a device you've already paired, Loadside looks for it itself:

- It asks the device's last address, then each address on the Mac's own network. It only searches private networks of up to 1022 addresses (/22), never a VPN or a public network. In the background that's at most every 15 minutes, or every 3 while an app is waiting to be refreshed.
- It only accepts your device: the answer has to carry a tag made from this Mac's pairing, and the connection has to use the certificate and UDID the device paired with.
- It then installs and refreshes over a direct, encrypted connection. This needs neither Bonjour nor Xcode. `loadside devices` shows it as `[wifi, direct]`.

**macOS asks once whether Loadside may find devices on your local network. Choose Allow.** It asks when the background service first starts after a device has been set up for Wi-Fi. You can change it later in System Settings → Privacy & Security → Local Network, where it's listed as Loadside or `loadsided`. Until it's allowed, macOS refuses the direct connection.

If a device isn't connected, `loadside devices`, `loadside doctor` and `loadside status` say which of these it is:

| Message | What to do |
| --- | --- |
| It isn't on this network, or it's asleep | Unlock it and check that it's on the same Wi-Fi. A locked iPhone stops answering after a while. Guest networks often keep devices apart. |
| It's on this network, but macOS can't discover it and the direct connection failed | Unlock it and try again, then turn its Wi-Fi off and on, then restart the router. |
| macOS doesn't let Loadside look | Allow Loadside under Local Network (see above). |
| The network is too big to search, or this Mac isn't on one | Use the same home Wi-Fi, or a cable. |

## CLI

```bash
loadside login
loadside devices
loadside inspect App.ipa
loadside install App.ipa [--bundle-id x] [--name "My App"] [--extensions register|reuse|strip] \
                         [--inject tweak.deb --inject libellekit.dylib] [--file-sharing] [--export out.ipa]
loadside install --github owner/repo [--exact-bundle-id | --suffix-bundle-id] [--dry-run]
loadside track <id> owner/repo | check-updates | update <id> | auto-refresh <id> on|off
loadside apps | refresh <id> | refresh --all | remove <id> --uninstall
loadside app-ids | certs | revoke-cert <serial>
loadside doctor                                   # setup checklist
loadside wifi-sync                                # turn on Wi-Fi sync (USB)
loadside dev-mode                                 # show the Developer Mode switch on the device
loadside logs -f | config [key value] | daemon status|install|restart
```

### App IDs on a free account

A free team can hold 10 App IDs, and Apple deletes each one 7 days after it was created. Installing an app uses one, plus one per widget or other extension. A refresh reuses an app's App IDs while they still exist, so it's free inside that window. Once they've expired, the next refresh has to register them again and takes slots like a new app would. A refresh restarts the app's 7 days, not its App IDs' 7 days.

Refreshing later therefore uses fewer App IDs. With the default schedule (refresh when the app has 2 days left) each app registers its App IDs again about every 10 days; at 3 days left it's every 8, at 1 day left every 12, with less time to spare if the phone can't be reached. Change it in Settings or with `loadside config refresh_threshold_hours 48`.

Before an install or refresh registers anything, Loadside compares what it needs with what's free and stops with a clear message (and a suggestion) if it wouldn't fit. `loadside install … --dry-run` shows the cost without signing anything. `loadside app-ids` and `loadside status` show which tracked apps' next refresh will register App IDs again, and when.

### Exact bundle IDs

Loadside normally signs an app as `<bundle id>.<TEAMID>`, so it installs next to any copy from Xcode or the App Store. If a free account already has all of the app's own App IDs (usually because you built it in Xcode), a new install keeps those instead and says so. An app Loadside already tracks always keeps the ID it was installed with. `--exact-bundle-id` and `--suffix-bundle-id` choose either mode yourself.

With exact IDs Loadside keeps the app's own bundle IDs (extensions too) and its own App Groups as named. App IDs and groups your team already has (for example ones Xcode registered when you built the app) are reused, so the install costs no new App IDs, and it replaces the Xcode-installed copy in place, keeping its data. The setting is stored with the app, so refreshes, updates and auto-refresh keep using it. It only works for bundle IDs your team owns. If Apple refuses an ID or group, or the profile lacks the app's group, the install stops with an error; it never falls back to suffixed IDs.

### Scripts and agents

Nothing prompts without a terminal. Sign in with `loadside login --email <id> --password-stdin < password-file` and answer 2FA from another shell with `loadside answer-2fa <CODE>`.

When a job fails, the CLI prints the failure's code, the underlying error (for example installd's or devicectl's reason), what to do next, commands to run, and the daemon's log lines from while the job ran (`loadside logs --job <id>` shows them again). With `--json`, success and failure both print one JSON document on stdout. A failure looks like `{"ok": false, "error": {"code", "category", "message", "hint", "detail", "retryable", "next_commands"}, "jobs": [...]}`.

Exit codes: `0` ok, `1` failed, `75` failed but retrying is likely to work (for example the device locked or dropped off Wi-Fi), `2` bad arguments. `loadside doctor` exits `1` until setup is complete. Progress goes to stderr as one line per stage when stderr isn't a terminal, and is silent with `--json`.

If the device drops off mid-install, Loadside waits up to 30 s for it to come back on any route (usbmuxd or CoreDevice Wi-Fi) and retries once.

## What's better than Sideloadly

- **Errors with fixes.** Apple, installd and lockdown errors are mapped to a plain message plus what to do (for example the free 3-app limit, 10 App IDs/week, certificate limit, a locked device, a missing Trust, an encrypted IPA). Raw details are still a click away.
- **Free-account budget, always visible.** The Install sheet, home screen and menu bar show how many App IDs are left and how many of the 3 per-device slots are free. Refreshes reuse an app's App IDs while they last, and Loadside tells you which upcoming refreshes will have to register them again.
- **Free-account details.** Shows App IDs left this week and when each frees up, shows how many IDs an IPA needs before you install it, and offers "Strip extensions" when you're short. Installs and refreshes check the cost first and stop before registering anything that wouldn't fit.
- **Unattended auto-refresh.** Event-driven: it triggers the moment a device attaches over USB or Wi-Fi, plus a periodic check. It backs off after failures, skips apps you deleted from the phone, and sends a notification on success or failure.
- **Keeps the original IPA** in its library, so refresh works even if you delete the download.
- **Extension handling:** register all, reuse the main profile, or strip. It fixes extensions whose bundle IDs don't share the app's prefix instead of failing.
- **Tweak injection** of `.dylib`, `.framework`, `.deb` (gz/xz/zst/lzma) and `.bundle`. Load commands are inserted into the binary's header padding, CydiaSubstrate references are rewritten to the ElleKit or Substrate you supply, and it warns if a tweak needs Substrate and none was given.
- **FairPlay detection** before signing (encrypted App Store IPAs crash on launch).
- **Certificate safety.** Loadside reuses one certificate and never silently revokes other tools' certificates. If the limit is hit, it asks.
- **Export a signed IPA** without installing.
- **Your signing key stays yours.** The signing library hands the certificate *and private key* to apps that ask for it (AltStore, SideStore, LiveContainer…). Loadside only allows that after you tick "Allow this app to receive my signing key".
- **Hardened input handling.** IPA and `.deb` extraction rejects path traversal and symlink escapes and caps sizes and entry counts; the daemon socket only accepts your own user.

## Architecture

```
crates/loadside-core   IPA prep, Mach-O injection, .deb extraction, error mapping,
                       state/config, IPC protocol, client. Uses `isideload`
                       (Apple auth, developer API, signing) and `idevice` (usbmuxd,
                       lockdown, AFC, installation_proxy).
crates/loadsided       daemon: Unix socket (NDJSON), job queue, usbmuxd watcher,
                       refresh scheduler, 2FA/cert prompts, logs
crates/loadside-cli    `loadside`
app/                   SwiftUI app (SwiftPM), talks to the daemon socket
```

Data: `~/Library/Application Support/Loadside` (state, config, IPA library, socket). Logs: `~/Library/Logs/Loadside`. Secrets: Keychain (`dev.loadside.*`).

**Anisette:** Apple requires machine-provisioning headers for sign-in. Generating them locally needs entitlements unsigned apps don't get on macOS (AOSKit fails with -45070), so Loadside uses an anisette-v3 server (default `ani.iloader.app`, configurable; you can self-host one). That server never sees your credentials. Public servers report an ancient macOS (10.12), which Apple now answers with SMS-only 2FA that then fails with HTTP 403; Loadside overrides the client identity to a current Mac ("Sign in as a current Mac" in Settings), so Apple sends the normal trusted-device prompt.

## Development

```bash
cargo test                      # Mach-O injection, IPA prep/injection, error mapping
cargo run -p loadside-core --example probe_anisette   # connectivity check
LOADSIDE_HOME=/tmp/lh LOADSIDE_SOCKET=/tmp/lsd.sock cargo run -p loadsided -- -f
LOADSIDE_SOCKET=/tmp/lsd.sock ./scripts/dev/run.sh
```

### Releasing

Set `version` in `Cargo.toml`, commit, then push a matching tag. Its message becomes the release notes, and [the workflow](.github/workflows/release.yml) tests, builds and publishes the zip:

```bash
git tag -a v0.1.0 && git push origin v0.1.0
```

To try a build without publishing, run the Release workflow by hand from the Actions tab.

## Credits

Built on [isideload](https://github.com/nab138/isideload) and [idevice](https://github.com/jkcoxson/idevice). The modern client-identity workaround comes from [iloader#1203](https://github.com/nab138/iloader/issues/1203).

## License

MIT
