//! Pure focus-peer resolution mapping KVM/desktop labels to `io-fabric` [`PeerId`]s.

use io_fabric_protocol::{DaemonStatus, PeerId};

/// Resolve the target [`PeerId`] when focus moves between the local machine and a remote peer.
///
/// Resolution order when `focus_remote` is `true`:
/// 1. Exact case-insensitive match against connected `status.peers` (`peer_id` or
///    `remote_manifest.peer_id`).
/// 2. Normalised slug match against connected `status.peers` (`peer_id`,
///    `remote_manifest.peer_id`, and `remote_manifest.hostname`). Candidates containing `'('`
///    also contribute the trimmed prefix before `'('`, and trailing `".local"` is stripped.
/// 3. Normalised slug match against `status.trusted_peers` (`label`). When matched, prefers a
///    connected peer with the same `fingerprint`, otherwise returns `PeerId::new(label).ok()`.
/// 4. Sole connected peer fallback when `status.peers.len() == 1`.
/// 5. Otherwise `None`.
#[must_use]
pub fn resolve_focus_peer_id(
    status: &DaemonStatus,
    focus_remote: bool,
    kvm_label: Option<&str>,
    peer_daemon_id: Option<&str>,
) -> Option<PeerId> {
    if !focus_remote {
        return Some(status.local_manifest.peer_id.clone());
    }

    let candidates: Vec<&str> = [kvm_label, peer_daemon_id]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    // 1. Exact case-insensitive match against connected peers.
    for cand in &candidates {
        if let Some(peer) = status.peers.iter().find(|p| {
            p.peer_id.as_str().eq_ignore_ascii_case(cand)
                || p.remote_manifest
                    .as_ref()
                    .is_some_and(|m| m.peer_id.as_str().eq_ignore_ascii_case(cand))
        }) {
            return Some(peer.peer_id.clone());
        }
    }

    let mut slugs: Vec<String> = Vec::new();
    for cand in &candidates {
        if let Some((prefix, _)) = cand.split_once('(') {
            let prefix_slug = normalize_slug(prefix);
            if !prefix_slug.is_empty() && !slugs.contains(&prefix_slug) {
                slugs.push(prefix_slug);
            }
        }
        let full_slug = normalize_slug(cand);
        if !full_slug.is_empty() && !slugs.contains(&full_slug) {
            slugs.push(full_slug);
        }
    }

    // 2. Normalised slug match against connected peers.
    for slug in &slugs {
        if let Some(peer) = status.peers.iter().find(|p| {
            normalize_slug(p.peer_id.as_str()) == *slug
                || p.remote_manifest.as_ref().is_some_and(|m| {
                    normalize_slug(m.peer_id.as_str()) == *slug
                        || normalize_slug(&m.hostname) == *slug
                })
        }) {
            return Some(peer.peer_id.clone());
        }
    }

    // 3. Normalised slug match against trusted peers.
    for slug in &slugs {
        if let Some(tp) = status
            .trusted_peers
            .iter()
            .find(|tp| normalize_slug(&tp.label) == *slug)
        {
            if let Some(peer) = status
                .peers
                .iter()
                .find(|p| p.fingerprint.as_deref() == Some(tp.fingerprint.as_str()))
            {
                return Some(peer.peer_id.clone());
            }
            if let Ok(pid) = PeerId::new(tp.label.clone()) {
                return Some(pid);
            }
        }
    }

    // 4. Sole connected peer fallback.
    if status.peers.len() == 1 {
        return Some(status.peers[0].peer_id.clone());
    }

    // 5. Ambiguous or no peers available.
    None
}

fn strip_local_suffix(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some((prefix, suffix)) = trimmed.rsplit_once('.')
        && suffix.eq_ignore_ascii_case("local")
    {
        return prefix;
    }
    trimmed
}

/// Active seat-focus target supplied to [`FocusSync::sync`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FocusSyncTarget<'a> {
    pub focus_remote: bool,
    pub peer_label: &'a str,
    pub peer_daemon_id: Option<&'a str>,
}

/// Pure deduplication state for propagating KVM seat focus into `io-fabric`.
///
/// Tracks the last `(focus_remote, peer_key)` transition accepted so repeated seat updates do not
/// issue redundant `FocusPeer` RPCs. Cleared when follow-focus is disabled, no seat session is
/// active, the seat protocol becomes incompatible, or a focus RPC fails.
#[derive(Clone, Debug, Default)]
pub struct FocusSync {
    last: Option<(bool, String)>,
}

impl FocusSync {
    /// Clear the cached transition, forcing the next sync to evaluate a fresh RPC decision.
    pub fn clear(&mut self) {
        self.last = None;
    }

