# Interactive streaming across devices

Start with a Linux host and a Mac viewer in both desktop apps. Reverse the pair, then add a tablet and a phone. A person should see the pointer move immediately, see the correct remote response, read small text and keep control through a network change. Stop and revoke must work even when video stalls.

Plugged In owns capture, input, codecs, transport and shared interaction rules. The native viewers own display timing and gestures. Somewhere owns enrolment, grants, session cleanup and workspace operations. Keep separate QUIC connections for input and video. Preserve consent, view-only restrictions, key release, relay policy and one visible cursor. Keep tests free of real screen contents, typed text and credentials.

## Phase 1. Establish what the user sees

1. Keep the synthetic pixel-hover check in both dial directions. Verify the stimulus ID and highlighted zone, image fidelity, misses and telemetry completeness. Report test-card generation and GPU readback separately. A headless callback cannot measure display latency.
2. Run the same offline response target locally and through each viewer. Film the input marker and the viewer display together. Include Moonlight with Sunshine as an external comparison where supported. Match resolution, refresh, codec, bitrate, host workload and route. Record actual settings and builds. Use public documentation and black-box measurements only.
3. Correlate anonymous input and frame IDs across capture, encode, send, reassembly, decode, submission, GPU completion and display feedback. Use one viewer clock for round trips. Record clock-fit uncertainty for cross-device spans and leave unknowns empty. Check against the camera. Include startup failures, first useful frame, longest freeze during motion, stalled input and host release.

**Exit** when repeat runs on a real display have attributable latency distributions and explicit misses. Keep the synthetic and optical results separate. Initial targets are local pointer feedback within one refresh, LAN input to visible response under 25 ms P95, and under 20 ms P95 beyond a paired network round trip. Measure paired samples before taking percentiles. Treat targets as hypotheses. Do not compare last-mile jitter against an unrelated ping or subtract independent percentiles.

## Phase 2. Make the pointer local

First reproduce stale position echoes in Somewhere. Protect new local motion while respecting host shape, visibility, ownership and loss of control. Compare against Plugged In Desktop. Move the proven policy into the library for desktop and mobile, and use acknowledged input sequence numbers when available. Bound prediction when acknowledgements stop.

On Linux, carry PipeWire cursor metadata from the capture stream before conversion. Negotiate metadata only with a working consumer. Cover warm and cold starts, bitmap changes, hotspot, scaling, rotation and virtual displays. Keep embedded capture as a fallback. On macOS verify existing sampling across display changes. Never predict a successful click.

**Exit** when delayed or reordered packets cannot rewind the pointer during movement, an idle pointer converges, host takeover still works, and real Monitor and Sidecar each show one correctly placed pointer. Measure local response and remote hover independently.

## Phase 3. Bound the age of video

Instrument queue residence, oldest frame age, keyframe size, actual send time and recovery. Replay a slow decoder, a constrained uplink, burst loss and a clipboard transfer. Compare one change at a time against the current two-frame host channel, per-slice backpressure wait and eight-frame decode queue.

Try replacing stale work before encode, one deadline per frame, limiting encoder bursts, and presenting only the freshest decoded surface. Preserve HEVC references. After losing a required reference, resume at a decodable boundary and rate-limit keyframe requests. Compare immediate presentation with a one-frame jitter buffer.

**Exit** when P95 frame age and P99 stalls improve on a held-out congested route without worse input, corruption, missing actions, quality loss or slower recovery. Retain the current policy on inconclusive results.

## Phase 4. Adapt to the display and network

Negotiate 60, 90 and 120 Hz across source, encoder, signalling, decoder and display. Verify actual cadence on PipeWire and ScreenCaptureKit. Burst during motion, skip static work, favour crisp text after motion and match movie cadence. Compare resolution, bitrate and error correction under a shared bandwidth budget. Keep relay caps unless separately approved and measured.

Test direct LAN, direct WAN, forced relay and a physical Wi-Fi to cellular handover. Record the actual media carrier on each leg alongside loss, jitter and loaded RTT. Check wake, rebind, keyframe recovery, stop and revoke. Compare regional relay placement only where the route explains a measured problem.

