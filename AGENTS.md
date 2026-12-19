# Agent Guidelines for `plugged-in-desktop`

## Pin & Dependency Hygiene
- Keep every `fairly-certain/plugged-in` git dependency in `Cargo.toml` and `crates/plugged-in-desktop-surface/Cargo.toml` pinned to one exact 40-char SHA, matching `Cargo.lock`.
- Keep all `anomalyco/rune` `[patch.crates-io]` patches pinned to one exact 40-char SHA.
- Always run `python3 scripts/check-pins.py` and `python3 scripts/check-codesign.py` after updating manifests or signing scripts.

## 120 Hz ProMotion & Viewer Invariants
- Never hard-clamp negotiated receiver `max_fps` to `60` on seat offers or harness paths (`1..=120` is supported; `120` is advertised for seat offers).
- Preserve zero-copy GPU presentation and `CAFrameRateRange` 120 Hz ProMotion cadence on macOS (`present_call_to_vsync max <= 8.5 ms` on 120 Hz displays).
- Keep cross-platform compilation warning-free on both Linux and macOS (`cargo clippy --workspace --all-targets -- -D warnings`). Gate macOS-only RT tap helpers cleanly instead of leaving Linux `dead_code` warnings.

## Local Rust Builds (Ohm)
- Use `cargo +ohm` (or `CARGO="cargo +ohm" make check` / `RUSTUP_TOOLCHAIN=ohm make check`) for local development `check`, `clippy`, `fmt`, and `test` loops (`kache` has been removed globally; `CARGO_BUILD_BUILD_DIR=~/.cache/ohm-build-dir` is shared across checkouts).
- Use stock `cargo` (`1.100.0`) for release builds (`scripts/install-macos.sh`, `~/.local/bin/plugged-in-desktop`) and CI.

## Installs & Signing
- On macOS, install `/Applications/Plugged-In.app` via `scripts/install-macos.sh` with `CODESIGN_IDENTITY="Apple Development: ratmreilly@gmail.com (9769Q2AJ9M)"` (Team `T28GRFP54C`), then verify with `codesign --verify --deep --strict --verbose=2 /Applications/Plugged-In.app` and `../plugged-in/scripts/check-macos-codesign-contract.py --verify-installed`.
- On Linux, `make check` (as well as `make clippy` and `make test`) automatically exports `LD_LIBRARY_PATH` (adding `/usr/lib/x86_64-linux-gnu` while preserving existing entries) and `RUST_MIN_STACK=8388608`. Run `make check` before installing to `~/.local/bin/plugged-in-desktop` (via `./scripts/install-linux.sh --no-deps`).
- Run `make hooks` to activate `.githooks` (`core.hooksPath=.githooks`) for fast pre-commit checks on pins, codesign, and `rustfmt` when `.rs` files are staged.

## Remote Desktop UI QA (Any `sw` Provider)
- After non-trivial UI, layout, narrow-window, modal, or harness changes, verify visually in an isolated Linux sandbox (Xvfb + openbox + lavapipe + MIT `cua-driver`) without touching the host display:
  - One-shot smoke check (provisions, syncs local edits, runs `scripts/boat-qa-smoke.py`, pulls screenshots + `report.json` even on failure, and destroys the sandbox automatically):
    `make qa-remote` (override provider or output dir with `QA_INSTANCE=<provider> QA_OUT=/tmp/pi-qa make qa-remote`; check `sw provider list` for available Debian/Ubuntu providers such as `boat`, `daytona`, `modal`, or `local`).
  - Always inspect the pulled screenshots in `QA_OUT` alongside `report.json` (especially `viewer-relayed` at `800x600` and `1024x700`) to catch visual clipping or contrast regressions.
  - Keep physical hardware for 120 Hz ProMotion cadence, zero-copy GPU presentation, Wayland portals, and macOS `Plugged-In.app` checks.