    /// Last accepted `(focus_remote, peer_key)` transition, if any.
    #[must_use]
    pub fn last(&self) -> Option<&(bool, String)> {
        self.last.as_ref()
    }

    /// Whether no transition is currently cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.last.is_none()
    }

    /// Resolve the next focus [`PeerId`] to dispatch, updating the cached transition.
    ///
    /// Returns `Some(peer_id)` only when a `FocusPeer` RPC should be sent. Returns `None` when
    /// follow-focus is disabled, there is no active seat target, no daemon status is available, the
    /// transition is unchanged, resolution failed, or the initial sync can safely skip a redundant
    /// RPC because the daemon already focuses that peer.
    pub fn sync(
        &mut self,
        follow_mouse_focus: bool,
        target: Option<FocusSyncTarget<'_>>,
        status: Option<&DaemonStatus>,
        force: bool,
    ) -> Option<PeerId> {
        if !follow_mouse_focus {
            self.last = None;
            return None;
        }
        let Some(target) = target else {
            self.last = None;
            return None;
        };
        let peer_key = target
            .peer_daemon_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(target.peer_label);
        // Compare the borrowed transition before allocating: steady-state ticks are the common
        // case and must not build a throwaway `String` per seat update.
        let unchanged = !force
            && self
                .last
                .as_ref()
                .is_some_and(|(remote, key)| *remote == target.focus_remote && key == peer_key);
        if unchanged {
            return None;
        }
        let status = status?;
        let peer_id = resolve_focus_peer_id(
            status,
            target.focus_remote,
            Some(target.peer_label),
            target.peer_daemon_id,
        )?;
        let was_unsynced = self.last.is_none();
        self.last = Some((target.focus_remote, peer_key.to_owned()));
        // Only suppress a redundant RPC on initial sync when no prior FocusPeer could be in flight.
        if !force && was_unsynced && status.focused_peer == peer_id {
            return None;
        }
        Some(peer_id)
    }
}

impl PartialEq for FocusSync {
    fn eq(&self, other: &Self) -> bool {
        self.last == other.last
    }
}

impl Eq for FocusSync {}

impl PartialEq<Option<(bool, String)>> for FocusSync {
    fn eq(&self, other: &Option<(bool, String)>) -> bool {
        &self.last == other
    }
}

impl PartialEq<FocusSync> for Option<(bool, String)> {
    fn eq(&self, other: &FocusSync) -> bool {
        self == &other.last
    }
}

