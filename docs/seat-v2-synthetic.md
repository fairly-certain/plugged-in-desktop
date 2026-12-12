# Seat v2 synthetic lifecycle on Linux

Run in a Linux sandbox with the desktop build dependencies and working HEVC encode and decode support. Run one case at a time. The relay case needs an already running local iroh-relay. Replace the sample port with its listener port.

```sh
cargo build --locked --example seat_v2_synthetic
target/debug/examples/seat_v2_synthetic --direct
target/debug/examples/seat_v2_synthetic --require-relay http://127.0.0.1:3340
```

The example accepts a literal loopback IP and explicit port. Both seats use private temporary leases and in-process requests. OS capture and injection are disabled. The viewer asks for explicit view-only permission with the legacy input flag set, checks that input is disabled, then offers one synthetic pointer event to the viewer API. Subsequent frame metadata must report zero injected sequence numbers.

Direct mode exercises mutually pinned QUIC control and media. Relay mode removes both QUIC candidate lists and both iroh direct address lists before Seat commits the answer. It uses the pinned session library's iroh handshake. The current delegated viewer advertises its QUIC pins in the offer and creates its iroh identities at dial time. The host therefore has no pre-advertised viewer iroh identity pins.

The viewer and host report the live media carrier. The example checks the initial transport and samples both ends about every 20 ms for at least three seconds. Any observed direct promotion fails relay mode. Iroh can discover a direct path even without advertised candidates. Use an isolated network with direct UDP blocked if relay evidence is required. Sampling cannot rule out changes between observations or independently certify the control path.

A successful process exits zero and prints `seat_v2=ok`, the observed carrier, non-warmup decoded frame count and `presented=0`. The sink uses the default viewer decoder without a compositor. Success requires at least three additional decoded frames after the input probe, a viewer disconnect after host stop and empty session status on both seats. The lifecycle has a 40-second timeout plus cleanup.
