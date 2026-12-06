# plugged-in-desktop

Standalone native desktop & mobile frontends wrapping [`plugged-in`](../plugged-in).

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

See [`../plugged-in-internal`](../plugged-in-internal) for full architecture specs, ADRs, and the phased implementation roadmap.