**Exit** when each supported mode improves input or motion within the device's thermal and battery budget. Aim for a fresh visible frame within 250 ms of a viable replacement route. Also report total outage. Never count simulated route labels as a physical handover.

## Phase 5. Bring phones and tablets to parity

Use the existing iOS and Android probes on hardware. Test trackpad and direct touch, pinch zoom, stylus, external keyboard, rotation, backgrounding and reconnect. Record touch-to-pointer and touch-to-remote-response separately. Run sustained sessions on a high-refresh tablet and a constrained phone. Test mobile screen broadcast independently from viewing and control. Report OS limits and require explicit capture consent.

**Exit** when the same optical benchmark, readable-text check, revocation and no-stuck-input cases pass for each advertised device role. Publish unsupported combinations explicitly.

## Phase 6. Remove unnecessary round trips

Prototype a local terminal and file navigation backed by authorised Somewhere operations. Keep zoom, selection and editing local where possible. Measure a real coding task at high RTT against screen-only access. Keep remote command results, saves and conflicts authoritative. Explore AV1 and higher chroma fidelity only where text quality or bandwidth data justify the extra work.

**Exit** when the same task finishes faster with no false confirmations, lost edits or broadened grants.

## How to promote a change

Alternate baseline and candidate on the same device and route. Include typing, dragging, scrolling, terminal output, video and idle. Keep a second device or route out of tuning. Record all trials, including failures, CPU pressure, energy, image quality and actual delivered frames. Keep the existing PSNR, SSIM, input and recovery gates. Do not count lower latency obtained by discarding difficult samples. Keep raw recordings private.

## Progress, 12 December 2026

**Phase 1 started.** The [measurement guide](camera-latency.md) includes six successful Linux synthetic runs, six failed setup attempts and an offline camera target with a scorer. The browser check confirmed a primary press and Space each advance the counter once. No optical, WAN or Moonlight result is available yet. Keep the synthetic results as a diagnostic baseline only.

**Phase 2 started.** Somewhere Desktop now holds a visible overlay's local position during motion for 150 ms after each change. The latest host correction is applied on the next host sample or statistics tick after expiry. Cursor shape, hiding and ownership changes remain immediate. This is a timed approximation for separate cursors. It does not improve the embedded Linux pointer or establish a physical latency gain.

**Phase 2, Linux host.** The library now reads PipeWire cursor metadata on a second connection to the same authorised screen. Cold and prewarmed Monitor capture each produced an HEVC keyframe and a visible PICR packet on GNOME at 1920 × 1080. The embedded control produced a keyframe and a hidden PICR packet. All three kept DMA-BUF at the video source. Disabling PipeWire modules in the reader process exercised embedded recovery for both starts. This verifies the host. A virtual monitor, second compositor and optical response still need testing.

The first version forced the encoder onto ordinary raw video. Keep the DMA-BUF comparison in the Linux hardware check. The current viewer draws its standard pointer at the host click point. Exact Linux cursor artwork still requires embedded mode.

**Phase 2, Mac viewers.** [The paired checks](linux-mac-cursor-check.md) verified cursor ownership on both Mac viewers over direct Tailscale. Both kept decoding after a window became occluded. Require visibility and GPU completion evidence in the next comparison. Physical input latency remains unmeasured.

## What's Next

1. Keep the Mac viewer visible throughout each paired trial. Check one pointer on a Mac viewer in both apps, including dragging, hiding, scaling, rotation, monitor edges, virtual displays, revocation and host takeover. Repeat on a compositor without metadata. Record any second-reader cost in frame age, CPU and energy.
2. Alternate embedded and separated capture on the same physical rig locally, over direct LAN and through a verified relay. Include Mac-hosted overlay as a separate case. Pair optical recordings with per-attempt diagnostics. Measure pointer movement and remote hover independently.
3. Share the tested behaviour between viewers and mobile. Test delayed input acknowledgements beyond 150 ms and stationary host corrections before replacing the timer. Use the resulting traces to pick the first frame queuing experiment.
