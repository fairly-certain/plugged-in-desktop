# Linux to Mac cursor checks, 12 December 2026

Both Mac viewers selected the requested cursor owner across 14 live monitor trials. In separate mode the host omitted the cursor and the UI enabled its overlay. In embedded mode the host included it and the UI suppressed its overlay. These checks cover state and video delivery. A camera is still needed to count visible pointers, verify click alignment and measure physical latency.

## Setup

- Linux ran the fast-profile session benchmark from Plugged In `77206ae` with a temporary harness to choose the cursor mode, use a view-only grant and disable injection. The already approved GNOME monitor displayed a full-screen moving ball at 1920 × 1080 with a 60 Hz source. Video used HEVC at a target of 20 Mbit/s.
- The Mac ran instrumented debug builds from Plugged In Desktop `3328242` and Somewhere Desktop `531a8bc`, both with the Mac checkout's library pin `3fb86fd`. Somewhere used the cursor state module from `5cb2371` for incoming updates. The harness connected the real viewer sinks and Rune surfaces to a pinned session instead of going through the normal pairing screens. It did not exercise the local motion predictor or production app packaging.
- The viewer dialled the host with separate pinned control and video connections. Host and viewer exchanged a short-lived grant through SSH. Each viewer reported direct Tailscale at the five-second check. Spot pings were 65–69 ms. No remote inputs were injected. Two extra synthetic runs checked setup and are excluded from the monitor results.

## What reached the GPU

The final four trials included macOS window visibility notifications. Each app ran separate then embedded. Counts include the entire log through shutdown. Match a decoded frame to a Metal completion by frame ID on the Mac clock. Use nearest-rank percentiles on matched frames only. Record unmatched frames separately. GPU completion precedes physical display scanout.

| Mac viewer | Cursor | Decoded | GPU completions | Decode to GPU P50 / P95 | Window |
| --- | --- | ---: | ---: | ---: | --- |
| Plugged In | Separate | 204 | 197 | 12.25 / 19.49 ms | Visible |
| Plugged In | Embedded | 217 | 116 | 11.86 / 19.23 ms | Became occluded |
| Somewhere | Separate | 204 | 38 | 10.02 / 18.81 ms | Became occluded |
| Somewhere | Embedded | 199 | 192 | 14.32 / 22.47 ms | Visible |

Plugged In reported its window occluded between decoded frames 124 and 125. The final GPU completion was frame 124. Somewhere reported occlusion between frames 40 and 41. Its final GPU completion was frame 39. In both cases the decoder continued to the end of the run. The reason for the visibility changes is unknown. Neither app has a fully visible pair in this block. Do not rank the modes by these percentiles.

## Earlier attempts

The first two Plugged In monitor trials recorded 205 separate and 224 embedded GPU callbacks at the five-second poll. Per-frame logging was added afterwards. The next eight monitor trials produced the following counts. Visibility notifications were unavailable for these attempts.

| Viewer | Cursor | Decoded / completed per trial |
| --- | --- | --- |
| Plugged In | Embedded | 206 / 0, 93 / 50 |
| Plugged In | Separate | 222 / 55, 186 / 180 |
| Somewhere | Embedded | 195 / 193, 26 / 25 |
| Somewhere | Separate | 188 / 139, 211 / 209 |

One Plugged In run decoded 206 frames with no recorded GPU completion. The subsequent runs waited for UI initialisation before the handshake. Host throughput also varied. In the 26-frame Somewhere run the host sent only 28 frames. Keep failed attempts and distinguish capture, network, decode and visibility before attributing a stall.

## Next comparison

1. Run each viewer on a dedicated, unobscured Mac display. Record window visibility, host frames sent, decoded IDs and completed IDs on every run. Mark occluded periods separately. Check that the first frame after uncovering is fresh.
2. Alternate viewer order and cursor modes. Keep the route and workload fixed. Use [the camera method](camera-latency.md) for a physical input indicator and viewer response in the same shot. Score actual remote response separately from local pointer feedback.
3. Include real pointer motion, takeover, hidden cursors, edge alignment, scale changes and a virtual display. Repeat with the packaged clients before changing defaults on the strength of a timing result.
