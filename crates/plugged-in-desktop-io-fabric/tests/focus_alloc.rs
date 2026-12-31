//! Allocation proof for [`FocusSync::sync`]: an unchanged seat-focus transition must return
//! `None` without touching the heap, because steady-state ticks arrive on every seat update.
//!
//! This is an integration test so the counting `#[global_allocator]` is confined to this test
//! binary; the crate itself keeps `unsafe_code = "forbid"` (the allocator comes from
//! `stats_alloc`, so no `unsafe impl GlobalAlloc` is written here).
//!
//! Everything runs in a single `#[test]` on purpose: sibling test threads would allocate inside
//! the measured region and make the count meaningless.

use io_fabric_protocol::{
    CapabilityManifest, DaemonStatus, IPC_PROTOCOL_VERSION, OsKind, PeerId, PeerLinkSnapshot,
    PeerLinkState,
};
use plugged_in_desktop_io_fabric::{FocusSync, FocusSyncTarget};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};
use std::alloc::System;
use std::collections::BTreeMap;

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

/// Unchanged seat ticks measured in the region.
const TICKS: usize = 100;

fn manifest(peer_id: &str) -> CapabilityManifest {
    CapabilityManifest {
        peer_id: PeerId::new(peer_id).expect("valid peer id"),
        hostname: peer_id.to_owned(),
        os: OsKind::MacOs,
        endpoints: Vec::new(),
        bluetooth_devices: Vec::new(),
    }
}

fn status_with_peer(local: &str, peer: &str) -> DaemonStatus {
    let local_manifest = manifest(local);
    DaemonStatus {
        protocol_version: IPC_PROTOCOL_VERSION,
        local_fingerprint: "0".repeat(64),
        listen_addr: "0.0.0.0:45454".to_owned(),
        focused_peer: local_manifest.peer_id.clone(),
        local_manifest,
        peers: vec![PeerLinkSnapshot {
            peer_id: PeerId::new(peer).expect("valid peer id"),
            remote_addr: "192.168.0.10:45454".to_owned(),
            fingerprint: None,
            state: PeerLinkState::Connected,
            rtt_ms: Some(5),
            tx_packets: 10,
            rx_packets: 10,
            audio_queued_frames: 0,
            audio_underruns: 0,
            audio_overruns: 0,
            audio_deadman: 0,
            mic_queued_frames: 0,
            mic_underruns: 0,
            mic_deadman: 0,
            gain_tenths_db: 0,
            reordered_recovered: 0,
            fec_recovered: 0,
            plc_concealed: 0,
            dtx_suppressed_frames: 0,
            active_profile: "LAN PCM".to_owned(),
            fec_enabled: false,
            remote_output_latency_ms: 0,
            remote_manifest: None,
        }],
        trusted_peers: Vec::new(),
        rules: Vec::new(),
        pinned_rules: BTreeMap::new(),
        active_call_clients: Vec::new(),
        active_leases: Vec::new(),
        suspended_audio: Vec::new(),
    }
}

#[test]
fn steady_state_focus_sync_ticks_do_not_allocate() {
    let status = status_with_peer("local", "mac");
    let mac = PeerId::new("mac").expect("valid peer id");

    // Positive control: prove the global allocator really is instrumented, so a zero count
    // below cannot come from a counting allocator that was never installed.
    let control = Region::new(GLOBAL);
    let control_alloc = String::from("x");
    let control_stats = control.change();
    assert!(
        control_stats.allocations > 0,
        "counting allocator saw no allocation for String::from(\"x\"): {control_stats:?}"
    );
    drop(control_alloc);

    // Each tick borrows an equal-but-distinct label buffer, exactly as the seat thread does.
    let label = String::from("mac");
    let target = FocusSyncTarget {
        focus_remote: true,
        peer_label: label.as_str(),
        peer_daemon_id: Some("   "),
    };

    let mut sync = FocusSync::default();
    // Priming tick resolves the peer and caches `(true, "mac")`; that one legitimately allocates.
    assert_eq!(
        sync.sync(true, Some(target), Some(&status), false),
        Some(mac)
    );
    let cached = sync.last().cloned();
    assert_eq!(cached, Some((true, "mac".to_owned())));

    let region = Region::new(GLOBAL);
    for _ in 0..TICKS {
        assert_eq!(sync.sync(true, Some(target), Some(&status), false), None);
        // A missing status must not disturb the cache either, and must not allocate.
        assert_eq!(sync.sync(true, Some(target), None, false), None);
    }
    let steady = region.change();

    assert_eq!(
        steady.allocations, 0,
        "unchanged FocusSync::sync ticks allocated {} times over {TICKS} ticks ({} bytes): \
         the borrowed peer-key comparison regressed to an owned key",
        steady.allocations, steady.bytes_allocated
    );
    assert_eq!(steady.reallocations, 0, "{steady:?}");
    assert_eq!(sync.last().cloned(), cached);
}
