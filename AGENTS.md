# Agent Guidelines for `plugged-in-desktop`

## Shared Working Tree & Orientation
- Run `git rev-parse --show-toplevel && git status -sb` before editing. Stage ONLY explicit paths you touched; never run `git add -A`, `git stash`, or revert another agent's dirty files.

## Pin & Dependency Hygiene
- Keep every `fairly-certain/plugged-in` git dependency in `Cargo.toml` and `crates/plugged-in-desktop-surface/Cargo.toml` pinned to one exact 40-char SHA, matching `Cargo.lock`.
- Keep all `anomalyco/rune` `[patch.crates-io]` patches pinned to one exact 40-char SHA.
- Always run `python3 scripts/check-pins.py` and `python3 scripts/check-codesign.py` after updating manifests or signing scripts.

## 120 Hz ProMotion & Viewer Invariants
- Never hard-clamp negotiated receiver `max_fps` to `60` on seat offers or harness paths (`1..=120` is supported; `120` is advertised for seat offers).
- Preserve zero-copy GPU presentation and `CAFrameRateRange` 120 Hz ProMotion cadence on macOS (`present_call_to_vsync max <= 8.5 ms` on 120 Hz displays).
- Keep cross-platform compilation warning-free on both Linux and macOS (`cargo clippy --workspace --all-targets -- -D warnings`). Gate macOS-only RT tap helpers cleanly instead of leaving Linux `dead_code` warnings.

## Local Rust Builds (Ohm)
- Use `RUSTUP_TOOLCHAIN=ohm make check` for local development `check`, `clippy`, `fmt`, and `test` loops (the `Makefile` exports `CARGO_BUILD_BUILD_DIR=~/.cache/ohm-build-dir` when `RUSTUP_TOOLCHAIN=ohm`), and plain `cargo +ohm <cmd>` for direct cargo calls.
- Use stock `cargo` (`1.100.0`) for release builds (`scripts/install-macos.sh`, `~/.local/bin/plugged-in-desktop`) and CI.

## Installs & Signing
- On macOS, install `/Applications/Plugged-In.app` via `scripts/install-macos.sh` with `CODESIGN_IDENTITY="Apple Development: ratmreilly@gmail.com (9769Q2AJ9M)"` (Team `T28GRFP54C`), then verify with `codesign --verify --deep --strict --verbose=2 /Applications/Plugged-In.app` and `../plugged-in/scripts/check-macos-codesign-contract.py --verify-installed`.
- On Linux, `make check` / `make clippy` / `make test` export `LD_LIBRARY_PATH` (only when `/usr/lib/x86_64-linux-gnu` exists) and `RUST_MIN_STACK=8388608`. `make install` / `make install-dev` dispatch to `./scripts/install-linux.sh --no-deps`.
- Run `make hooks` to activate `.githooks` (`core.hooksPath=.githooks`; refuses to overwrite a different path unless `FORCE=1`) for fast pre-commit checks on the staged index snapshot (pins, codesign, and `rustfmt --edition 2024 --check` on staged `.rs` files only).

## Remote Desktop UI QA (Any `sw` Provider)
- After non-trivial UI, layout, narrow-window, modal, or harness changes, verify visually in an isolated Linux sandbox (Xvfb + openbox + lavapipe + MIT `cua-driver`) without touching the host display:
  - `make qa-remote` takes ~3–5 min cold; run it asynchronously / in background (override `SOMEWHERE_DIR=/path/to/somewhere` from worktrees, `QA_INSTANCE=<provider>`, or `QA_OUT=<dir>` when needed; leaving `QA_OUT` unset avoids a fixed shared path in the Makefile; check `sw provider list` for Debian/Ubuntu providers such as `boat`, `daytona`, `modal`, or `local`).
  - Always inspect the pulled screenshots in the output directory alongside `report.json` (especially `viewer-relayed` at `800x600` and `1024x700`) to catch visual clipping or contrast regressions.
  - Keep physical hardware for 120 Hz ProMotion cadence, zero-copy GPU presentation, Wayland portals, and macOS `Plugged-In.app` checks.
