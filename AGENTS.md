# Working on Porch

## Build and test
- The menu bar app is behind a feature: `cargo build --features tray --bin porch-tray`,
  `cargo test --features tray --lib tray`, `cargo clippy --features tray --all-targets`.
- CI's `deny` job fails on yanked crates. Fix with `cargo update -p <crate>`.

## Changelog
- User-facing changes go under `## Unreleased` at the top of CHANGELOG.md,
  written for users (what they see), not for code.

## Releasing
1. Open a PR titled `Release X.Y.Z` that changes only:
   - `Cargo.toml` version, then `cargo update -w` for `Cargo.lock`
   - the README line "push a matching tag such as `vX.Y.Z`"
   - CHANGELOG `## Unreleased` → `## X.Y.Z (YYYY-MM-DD)`
2. After it merges, tag the merge commit on main: `git tag -a vX.Y.Z -m vX.Y.Z && git push origin vX.Y.Z`.
3. The release workflow's publish job uses the `release` environment, which needs
   a reviewer's approval. It sits at "waiting" until the maintainer approves it.
   Don't approve it without the maintainer's go-ahead.
4. macOS runners are often short: jobs can queue for 15+ minutes. The
   "Retry unstarted jobs" workflow reruns them once. Queued isn't failed.

## Trying the menu without touching the installed one
- `porch-tray --state-dir DIR` runs a second menu with its own lock and state.
- `PORCH_BIN=/path/to/stub` makes the menu call a stub instead of the CLI. The stub
  only needs to print a `Snapshot` JSON (src/discovery/types.rs) for
  `list --all --json` and `peers refresh --json`, and exit 0 for anything else.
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
