# Agent guidelines

## Public repo vs. maintainer-local boundary

This is a **public open-source repository**. Anything meant only for the project
owner's local development, testing, or operations (such as device names, UDIDs,
Apple Team IDs, local paths, machine specs, personal apps/screenshots, or
private agent/QA workflows) should not be committed to tracked files, commit
messages, or PRs.

- **Ask before committing borderline items:** If something might be
  maintainer-only or local-dev-specific, ask the project owner whether it
  belongs in the public GitHub repo instead of assuming.
- **Keep local-only material out of git:** Put personal instructions, captures,
  scripts, or scratch notes in gitignored paths (`AGENTS.local.md`,
  `docs/local/`) or outside the repo.
- **Sanitize fixtures and screenshots:** Use generic placeholders in tests,
  comments, and screenshots (no real device names, UDIDs, Team IDs, or personal
  apps).

## Verification

Run `cargo test --locked --workspace` and `cargo test -p isideload` after Rust
changes, and `./scripts/build-app.sh` after SwiftUI or bundling changes.
