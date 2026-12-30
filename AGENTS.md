# Agent Guidelines for `plugged-in-desktop`

## Shared Working Tree & Orientation
- Run `git rev-parse --show-toplevel && git status -sb` before editing. Stage ONLY explicit paths you touched; never run `git add -A`, `git stash`, or revert another agent's dirty files.
- For stock-Cargo builds/tests/clippy, prefix commands with `env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR` (and pass a distinct `CARGO_TARGET_DIR` when parallel agents build in the same repo so they do not contend on the target lock).

## Static Guards & Lifecycle Invariants
- `clippy.toml` allows `unwrap` and `expect` in tests and bans `std::thread::sleep`, `std::thread::spawn`, and `std::process::Command::new` in production code (`bash lint/planted/check.sh` proves every entry fires). Use `Condvar`/channel wait timeouts, named `std::thread::Builder::new().name(...)` threads with explicit stop/join, and bounded subprocess helpers with status checks; annotate genuine existing homes with `#[expect(clippy::disallowed_methods, reason = "home(...): ...")]`.
- `make ast-grep` (run by `scripts/ast-grep.sh`, included in `make check` and CI `guards`) enforces `no-poll-guard-overwrite` and `no-unconditional-ui-update` with `--error=unused-suppression`.
- RAII shutdown guards (`SeatPollGuard`, `WanHudGuard`, `IdleCursorGuard`, `DisconnectCleanupGuard`, `StartupGuard`, `ViewerWanHudExitGuard`, `IdleCursorExitGuard`) are `#[must_use]`. Construct `SessionHandle::_poll_guard` once with the shared shutdown/stop latch; never overwrite any `*_guard` field, since dropping the previous guard trips shutdown immediately.
- Default to `handle.update_if(...)` so steady-state ticks return `false` and skip `view()` rebuilds; suppress genuine unconditional state transitions (disconnect, one-shot user commands) with `// ast-grep-ignore: no-unconditional-ui-update -- <why>`.
- Gate telemetry/HUD/waterfall rebuilds on rendered visibility (`!immersive_fullscreen && st.show_hud` / `st.waterfall.visible` on the Viewer tab); hidden HUD and immersive fullscreen steady-state ticks must trigger zero redundant `view()` rebuilds.

## Pin & Dependency Hygiene
- Keep every `fairly-certain/plugged-in`, `fairly-certain/io-fabric`, and `fairly-certain/rune` git dependency pinned to one exact 40-char SHA across all workspace manifests, matching `Cargo.lock` (no `[patch.crates-io]` overrides).
- Always run `python3 scripts/check-pins.py` and `python3 scripts/check-codesign.py` after updating manifests or signing scripts.

## 120 Hz ProMotion & Viewer Invariants
- Never hard-clamp negotiated receiver `max_fps` to `60` on seat offers or harness paths (`1..=120` is supported; `120` is advertised for seat offers).
- Preserve zero-copy GPU presentation and `CAFrameRateRange` 120 Hz ProMotion cadence on macOS (`present_call_to_vsync max <= 8.5 ms` on 120 Hz displays).
- macOS zero-copy NV12/P010 contract: validate `CVPixelBuffer` format family and dimensions before falling back to any renderer, pass `.with_color(color_info_for_frame(frame))`, and preserve pooled/recycled fallback buffers via `push_bytes_with_recycler`.
- Keep cross-platform compilation warning-free on both Linux and macOS (`RUSTUP_TOOLCHAIN=ohm make check` locally; see `../AGENTS.md` and `Makefile` for Ohm build-dir and stock-cargo release/CI rules). Gate macOS-only RT tap helpers cleanly instead of leaving Linux `dead_code` warnings.
- Pass `--rune-trace-out <path.json>` (zero cost when omitted) to dump live Rune UI/GPU/`PresentWorker` spans on exit, then merge with `plugged-in-bench analyze-trace <host.trace.jsonl> <viewer.trace.jsonl> --perfetto-out <merged.json> --rune-trace <path.json>`.

## Installs, Hooks & Signing
- **macOS:** Install `/Applications/Plugged-In.app` via `scripts/install-macos.sh` (`CODESIGN_IDENTITY` is auto-detected; override with `CODESIGN_IDENTITY="$(../somewhere/tools/scripts/detect-codesign-identity.sh)"` or `CODESIGN_IDENTITY="Apple Development: <your-signing-identity>"`), then verify with `codesign --verify --deep --strict --verbose=2 /Applications/Plugged-In.app` and `../plugged-in/scripts/check-macos-codesign-contract.py --verify-installed`.
- **Linux:** `make check` / `make clippy` / `make test` export `LD_LIBRARY_PATH` (only when `/usr/lib/x86_64-linux-gnu` exists) and `RUST_MIN_STACK=8388608`. `make install` / `make install-dev` dispatch to `./scripts/install-linux.sh --no-deps`.
- **Hooks:** Run `make hooks` to activate `.githooks` (`core.hooksPath=.githooks`; refuses to overwrite a different path unless `FORCE=1`) for fast pre-commit checks on the staged index snapshot (pins, codesign, and `rustfmt --edition 2024 --check` on staged `.rs` files only).

## Remote Desktop UI QA (Any `sw` Provider)
- After non-trivial UI, layout, narrow-window, modal, or harness changes, verify in an isolated Linux sandbox (Xvfb + openbox + lavapipe + MIT `cua-driver`) without touching the host display:
  - `make qa-remote` takes ~3–5 min cold; run it asynchronously / in background (defaults to `boat` `included_pool`; `daytona` with a 15m TTL is pre-approved as `payg` with credits when `boat` is full; ask before `modal` or other paid extras; set `SOMEWHERE_DIR=/path/to/somewhere` from linked worktrees; leave `QA_OUT` unset for a unique per-run temp dir).
  - Treat `report.json` (scene rendering, AT-SPI element assertions, and geometry audits) as the executable pass/fail oracle; pulled screenshots (including `viewer-relayed` at `800x600` and `1024x700`) serve as human or independent visual-review evidence rather than agent self-verification.
  - Keep physical hardware for 120 Hz ProMotion cadence, zero-copy GPU presentation, Wayland portals, and macOS `Plugged-In.app` checks.