pub(crate) fn normalize_slug(raw: &str) -> String {
    let base = strip_local_suffix(raw);
    let mut out = String::with_capacity(base.len());
    let mut prev_dash = false;
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use io_fabric_protocol::{
        CapabilityManifest, IPC_PROTOCOL_VERSION, OsKind, PeerLinkSnapshot, PeerLinkState,
        TrustedPeerRecord,
    };
    use std::collections::BTreeMap;

    fn make_manifest(peer_id: &str, hostname: &str, os: OsKind) -> CapabilityManifest {
        CapabilityManifest {
            peer_id: PeerId::new(peer_id).expect("valid peer id"),
            hostname: hostname.to_owned(),
            os,
            endpoints: Vec::new(),
            bluetooth_devices: Vec::new(),
        }
    }

    fn make_peer(
        peer_id: &str,
        fingerprint: Option<&str>,
        manifest: Option<CapabilityManifest>,
    ) -> PeerLinkSnapshot {
        PeerLinkSnapshot {
            peer_id: PeerId::new(peer_id).expect("valid peer id"),
            remote_addr: "192.168.0.10:45454".to_owned(),
            fingerprint: fingerprint.map(str::to_owned),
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
            remote_manifest: manifest,
        }
    }

    fn make_status(
        local_id: &str,
        peers: Vec<PeerLinkSnapshot>,
        trusted_peers: Vec<TrustedPeerRecord>,
    ) -> DaemonStatus {
        let local_manifest = make_manifest(local_id, local_id, OsKind::MacOs);
        DaemonStatus {
            protocol_version: IPC_PROTOCOL_VERSION,
            local_fingerprint: "0".repeat(64),
            listen_addr: "0.0.0.0:45454".to_owned(),
            focused_peer: local_manifest.peer_id.clone(),
            local_manifest,
            peers,
            trusted_peers,
            rules: Vec::new(),
            pinned_rules: BTreeMap::new(),
            active_call_clients: Vec::new(),
            active_leases: Vec::new(),
            suspended_audio: Vec::new(),
        }
    }

    #[test]
    fn local_focus_returns_local_peer_id() {
        let status = make_status("mac", vec![make_peer("linux", None, None)], Vec::new());
        let resolved = resolve_focus_peer_id(&status, false, Some("linux"), Some("linux"));
        assert_eq!(resolved, Some(PeerId::new("mac").expect("valid peer id")));
    }

    #[test]
    fn exact_case_insensitive_match_on_peer_id_and_manifest_peer_id() {
        let p1 = make_peer(
            "linux-desk",
            None,
            Some(make_manifest(
                "linux-desk-node",
                "desk.local",
                OsKind::Linux,
            )),
        );
        let p2 = make_peer(
            "studio-mac",
            None,
            Some(make_manifest("studio-main", "Studio.local", OsKind::MacOs)),
        );
        let status = make_status("local", vec![p1, p2], Vec::new());

        assert_eq!(
            resolve_focus_peer_id(&status, true, Some("  LINUX-DESK  "), None),
            Some(PeerId::new("linux-desk").expect("valid peer id"))
        );
        assert_eq!(
            resolve_focus_peer_id(&status, true, None, Some("STUDIO-MAIN")),
            Some(PeerId::new("studio-mac").expect("valid peer id"))
        );
    }

    #[test]
    fn slug_match_handles_parenthetical_label_and_local_hostname() {
        let p1 = make_peer(
            "maybe",
            None,
            Some(make_manifest(
                "maybe",
                "actuallymaybe-linux.local",
                OsKind::Linux,
            )),
        );
        let p2 = make_peer(
            "mac-pro",
            None,
            Some(make_manifest(
                "mac-pro",
                "Micheals-MacBook-Pro.local",
                OsKind::MacOs,
            )),
        );
        let status = make_status("local", vec![p1, p2], Vec::new());

        assert_eq!(
            resolve_focus_peer_id(&status, true, Some("maybe (Ubuntu GNOME Wayland)"), None),
            Some(PeerId::new("maybe").expect("valid peer id"))
        );
        assert_eq!(
            resolve_focus_peer_id(&status, true, Some("actuallymaybe_linux"), None),
            Some(PeerId::new("maybe").expect("valid peer id"))
        );
        assert_eq!(
            resolve_focus_peer_id(&status, true, Some("micheals-macbook-pro"), None),
            Some(PeerId::new("mac-pro").expect("valid peer id"))
        );
        assert_eq!(
            resolve_focus_peer_id(&status, true, Some("Micheals-MacBook-Pro.LOCAL"), None),
            Some(PeerId::new("mac-pro").expect("valid peer id"))
        );
    }

    #[test]
    fn trusted_peer_slug_match_prefers_connected_peer_with_same_fingerprint() {
        let fp = "a".repeat(64);
        let p1 = make_peer("node-alpha", Some(&fp), None);
        let p2 = make_peer("node-beta", Some(&"b".repeat(64)), None);
        let trusted = vec![
            TrustedPeerRecord {
                label: "Work Mac".to_owned(),
                fingerprint: fp,
                default_addr: Some("192.168.0.20:45454".to_owned()),
            },
            TrustedPeerRecord {
                label: "offline-box".to_owned(),
                fingerprint: "c".repeat(64),
                default_addr: Some("192.168.0.30:45454".to_owned()),
            },
        ];
        let status = make_status("local", vec![p1, p2], trusted);

        assert_eq!(
            resolve_focus_peer_id(&status, true, Some("work-mac"), None),
            Some(PeerId::new("node-alpha").expect("valid peer id"))
        );
        assert_eq!(
            resolve_focus_peer_id(&status, true, Some("Offline Box (Lab)"), None),
            Some(PeerId::new("offline-box").expect("valid peer id"))
        );
    }

    #[test]
    fn sole_connected_peer_fallback_and_ambiguous_none() {
        let sole_status = make_status(
            "local",
            vec![make_peer("only-peer", None, None)],
            Vec::new(),
        );
        assert_eq!(
            resolve_focus_peer_id(&sole_status, true, Some("unrecognized"), None),
            Some(PeerId::new("only-peer").expect("valid peer id"))
        );
        assert_eq!(
            resolve_focus_peer_id(&sole_status, true, None, None),
            Some(PeerId::new("only-peer").expect("valid peer id"))
        );

        let multi_status = make_status(
            "local",
            vec![
                make_peer("peer-a", None, None),
                make_peer("peer-b", None, None),
            ],
            Vec::new(),
        );
        assert_eq!(
            resolve_focus_peer_id(&multi_status, true, Some("unknown"), None),
            None
        );

        let empty_status = make_status("local", Vec::new(), Vec::new());
        assert_eq!(
            resolve_focus_peer_id(&empty_status, true, Some("unknown"), None),
            None
        );
    }

    #[test]
    fn focus_sync_dedupes_transitions_and_skips_redundant_initial_rpc() {
        let mac = PeerId::new("mac").expect("valid peer id");
        let local = PeerId::new("local").expect("valid peer id");
        let status = make_status("local", vec![make_peer("mac", None, None)], Vec::new());
        let remote_target = FocusSyncTarget {
            focus_remote: true,
            peer_label: "mac",
            peer_daemon_id: Some("  dmn_mac  "),
        };
        let local_target = FocusSyncTarget {
            focus_remote: false,
            peer_label: "mac",
            peer_daemon_id: Some("dmn_mac"),
        };
        let mut sync = FocusSync::default();

        // Disabled clears state and emits nothing.
        assert_eq!(
            sync.sync(false, Some(remote_target), Some(&status), false),
            None
        );
        assert!(sync.is_empty());

        // Enabled resolves remote target, trimming daemon id for the dedupe key.
        assert_eq!(
            sync.sync(true, Some(remote_target), Some(&status), false),
            Some(mac.clone())
        );
        assert_eq!(sync.last(), Some(&(true, "dmn_mac".to_owned())));

        // Identical transition is deduplicated.
        assert_eq!(
            sync.sync(true, Some(remote_target), Some(&status), false),
            None
        );

        // Forced sync re-emits despite matching transition.
        assert_eq!(
            sync.sync(true, Some(remote_target), Some(&status), true),
            Some(mac.clone())
        );

        // Transition to local fires once.
        assert_eq!(
            sync.sync(true, Some(local_target), Some(&status), false),
            Some(local.clone())
        );
        assert_eq!(
            sync.sync(true, Some(local_target), Some(&status), false),
            None
        );

        // Clearing while daemon already focuses local suppresses the redundant initial RPC.
        sync.clear();
        assert_eq!(
            sync.sync(true, Some(local_target), Some(&status), false),
            None
        );
        assert_eq!(sync.last(), Some(&(false, "dmn_mac".to_owned())));

        // Initial sync fires when daemon focus differs.
        let mut stale = make_status("local", vec![make_peer("mac", None, None)], Vec::new());
        stale.focused_peer = mac;
        sync.clear();
        assert_eq!(
            sync.sync(true, Some(local_target), Some(&stale), false),
            Some(local)
        );
    }

    #[test]
    fn focus_sync_steady_state_ticks_return_none_and_keep_cache() {
        let status = make_status("local", vec![make_peer("mac", None, None)], Vec::new());
        let mut sync = FocusSync::default();
        let first = sync.sync(
            true,
            Some(FocusSyncTarget {
                focus_remote: true,
                peer_label: "mac",
                peer_daemon_id: None,
            }),
            Some(&status),
            false,
        );
        assert_eq!(first, Some(PeerId::new("mac").expect("valid peer id")));
        let cached = sync.last().cloned();
        assert_eq!(cached, Some((true, "mac".to_owned())));

        // Each later tick builds an equal-but-distinct label buffer. An unchanged transition must
        // short-circuit on the borrowed key, emit nothing, and leave the cached entry untouched
        // (a missing status must not disturb it either). Whether that short-circuit stays
        // allocation-free is measured in `tests/focus_alloc.rs`, which counts heap allocations
        // through an instrumented global allocator; this test only pins the return values.
        for _ in 0..64 {
            let label = String::from("mac");
            let target = FocusSyncTarget {
                focus_remote: true,
                peer_label: label.as_str(),
                peer_daemon_id: Some("   "),
            };
            assert_eq!(sync.sync(true, Some(target), Some(&status), false), None);
            assert_eq!(sync.sync(true, Some(target), None, false), None);
        }
        assert_eq!(sync.last().cloned(), cached);
    }

    #[test]
    fn focus_sync_falls_back_to_label_and_waits_for_status() {
        let mut sync = FocusSync::default();
        let target = FocusSyncTarget {
            focus_remote: true,
            peer_label: "  mac  ",
            peer_daemon_id: Some("   "),
        };
        let status = make_status("local", vec![make_peer("mac", None, None)], Vec::new());

        // Missing status leaves cache untouched and emits nothing.
        assert_eq!(sync.sync(true, Some(target), None, false), None);
        assert!(sync.is_empty());

        // Blank daemon id falls back to the raw peer label for the dedupe key.
        assert_eq!(
            sync.sync(true, Some(target), Some(&status), false),
            Some(PeerId::new("mac").expect("valid peer id"))
        );
        assert_eq!(sync.last(), Some(&(true, "  mac  ".to_owned())));

        // No active seat target clears cached state.
        assert_eq!(sync.sync(true, None, Some(&status), false), None);
        assert!(sync.is_empty());
    }
}
