# Measure input to visible response

Use one camera clock. This test measures a remote application reacting to a press. It does not measure predicted pointer movement.

For a phone-only pilot, a parts list and a proposed automated test, see the [optical rig plan](optical-rig-plan.md).

1. Open [the offline target](../scripts/latency-target.html) on the host. It needs no server, saves nothing and reacts to a primary press or Space. Use a dedicated test desktop. Keep notifications and private pixels out of the shot.
2. Film a physical input indicator and the **viewer's** screen together at a known constant acquisition rate, preferably 240 fps or faster. Use a switch LED driven by the same contact as the input. If using a finger instead, report contact-to-display as an approximation in a separate run. Keep both markers on the same scan line where possible. Lock exposure and confirm no dropped or interpolated frames. Slow-motion playback rate is irrelevant.
3. Start at 0000. Make presses at irregular intervals of at least one second. Use one input type per recording. For a first check use 20 presses. For a tail comparison collect at least 100 per configuration and repeat. Do not mix warm-up, reconnect or failed starts into steady-state runs. Report those separately.
4. Record the first camera frame with the input marker on and the first showing the new polarity at a fixed patch away from the digits. Check the displayed counter for that transition. Use a consistent brightness threshold, for example halfway between the two states. Record the actual ID even if wrong. Leave both response columns blank for a miss. Keep every attempted press in order.
5. Score one recording at a time. This example is illustrative data.

```sh
cat > example.csv <<'CSV'
trial,input_frame,response_frame,displayed_id
1,100,106,0001
2,436,445,0002
CSV
uv run --no-project --python 3.14 scripts/score_camera.py example.csv --fps 240 --trials 2
```

The example gives a median of 25 ms and a nearest-rank P95 of 37.5 ms. A frame spans 4.17 ms at 240 fps. Allow roughly one camera frame of quantisation error in a difference, plus any uncalibrated sensor and scanout error. Same-frame markers do not prove zero latency. Exit 1 indicates missed or mismatched trials and suppresses latency percentiles. Exit 2 indicates invalid data. Retain the failure even if a repeat passes.

For each run, record client and host build, OS, device, capture mode, monitor refresh, resolution, codec, bitrate, pacing mode, connection and actual carrier, loaded RTT, camera settings and input method. Compare a local run with Plugged In, Somewhere and an independently installed Moonlight/Sunshine pair where available. Interleave order. Keep the same target, test rig and conditions. Label settings you cannot match. A local run is a reference, never a correction silently subtracted from the others.

## Linux synthetic baseline, 12 December 2026

The existing release benchmark (SHA-256 `bed2dd1e2ddeafba4bab0b52ca1fd3f5d833479ec445252db338a8e4f9d71c27`) ran in pinned loopback with synthetic input and the actual hardware codec. No live desktop was captured. Six setup attempts failed before a frame with the machine's default graphics libraries. GStreamer could not find the VA-API codec. The following process-local settings exposed it on this host. They do not change system configuration.

```sh
set -eu
out=$(mktemp -d)
export LD_LIBRARY_PATH=/usr/lib/x86_64-linux-gnu GST_REGISTRY="$out/registry.bin"
gst-inspect-1.0 vah265enc >/dev/null
gst-inspect-1.0 vah265dec >/dev/null
for run in 1 2 3; do
  for direction in viewer-dials-host host-dials-viewer; do
    "$BENCH" session-e2e --role loopback --pinned --direction "$direction" \
      --source synthetic --workload hover_to_highlight --pixel-hover \
      --duration-s 5 --hover-interval-ms 250 --readback-mode periodic_golden \
      --scorecard-out "$out/$run-$direction.json"
  done
done
```

Set `BENCH` to the release executable before running. The P95 below is input to matching decoded pixels in milliseconds. Each cell represents 20 stimuli. Direction refers to who opens the connection.

| Run | Viewer dials host | Host dials viewer |
| --- | ---: | ---: |
| 1 | 90.547 | 84.066 |
| 2 | 69.714 | 48.290 |
| 3 | 137.088 | 80.215 |

All 120 matched the correct ID and zone. All six image gates passed without telemetry gaps. The synthetic card generator and synchronous GPU readback add work. These are short, variable runs with uncontrolled host load. They establish neither physical presentation time nor an improvement over another build.
