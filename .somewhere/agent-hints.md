# Agent Hints: `plugged-in-desktop`

- **Local Rust builds (Ohm):** Use `CARGO="cargo +ohm" make check` (or `RUSTUP_TOOLCHAIN=ohm make check`) for dev loops; keep stock `cargo` (`1.100.0`) for release installs and CI.
- **Linux env vars:** `make check`, `make clippy`, and `make test` automatically export `LD_LIBRARY_PATH` (adding `/usr/lib/x86_64-linux-gnu` while preserving existing entries) and `RUST_MIN_STACK=8388608` on Linux.
- **Pin & codesign hygiene:** Run `make pins codesign` after manifest or signing script changes. Keep all `plugged-in` pins at one exact 40-char SHA matching `Cargo.lock`.
- **120 Hz ProMotion invariant:** Never hard-clamp negotiated receiver `max_fps` to `60` (`1..=120` supported); preserve zero-copy GPU presentation and `CAFrameRateRange` 120 Hz cadence (`present_call_to_vsync max <= 8.5 ms`).
- **Remote UI QA:** Run `make qa-remote` (override with `QA_INSTANCE=<provider> QA_OUT=/tmp/pi-qa make qa-remote`; check `sw provider list`). Inspect screenshots in `QA_OUT`, especially `viewer-relayed` at `800x600` and `1024x700`.
- **Linux install:** Use `./scripts/install-linux.sh --no-deps` after `make check` passes.
- **macOS signing:** Use `scripts/install-macos.sh` and verify with `../plugged-in/scripts/check-macos-codesign-contract.py --verify-installed`.
- **Pre-commit hooks:** Run `make hooks` once to activate `.githooks` (`core.hooksPath=.githooks`).
