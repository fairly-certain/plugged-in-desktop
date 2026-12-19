# Agent Hints: `plugged-in-desktop`

- **Ohm builds:** Use `RUSTUP_TOOLCHAIN=ohm make check` (`Makefile` exports `CARGO_BUILD_BUILD_DIR=~/.cache/ohm-build-dir`) or plain `cargo +ohm <cmd>`. Keep stock `cargo` (`1.100.0`) for release installs and CI.
- **Shared tree:** Run `git status -sb` first; stage explicit paths only. Never use `git add -A` or `git stash`.
- **Linux env:** `Makefile` exports `LD_LIBRARY_PATH` (when `/usr/lib/x86_64-linux-gnu` exists) and `RUST_MIN_STACK=8388608`.
- **Pins & codesign:** Keep all `plugged-in` pins at one exact 40-char SHA matching `Cargo.lock`. Run `make pins codesign` after manifest/signing changes.
- **120 Hz invariant:** Never hard-clamp receiver `max_fps` to `60` (`1..=120` supported); keep `present_call_to_vsync max <= 8.5 ms` on 120 Hz displays.
- **Remote QA:** `make qa-remote` takes ~3–5 min cold (run in background; set `SOMEWHERE_DIR` from worktrees, `QA_INSTANCE=<provider>`, `QA_OUT=<dir>` optionally). Check `viewer-relayed` at `800x600` and `1024x700`.
- **Installs:** Linux `make install` runs `./scripts/install-linux.sh --no-deps`. macOS verifies via `../plugged-in/scripts/check-macos-codesign-contract.py --verify-installed`.
- **Hooks:** `make hooks` sets `.githooks` (checks staged snapshot + staged `.rs` rustfmt only; use `FORCE=1` to override another `core.hooksPath`).
