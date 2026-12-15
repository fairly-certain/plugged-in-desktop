# plugged-in-desktop

> [!NOTE]
> **Very early alpha software.** `plugged-in-desktop` is in active development and is heavily tailored to the author's own setup and workflows while being made more general. Expect rough edges, breaking changes, and parts that assume a specific environment. Feedback, questions, and issues are very welcome.

Standalone native desktop & mobile frontends wrapping [`plugged-in`](https://github.com/fairly-certain/plugged-in) (`Apache-2.0`).

## Planned Frontends

1. **Desktop (macOS & Linux — Rune / `wgpu`):**
   - Thin menu-bar / system-tray shell over `plugged-in-core` (mirroring `somewhere-desktop`'s Rune architecture).
   - Visual peer topology canvas (drag monitors & phones into physical layout, live LAN/Tailscale/DERP transport badges, latency sparklines).
   - On-demand single-window & virtual-display (`CGVirtualDisplay` / Wayland headless output) viewer with zero-copy `IOSurface` / `DMA-BUF` → `wgpu` rendering.
   - Progressive macOS TCC onboarding checklist (Accessibility, Input Monitoring, Screen Recording only when needed).
2. **Mobile Companion (iOS SwiftUI & Android Kotlin via `plugged-in-uniffi` + C-ABI data plane):**
   - **120Hz Magic Trackpad** with native macOS/Linux scroll phases, gestures, and CoreHaptics.
   - **Context-Aware Macro & Voice Deck** (auto-switches per active desktop app, hold-to-talk Voice-to-Cursor dictation, Camera/Share-Sheet-to-Clipboard).
   - **Single-Window Coding & Agent Viewport** with crisp 1:1 DPI, 0 Mbps idle skipping, and dev keyboard bar (`Esc`, `Tab`, `Ctrl`, arrows, `Approve/Reject`).
   - **Biometric Auth Bridge** (FaceID / TouchID / Android `BiometricPrompt` for `sudo`, `ssh-agent`, and coding-agent approvals) + iOS Live Activities.

See [the private Plugged-In index](https://github.com/fairly-certain/fairly-certain-internal/tree/main/products/plugged-in) for full architecture specs, ADRs, and the phased implementation roadmap.

## Try computer sound from Linux to Mac

Connect to the Linux physical display from the Mac, for example through
Somewhere's **Devices** page. In the Linux app choose **Share sound**,
check the output name and choose **Allow once**. Every app and notification
on that output can be heard. The microphone stays off.

Choose **Play sound** in the Mac viewer within 90 seconds. With updated
viewers you can also ask first, then approve on Linux. **Cancel sound**
withdraws a pending request. **Retry sound** sends a fresh request after
a timeout. **Mute** affects local playback only.

**Stop sound** in the Linux permission window revokes sharing and leaves
video running. Reconnect for a fresh grant after Stop. Disconnecting or
replacing the share invalidates an open prompt. When the Linux seat is
idle you can still grant sound for the next approved share.

This preview needs a direct Quinn connection, the updated Linux agent,
PipeWire, `pw-record`, `pactl`, `stdbuf`, Zenity and Opus. The Mac
installer bundles and signs Homebrew Opus when available. On Linux,
`bash scripts/install-linux.sh` installs missing build dependencies
(`libpipewire-0.3-dev`, `pkg-config`, Wayland/X11 dev headers) and
installs `~/.local/bin/plugged-in-desktop`.

## Desktop fixture smoke test

Run from this checkout with existing debug binaries here and in the sibling
`somewhere-desktop` checkout. Use `--somewhere PATH` and `--plugged-in PATH`
to select other trusted Rune builds. Neither command builds the apps.

```sh
uv run --no-project --python 3.14 scripts/rune_smoke.py
uv run --no-project --python 3.14 python -B -m unittest discover -s scripts -p test_rune_smoke.py
```

Each stage opens a fresh 1200 × 800 headless scene and replays all preceding
taps using keys from the accessibility tree. Somewhere checks Devices, Sidecar
live, control paused and Stop. A mixed fixture checks that Monitor needs consent
while Sidecar can still open, including both accessible explanations. Plugged-In checks the relayed viewer, Peers &
Link sharing details and the return to the relayed viewer. These fixtures
exercise UI state only. They use no live backend or real input and do not
verify capture, network transport or remote cleanup.

An additional scene cancels a pending start and checks that both start actions return.

The `devices-host` scene opens a view-only return stream to the peer already
watching, checks the mirror warning and stops viewing while still sharing.

Expect fourteen JSON lines on stdout. Each includes `fixture_only`, `scene`,
`stage`, `status` and wall-clock `elapsed_ms` for the whole replay. Failures
include a fixed `error` code. Later stages in that scene are skipped. The other
scenes still run. Exit code 1 means a stage failed. Each process has a
20-second timeout (override with `--timeout 1` through `--timeout 300`).
The runner discards app logs and removes temporary trees and scripts.

## Reading host frame timings

For the Somewhere visible-window benchmark, run the trusted desktop binary
with `--host-frame-timings` and supply one exact session ID on stdin. The
existing seat permissions apply. The command emits only numeric host frame
IDs, source timestamps and available stage durations in microseconds. An
unavailable or mismatched session fails without falling back to another
session. No window opens. The source timestamp can be capture time when
the source has no presentation timestamp.

## Reading viewer diagnostics

The HUD reports the current session’s drop callbacks, recovered frames and
keyframe state. Several callbacks can refer to the same frame. Use
`metrics.viewer_drop_events` as a cumulative count and avoid summing the
`waterfall[].dropped_frames` snapshots. A zero count means the viewer had
a counter and received no callbacks.

The desktop flight export keeps the v1 envelope. Readers must accept JSON
`null` for unavailable measurements, including the frame drop percentage,
time to vsync and host-side stress counters. The stress preset describes
what the viewer requested. GPU time covers only the measured rendering step.

For a separate Linux check of the carrier, rebind and decoded pixels, see
[the synthetic Seat test](docs/seat-v2-synthetic.md).

See the [interactive streaming plan](docs/interactive-streaming-plan.md) for cross-device latency measurements, cursor behaviour and the release criteria for pacing changes.

Use the [camera test](docs/camera-latency.md) to compare physical displays. The same guide records the separate headless baseline.
