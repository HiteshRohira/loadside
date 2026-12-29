# CLI, App IDs and scripting

## Commands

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

## App IDs on a free account

A free Apple team can hold 10 App IDs, and Apple deletes each one 7 days after it was created. Installing an app uses one App ID, plus one per widget or other extension. A refresh reuses an app's App IDs while they still exist, so it costs no new slots inside that window. Once they have expired, the next refresh has to register them again. Refreshing restarts the app's 7-day signature, not its App IDs' 7-day lifetime.

Refreshing later therefore uses fewer App IDs over time. With the default schedule (refresh when the app has 2 days left), each app registers its App IDs again roughly every 10 days; at 3 days left it is every 8 days, and at 1 day left every 12 days (with less buffer if the device is unreachable). Change it in Settings or with:

```bash
loadside config refresh_threshold_hours 48
```

Before an install or refresh registers anything, Loadside checks what it needs against what is available and stops with a clear explanation if it will not fit. `loadside install … --dry-run` previews the cost without signing anything. `loadside app-ids` and `loadside status` show which tracked apps will re-register App IDs on their next refresh, and when.

## Exact bundle IDs

Loadside normally signs an app as `<bundle id>.<TEAMID>`, so it installs alongside copies from Xcode or the App Store. If a free account already has all of the app's own App IDs registered (for example from Xcode), a new install keeps those automatically and tells you. An app Loadside already tracks always keeps the mode it was installed with. Pass `--exact-bundle-id` or `--suffix-bundle-id` to override.

With exact bundle IDs, Loadside keeps the app's own bundle IDs (extensions included) and App Groups as named. Existing App IDs and groups on your team are reused (costing no new App IDs), and the install replaces an Xcode-installed copy in place while keeping its data. This only works for bundle IDs your team owns. If Apple refuses an ID or group, or the profile lacks the app's group, the install fails rather than falling back to suffixed IDs.

## Scripting and automation

Nothing prompts when stdin is not a terminal. Sign in non-interactively with:

```bash
loadside login --email <id> --password-stdin < password-file
```

Answer a two-factor prompt from another shell with:

```bash
loadside answer-2fa <CODE>
```

When a job fails, the CLI prints the error code, underlying error, next steps, suggested commands, and the daemon log lines from that job (`loadside logs --job <id>` prints them again).

With `--json`, command results and daemon/runtime failures print one JSON document to stdout (`logs -f --json` streams one JSON object per line, `doctor --json` prints the checklist JSON and exits `1` until setup is complete, and invalid CLI arguments exit `2` with an error on stderr). A failure document has the shape:

```json
{
  "ok": false,
  "error": {
    "code": "...",
    "category": "...",
    "message": "...",
    "hint": "...",
    "detail": "...",
    "retryable": false,
    "next_commands": []
  },
  "jobs": []
}
```

### Exit codes

- `0`: success
- `1`: failed (`loadside doctor` exits `1` until setup is complete)
- `75`: failed, but retrying is likely to succeed (for example the device locked or dropped off Wi-Fi)
- `2`: invalid arguments

Progress prints to stderr as one line per stage when stderr is not a terminal, and is suppressed with `--json`. If a device drops off mid-install, Loadside waits up to 30 seconds for it to reconnect on any route (usbmuxd, CoreDevice Wi-Fi, or direct Wi-Fi) and retries once.

## Wi-Fi troubleshooting

When a paired device is not reachable, `loadside devices`, `loadside doctor`, and `loadside status` report the reason:

| Message | What to do |
| --- | --- |
| No pairing record on this Mac | Connect the device with a USB cable once, unlock it, and tap **Trust**. |
| It isn't on this network, or it's asleep | Unlock the device and confirm it is on the same Wi-Fi network. Locked iPhones stop responding after a while, and guest networks often isolate clients. |
| It's on this network, but macOS can't discover it and the direct connection failed | Unlock the device and retry, toggle Wi-Fi on the device, or restart the router. |
| macOS doesn't let Loadside look | Enable Loadside (or `loadsided`) under **System Settings → Privacy & Security → Local Network**. |
| The network is too big to search, or this Mac isn't on one | Use a private home Wi-Fi network (up to `/22`), or connect with a USB cable. |
