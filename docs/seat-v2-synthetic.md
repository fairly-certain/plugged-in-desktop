# Seat v2 synthetic lifecycle on Linux

Run on Linux with the desktop build dependencies, HEVC encode and decode support and a Vulkan adapter. Use Rust 1.100.0. Run one case at a time.

```sh
cargo build --locked --example seat_v2_synthetic
target/debug/examples/seat_v2_synthetic --direct
scripts/seat_relay_smoke.sh
```

The example accepts a literal loopback IP and explicit port. Both seats use private temporary leases and in-process requests. OS capture and injection are disabled. The viewer asks for explicit view-only permission with the legacy input flag set, checks that input is disabled, then offers one synthetic pointer event to the viewer API. Subsequent frame metadata must report zero injected sequence numbers.

Direct mode exercises mutually pinned QUIC control and media. Relay mode removes both QUIC candidate lists and both iroh direct address lists before Seat commits the answer. It uses the pinned session library's iroh handshake. The current delegated viewer advertises its QUIC pins in the offer and creates its iroh identities at dial time. The host therefore has no pre-advertised viewer iroh identity pins.

The viewer and host report the live media carrier. The example checks the initial transport and samples both ends about every 20 ms for at least three seconds. Any observed direct promotion fails relay mode. Iroh can discover a direct path even without advertised candidates. Use an isolated network with direct UDP blocked if relay evidence is required. Sampling cannot rule out changes between observations or independently certify the control path.

The relay script uses an unprivileged user and network namespace with only loopback up. It blocks UDP inside that namespace, starts a local HTTP relay, runs the probe and stops the relay on exit. It requires unshare, ip, ss, nft and iroh-relay (tested with 1.6.0). Pass alternate probe and relay binary paths as its first and second arguments. If user namespaces are disabled the script fails. Leave the host firewall unchanged.

When using your own isolated listener, run `target/debug/examples/seat_v2_synthetic --require-relay http://127.0.0.1:3340`. The probe renders the first non-warmup card and a later keyframe to an offscreen GPU texture. Both 16-bit pixel barcodes must match the corresponding frame IDs. About 900 ms into observation the viewer receives simulated route, interface and wake notifications. They must produce one successful combined rebind. The viewer then requests a keyframe and requires a newer sample. The reported `fresh_keyframe_ms` runs from the first simulated notification through GPU readback and barcode verification. It includes the coalescing delay. The actual network path stays fixed. A periodic keyframe could also satisfy the check. This exercises recovery ordering without proving which request caused the frame or physical display scanout.

After shutdown the probe prints a `synthetic_colour.v1` JSON record. It compares the original RGBA reference against uncompressed NV12 on CPU and GPU, the decoded frame at its declared range and the same frame at the alternate BT.709 range. The alternate result is diagnostic only. The probe never chooses a range based on the scores. Use the core benchmark to enforce image quality.

Exit zero and `seat_v2=ok` require both readbacks, at least three further decoded frames and input metadata samples after the view-only input probe, viewer disconnect after host stop and empty session status on both seats. The lifecycle has a 40-second timeout plus cleanup. This uses two in-process Seat services, with no federation daemon or real display capture.
