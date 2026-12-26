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
}
