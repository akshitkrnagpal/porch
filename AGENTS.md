# Working on Porch

## Build and test
- Before every push, run `scripts/check` (`--test` also runs the tests). It runs
  fmt, clippy with and without the tray, clippy for Windows (cross-checked) and
  cargo-deny: the checks first pushes most often fail in CI. One-time setup:
  `rustup target add x86_64-pc-windows-gnu` and `brew install cargo-deny` (or `cargo install --locked cargo-deny`).
- The menu bar app is behind a feature: `cargo build --features tray --bin porch-tray`,
  `cargo test --features tray --lib tray`, `cargo clippy --features tray --all-targets`.
- A yanked crate only warns in CI's `deny` job; the daily Dependency audit fails
  on it. Fix with `cargo update -p <crate>`.

## Changelog
- User-facing changes go under `## Unreleased` at the top of CHANGELOG.md,
  written for users (what they see), not for code.

## Releasing
Use `scripts/release.py`; it does each step below and checks it.
1. `scripts/release.py prepare X.Y.Z` opens the `Release X.Y.Z` PR. It changes only
   the `Cargo.toml` version (and `Cargo.lock`), the README line "push a matching
   tag such as `vX.Y.Z`", and CHANGELOG `## Unreleased` → `## X.Y.Z (YYYY-MM-DD)`.
2. After it merges, `scripts/release.py tag X.Y.Z` checks that main is at X.Y.Z and
   CI passed on it, then pushes the tag. Tags `v*` are protected by a ruleset that
   only admins bypass. If a release run failed before publishing, fix it on main
   and use `tag X.Y.Z --move`.
3. `scripts/release.py status X.Y.Z` says what the run is waiting on. The publish
   job uses the `release` environment, which needs a reviewer's approval: when
   status says WAITING FOR YOUR APPROVAL, tell the maintainer right away. Don't
   approve it without the maintainer's go-ahead.
4. The release job signs `latest.json` (what `porch self-update` reads) with the
   `MINISIGN_SECRET_KEY` secret of the `release` environment; its public key is
   the first of `UPDATE_KEYS` in src/update.rs and `UPDATE_KEY` in release.yml.
   Without it the release fails before publishing. The second of `UPDATE_KEYS`
   is a spare kept offline: to rotate, sign with it and ship a new spare.
5. macOS runners are often short: jobs can queue for 15+ minutes. The
   "Retry unstarted jobs" workflow reruns them once. Queued isn't failed.

## Trying the menu without touching the installed one
- `porch-tray --state-dir DIR` runs a second menu with its own lock and state.
- `PORCH_BIN=/path/to/stub` makes the menu call a stub instead of the CLI. The stub
  only needs to print a `Snapshot` JSON (src/discovery/types.rs) for
  `list --all --json` and `peers refresh --json`, and exit 0 for anything else.
  For the proxy switch to settle on the stub's state, `list --json` should print
  `{"running": true}` (or `false`).
- Settings → Launch at Login writes the real `~/Library/LaunchAgents/dev.porch.tray.plist`;
  set `PORCH_TRAY_LOGIN_FILE=/some/path.plist` for a test menu. The stub should answer
  `self-update --check --json` (exit 1 with `update_available: true` to show the update row).
- Put `{"port": 80}` in `DIR/proxy.json` for URLs without a port (README demo).

## README screenshots
- `assets/screenshots/menu-bar.png` is a window capture of the menu with the demo
  data in assets/screenshots/README.md (web/api/docs here; storybook/admin on Mac-mini).
- Open the menu with a raw CGEvent click. agent-desktop's synthetic click opens it
  with a row highlighted, and its key/mouse events close the menu.
- Rest the pointer on a section heading so no row is highlighted, find the menu's
  window (layer 101, owner porch-tray) in CGWindowList, and capture it with
  `screencapture -l <id>` to keep the real shadow.
- Then run `python3 assets/screenshots/generate-hero.py` to rebuild hero.png.
