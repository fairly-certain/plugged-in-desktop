# Agent Guidelines for `plugged-in-desktop`

Workspace-wide rules (shared tree, Ohm builds, `sw` remote QA) live in `../AGENTS.md`; this file
holds only what is specific to this repo. `make check` is the full local gate.

## Canonical owners

| Concern | Owner | Check |
|---|---|---|
| Focus/peer resolution, io-fabric queue and panel model | `crates/plugged-in-desktop-io-fabric/src/` | `cargo test -p plugged-in-desktop-io-fabric` |
| Zero-copy video, YUV convert pool, wgpu recovery, keymap | `crates/plugged-in-desktop-surface/src/` | `cargo test -p plugged-in-desktop-surface` |
| Viewer/session lifecycle, seat commands, RAII guards | `src/receiver.rs`, `src/state.rs` | `make test` |
| Pinned git revs | `scripts/check-pins.py` | `make pins` |
| macOS bundle and signing contract | `scripts/check-codesign.py`, `scripts/install-macos.sh` | `make codesign` |
| clippy bans and their proof | `clippy.toml`, `lint/planted/check.sh` | `make lint-planted` |
| ast-grep rules and fixtures | `lint/ast-grep/*.yml`, `lint/ast-grep-tests/*-test.yml` | `make ast-grep` |

## Checks

```sh
make check        # pins, script tests, fmt, codesign, path-deps, ast-grep, lint-planted, deny, clippy, test
make qa-remote    # isolated Linux Rune UI QA (routing: ../AGENTS.md)
```

- `make lint-scopes` — every ast-grep `files:` glob matches a tracked file, and every rule has exactly one `*-test.yml`.
- `make path-deps` — no Cargo `path` dependency or `file://` git source leaves the checkout.
- `make lint-planted` — every `clippy.toml` disallowed-methods path fires on its planted call.
- `make deny` — `cargo deny check --deny advisory-not-detected --deny unnecessary-skip` (advisories, licences, bans, git sources; a stale `deny.toml` ignore/skip entry fails), plus a daily sweep in `advisory-schedule.yml`.

## Static guards and lifecycle invariants

- clippy bans `std::thread::sleep`, `std::thread::spawn`, `std::thread::Builder::spawn` and `std::process::Command::new` in production code. Use `Condvar`/channel wait timeouts, named threads with an explicit stop and join, and bounded subprocess helpers; mark a genuine home with `#[expect(clippy::disallowed_methods, reason = "home(...): ...")]`.
- RAII shutdown guards (`SeatPollGuard`, `WanHudGuard`, `IdleCursorGuard`, `DisconnectCleanupGuard`, `StartupGuard`, `ViewerWanHudExitGuard`, `IdleCursorExitGuard`) are `#[must_use]`. Construct `SessionHandle::_poll_guard` once with the shared latch; never overwrite a `*_guard` field, since dropping the previous guard trips shutdown immediately.
- Default to `handle.update_if(...)` so steady-state ticks return `false` and skip `view()` rebuilds. Suppress a genuine unconditional transition with `// ast-grep-ignore: no-unconditional-ui-update -- <why>`.
- Gate telemetry/HUD/waterfall rebuilds on rendered visibility (`!immersive_fullscreen && st.show_hud`, `st.waterfall.visible`); hidden or immersive ticks must cause zero `view()` rebuilds.
- `FocusSync::sync` dedupes on a borrowed `(focus_remote, peer_key)` and only allocates when the transition actually changes; `crates/plugged-in-desktop-io-fabric/tests/focus_alloc.rs` measures that with a counting global allocator (zero allocations over 100 unchanged ticks).

## Pins, 120 Hz and zero-copy

- Keep every `fairly-certain/plugged-in`, `fairly-certain/io-fabric` and `fairly-certain/rune` git dependency at one exact 40-char SHA matching `Cargo.lock`, with no `[patch.crates-io]` overrides. Run `python3 scripts/check-pins.py` after manifest edits.
- Never clamp negotiated receiver `max_fps` to `60`: `1..=120` is supported and `120` is advertised for seat offers.
- Preserve `CAFrameRateRange` 120 Hz ProMotion cadence on macOS (`present_call_to_vsync max <= 8.5 ms`).
- macOS zero-copy NV12/P010: validate `CVPixelBuffer` format family and dimensions before any fallback, pass `.with_color(color_info_for_frame(frame))`, and keep pooled fallbacks via `push_bytes_with_recycler`.
- `keycode_to_hid` must stay a `const fn`; `crates/plugged-in-desktop-surface/src/keymap.rs` pins that at compile time.
- Keep Linux and macOS warning-free; gate macOS-only RT tap helpers instead of leaving Linux `dead_code`.
- `--rune-trace-out <path.json>` (zero cost when omitted) dumps live Rune UI/GPU/`PresentWorker` spans; merge with `plugged-in-bench analyze-trace`.

## Installs and hooks

- macOS: `scripts/install-macos.sh` (`CODESIGN_IDENTITY` auto-detected), then `codesign --verify --deep --strict --verbose=2 /Applications/Plugged-In.app`.
- Linux: `make install` / `make install-dev` dispatch to `scripts/install-linux.sh --no-deps`.
- `make hooks` activates `.githooks` and refuses to overwrite a different `core.hooksPath` unless `FORCE=1`.
