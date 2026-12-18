# isideload 0.5.2, patched for Loadside

Vendored from crates.io (MIT, see upstream) and used through `[patch.crates-io]`
in the workspace Cargo.toml. Changes, all marked "Loadside patch":

- `src/anisette/remote_v3/mod.rs`: the provisioning loop spun forever once the
  WebSocket closed (`else { continue }`), and waited forever on a silent
  server. It now fails on close and times out after 60 s per message. The
  anisette HTTP client gets connect (20 s) and request (60 s) timeouts, and
  only follows redirects within the same server and scheme.
- `src/auth/grandslam.rs`: Apple HTTP client gets connect (20 s) and request
  (90 s) timeouts.
- `src/sideload/cert_identity.rs`: an expired (or about to expire) certificate
  that Apple still lists is no longer reused; a fresh one is requested.
- `src/sideload/bundle.rs`: the .dylib search no longer follows symlinks
  (a link to a parent folder made it recurse without end).
- `src/sideload/application.rs`, `src/sideload/sideloader.rs`: `group.*`
  string values in the app's and extensions' Info.plist files are rewritten
  to the app group this team provisioned (`group.<bundle id>.<team>`), so
  apps that name their group in Info.plist (e.g. expo-widgets' widgets and
  Live Activities) share data with their extensions. Skipped for the special
  apps that get `ALTAppGroups`.
- `src/sideload/builder.rs`, `src/sideload/sideloader.rs`,
  `src/dev/app_groups.rs`: optional exact bundle IDs
  (`SideloaderBuilder::exact_bundle_ids`). The app and its extensions keep
  their own bundle IDs (no `.TEAMID` suffix), so App IDs the team already
  has (e.g. registered by Xcode) are reused, and the given app groups are
  reused/created and assigned exactly as named, with no Info.plist rewrite.
  Refused for the special apps. Several groups go out in one
  `assignApplicationGroupToAppId` call.

Drop this copy once upstream has equivalent fixes.
