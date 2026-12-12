# Seat v2 synthetic lifecycle on Linux

Run on Linux with the desktop build dependencies, HEVC encode and decode support and a Vulkan adapter. Use Rust 1.100.0. Run one case at a time.

```sh
cargo test --locked --example seat_v2_synthetic
cargo build --locked --example seat_v2_synthetic
target/debug/examples/seat_v2_synthetic --direct
scripts/seat_relay_smoke.sh
```

The example accepts a literal loopback IP and explicit port. Both seats use private temporary leases and in-process requests. OS capture and injection are disabled. The viewer asks for explicit view-only permission with the legacy input flag set, checks that input is disabled, then offers one synthetic pointer event to the viewer API. Subsequent frame metadata must report zero injected sequence numbers.

Direct mode exercises mutually pinned QUIC control and media. Relay mode removes both QUIC candidate lists and both iroh direct address lists before Seat commits the answer. It uses the pinned session library's iroh handshake. The current delegated viewer advertises its QUIC pins in the offer and creates its iroh identities at dial time. The host therefore has no pre-advertised viewer iroh identity pins.

The viewer and host report the live media carrier. The example checks the initial transport and samples both ends about every 20 ms for at least three seconds. Any observed direct promotion fails relay mode. Iroh can discover a direct path even without advertised candidates. Use an isolated network with direct UDP blocked if relay evidence is required. Sampling cannot rule out changes between observations or independently certify the control path.

The relay script uses an unprivileged user and network namespace with only loopback up. It blocks UDP inside that namespace, starts a local HTTP relay, runs the probe and stops the relay on exit. It requires unshare, ip, ss, nft and iroh-relay (tested with 1.6.0). Pass alternate probe and relay binary paths as its first and second arguments. If user namespaces are disabled the script fails. Leave the host firewall unchanged.

When using your own isolated listener, run `target/debug/examples/seat_v2_synthetic --require-relay http://127.0.0.1:3340`.

## Recovery evidence

The probe renders the first non-warmup card and a later keyframe to an offscreen GPU texture. Both 16-bit pixel barcodes must match the corresponding frame IDs. About 900 ms into observation the viewer receives two identical simulated route notifications, an interface change and a wake notification. They must produce exactly one successful combined rebind.

After that notice the viewer requests a keyframe and records the media clock and highest decoded ID. Recovery requires a higher ID **and** a host capture timestamp strictly after the request returned. A buffered frame with a newer ID cannot pass. Both seats share one process and monotonic clock.

Each successful run prints one `synthetic_recovery.v1` JSON record for its viewer. Match `frame` to the colour record and check that it exceeds `request_after_frame`. All `notice_to_*` times start immediately before the first simulated route notification.

| Field | End point |
| --- | --- |
| `notice_to_rebind_us` | Viewer receives the successful rebind notice, including coalescing |
| `notice_to_request_us` | Viewer records the clock after requesting a keyframe |
| `notice_to_capture_us` | Synthetic host timestamps the recovery frame |
| `notice_to_decoded_keyframe_us` | Decoder finishes that frame, before offscreen rendering |
| `notice_to_verified_keyframe_us` | GPU readback and barcode verification finish |

`reported_rebind_ms` is the duration printed by the session library in its rebind notice, rounded to tenths of a millisecond. It excludes the wait for coalescing. The summary retains `fresh_keyframe_ms` as whole milliseconds through barcode verification. After joining the viewer the probe checks that late route and wake notifications reach no listeners.

The network path stays fixed. A periodic keyframe can pass. These measurements establish ordering only. They cannot prove that the request caused the frame, that a physical handover occurred or that a display showed the frame.

## Steady measurements

After observing the verified recovery frame, the probe allows 500 ms to settle and measures five seconds while continuing the route checks. Read the `synthetic_steady.v1` JSON record alongside the exit status. Each distribution gives a count, nearest-rank p05, p50, p95, p99 and maximum. Empty distributions have null values. With few samples p99 can simply be the maximum.

| Field | Measurement |
| --- | --- |
| `capture_to_decode_us` | Synthetic source through decoder completion. The pinned Linux host sets capture and source time together after generating the card, immediately before encoding. |
| `decode_interval_us` | Time between consecutive accepted decode completions, including gaps |
| `decoded_fps` | Accepted frames per 250 ms bin multiplied by four, including empty bins. `mean_decoded_fps` covers the full window. |
| `control_rtt_us` | Existing control probes from viewer send to viewer receive, both within the window. No peer clock enters this calculation. |

Only non-warmup frames with capture, decode and callback inside the window qualify. Frame IDs and both timestamps must advance. The record counts rejected frames and control replies observed inside the window. Fewer than three accepted frames or overflow of the fixed limits (4,096 frames or 128 replies) fails the probe. Missing RTT samples alone do not fail it.

Both seats run in one process. The steady callbacks skip rendering and GPU readback, so the core may count those frames as unpresented. These numbers describe local synthetic decode throughput and timing only. They cannot establish physical display latency, WAN performance or maximum capacity.

## Quality and lifecycle gates

The example tests run without a GPU or relay. Both live commands enforce the same quality gate. After shutdown the probe scores the original GPU pixels from the first card and the recovery keyframe against their respective RGBA references. Each must have RGB PSNR ≥ 38 dB, luma SSIM ≥ 0.97, a matching barcode and a maximum absolute RGB channel error of 8/255 at the eight colour-bar centres. SSIM follows the core benchmark’s `compare_golden_pair` definition. It averages complete, non-overlapping 8×8 blocks of BT.709 luma with sample variance and covariance.

Read `first_decoded_gpu` and `decoded_gpu` in the `synthetic_colour.v1` JSON record for the two live scores. The `frame` field identifies the recovery keyframe. Its uncompressed NV12 CPU and GPU conversions and alternate BT.709 range render are diagnostics only. They cannot change `quality_passed` or select a production range. A failed score prints the record with `quality_passed=false` and exits non-zero. Earlier failures such as a bad live barcode can stop the run before the record appears.

Exit zero and `seat_v2=ok` require both readbacks to pass, at least three further decoded frames and input metadata samples after the view-only input probe, viewer disconnect after host stop and empty session status on both seats. The lifecycle has a 40-second timeout plus cleanup. This uses two in-process Seat services, with no federation daemon or real display capture.
