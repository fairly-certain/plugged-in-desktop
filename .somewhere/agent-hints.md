# Agent Hints: `plugged-in-desktop`

- **Shared tree:** Run `git status -sb` first; stage explicit paths only. Never use `git add -A` or `git stash`.
- **Checks & builds:** Use `RUSTUP_TOOLCHAIN=ohm make check` locally (see workspace `AGENTS.md` and `Makefile` for Ohm vs stock-cargo release/CI rules and Linux `LD_LIBRARY_PATH` / `RUST_MIN_STACK`).
- **Pins & codesign:** Keep all `plugged-in` pins at one exact 40-char SHA matching `Cargo.lock`. Run `make pins codesign` after manifest/signing changes.
- **120 Hz invariant:** Never hard-clamp receiver `max_fps` to `60` (`1..=120` supported); keep `present_call_to_vsync max <= 8.5 ms` on 120 Hz displays.
- **Remote QA:** `make qa-remote` takes ~3–5 min cold (run in background; set `SOMEWHERE_DIR` from worktrees, `QA_INSTANCE=<provider>`, `QA_OUT=<dir>` optionally). Gate on `report.json` AT-SPI and geometry checks; treat screenshots (`viewer-relayed` at `800x600` and `1024x700`) as human/independent review evidence.
- **Installs:** Linux `make install` runs `./scripts/install-linux.sh --no-deps`. macOS auto-detects `CODESIGN_IDENTITY` (`../somewhere/tools/scripts/detect-codesign-identity.sh`) and verifies via `../plugged-in/scripts/check-macos-codesign-contract.py --verify-installed`.
- **Hooks:** `make hooks` sets `.githooks` (checks staged snapshot + staged `.rs` rustfmt only; use `FORCE=1` to override another `core.hooksPath`).
