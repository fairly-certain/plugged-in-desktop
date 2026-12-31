//! Desk-mode (`io-fabric`) <-> screen-share (`Somewhere` / `Plugged-In`) audio coexistence.
//!
//! When a screen-share viewer enables computer sound for a peer that is simultaneously connected
//! to the local `io-fabric` daemon, [`ScreenShareAudioCoordinator`] acquires a crash-safe,
//! TTL-bounded `SuspendPeerAudio` lease over `io-fabric.sock` so only one audio path plays at a
//! time (zero echo, zero double-capture, zero stuck mute on crash).
//!
//! If no local `io-fabric` daemon is running, or the remote peer is not connected in `io-fabric`,
//! the coordinator fails open silently and never delays or blocks screen-share audio.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use io_fabric_client::default_socket_path;
#[cfg(unix)]
use io_fabric_client::{FabricClient, PeerAudioSuspensionGuard, UnixFabricClient};
use io_fabric_protocol::{DaemonStatus, PeerId, PeerLinkState};

use crate::focus::normalize_slug;

/// Lease TTL requested from `io-fabric daemon` (clamped by daemon to `[100 ms, 300 s]`).
const SUSPEND_LEASE_TTL_MS: u64 = 60_000;
/// Seamless overlap-renewal interval while screen-share sound remains active.
const RENEW_INTERVAL: Duration = Duration::from_secs(25);
/// Retry backoff when `io-fabric.sock` is absent or the peer is not yet connected.
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// Bounded per-RPC socket timeout so worker teardown stays responsive.
#[cfg(unix)]
const SOCKET_TIMEOUT: Duration = Duration::from_millis(750);

/// Resolve a currently [`PeerLinkState::Connected`] `io-fabric` [`PeerId`] matching the remote
/// screen-share host by label, daemon identifier, or candidate IP address.
///
/// Unlike [`crate::resolve_focus_peer_id`], this function never falls back blindly to an unrelated
/// sole connected peer: suspending desk audio for Peer A when screen-sharing to Peer B would
/// silence the wrong machine.
#[must_use]
pub fn resolve_connected_audio_peer_id(
    status: &DaemonStatus,
    peer_label: Option<&str>,
    peer_daemon: Option<&str>,
    peer_ips: &[IpAddr],
) -> Option<PeerId> {
    let connected: Vec<_> = status
        .peers
        .iter()
        .filter(|p| p.state == PeerLinkState::Connected)
        .collect();
    if connected.is_empty() {
        return None;
    }

    let candidates: Vec<&str> = [peer_label, peer_daemon]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    // 1. Exact case-insensitive match on peer_id or remote_manifest.peer_id.
    for cand in &candidates {
        if let Some(pid) = unique_peer(connected.iter().filter(|p| {
            p.peer_id.as_str().eq_ignore_ascii_case(cand)
                || p.remote_manifest
                    .as_ref()
                    .is_some_and(|m| m.peer_id.as_str().eq_ignore_ascii_case(cand))
        })) {
            return Some(pid);
        }
    }

    // 2. Normalised slug match: try full slug before parenthetical prefix so
    // `"MacBook (Work)"` does not collide on `"macbook"` when a more specific peer exists.
    let mut slugs: Vec<String> = Vec::new();
    for cand in &candidates {
        let full_slug = normalize_slug(cand);
        if !full_slug.is_empty() && !slugs.contains(&full_slug) {
            slugs.push(full_slug);
        }
        if let Some((prefix, _)) = cand.split_once('(') {
            let prefix_slug = normalize_slug(prefix);
            if !prefix_slug.is_empty() && !slugs.contains(&prefix_slug) {
                slugs.push(prefix_slug);
            }
        }
    }

    for slug in &slugs {
        if let Some(pid) = unique_peer(connected.iter().filter(|p| {
            normalize_slug(p.peer_id.as_str()) == *slug
                || p.remote_manifest.as_ref().is_some_and(|m| {
                    normalize_slug(m.peer_id.as_str()) == *slug
                        || normalize_slug(&m.hostname) == *slug
                })
        })) {
            return Some(pid);
        }
    }

    // 3. Trusted peer label slug match linked to a connected peer by fingerprint.
    for slug in &slugs {
        let fps: Vec<&str> = status
            .trusted_peers
            .iter()
            .filter(|tp| normalize_slug(&tp.label) == *slug)
            .map(|tp| tp.fingerprint.as_str())
            .collect();
        if !fps.is_empty()
            && let Some(pid) = unique_peer(
                connected
                    .iter()
                    .filter(|p| p.fingerprint.as_deref().is_some_and(|fp| fps.contains(&fp))),
            )
        {
            return Some(pid);
        }
    }

    // 4. Exact non-unspecified, non-loopback canonical IP match between screen-share candidates
    // and live io-fabric links. Refuses ambiguous multi-peer NAT/relay IP matches.
    for ip in peer_ips
        .iter()
        .map(|ip| ip.to_canonical())
        .filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
    {
        if let Some(pid) = unique_peer(connected.iter().filter(|p| {
            p.remote_addr
                .parse::<SocketAddr>()
                .is_ok_and(|addr| addr.ip().to_canonical() == ip)
        })) {
            return Some(pid);
        }
    }

    None
}

fn unique_peer<'a>(
    mut matches: impl Iterator<Item = &'a &'a io_fabric_protocol::PeerLinkSnapshot>,
) -> Option<PeerId> {
    let first = matches.next()?;
    if matches.any(|other| other.peer_id != first.peer_id) {
        return None;
    }
    Some(first.peer_id.clone())
}

#[derive(Clone, Debug)]
struct TargetIdentity {
    holder: String,
    peer_label: Option<String>,
    peer_daemon: Option<String>,
    peer_ips: Vec<IpAddr>,
    lease_ttl_ms: u64,
    renew_interval: Duration,
    retry_interval: Duration,
}

enum ControlMsg {
    SetActive(bool),
    Stop,
}

/// Fail-open background coordinator that holds a crash-safe `io-fabric` `SuspendPeerAudio`
/// lease while screen-share audio is active for a matching connected peer.
pub struct ScreenShareAudioCoordinator {
    active: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    tx: Option<mpsc::Sender<ControlMsg>>,
    suspended_peer: Arc<Mutex<Option<PeerId>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for ScreenShareAudioCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScreenShareAudioCoordinator")
            .field("active", &self.active.load(Ordering::Acquire))
            .field("suspended_peer", &self.suspended_peer())
            .finish_non_exhaustive()
    }
}

impl ScreenShareAudioCoordinator {
    /// Start a coordinator targeting the user's default `io-fabric.sock`.
    ///
    /// Fails open to a silent no-op coordinator if `HOME`/`XDG_RUNTIME_DIR` cannot be resolved
    /// or the platform does not support Unix domain sockets.
    #[must_use]
    pub fn start(
        holder: impl Into<String>,
        peer_label: Option<String>,
        peer_daemon: Option<String>,
        peer_ips: Vec<IpAddr>,
    ) -> Self {
        match default_socket_path() {
            Some(path) => Self::with_socket_path(path, holder, peer_label, peer_daemon, peer_ips),
            None => Self::noop(),
        }
    }

    /// Start a coordinator against an explicit `io-fabric.sock` path (used in tests and custom
    /// daemon setups).
    #[must_use]
    pub fn with_socket_path(
        socket_path: PathBuf,
        holder: impl Into<String>,
        peer_label: Option<String>,
        peer_daemon: Option<String>,
        peer_ips: Vec<IpAddr>,
    ) -> Self {
        Self::with_timings(
            socket_path,
            TargetIdentity {
                holder: holder.into(),
                peer_label,
                peer_daemon,
                peer_ips,
                lease_ttl_ms: SUSPEND_LEASE_TTL_MS,
                renew_interval: RENEW_INTERVAL,
                retry_interval: RETRY_INTERVAL,
            },
        )
    }

    #[must_use]
    fn noop() -> Self {
        Self {
            active: Arc::new(AtomicBool::new(false)),
            stopped: Arc::new(AtomicBool::new(true)),
            tx: None,
            suspended_peer: Arc::new(Mutex::new(None)),
            worker: Mutex::new(None),
        }
    }

    #[cfg(unix)]
    fn with_timings(socket_path: PathBuf, target: TargetIdentity) -> Self {
        let (tx, rx) = mpsc::channel();
        let active = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let suspended_peer = Arc::new(Mutex::new(None));
        let active_bg = Arc::clone(&active);
        let stopped_bg = Arc::clone(&stopped);
        let suspended_bg = Arc::clone(&suspended_peer);
        #[expect(
            clippy::disallowed_methods,
            reason = "home(coexistence::with_timings): `io-fabric-audio-coex` worker with a stop flag, dropped with the coordinator"
        )]
        let worker = std::thread::Builder::new()
            .name("io-fabric-audio-coex".into())
            .spawn(move || {
                worker_loop(socket_path, target, rx, active_bg, stopped_bg, suspended_bg)
            })
            .ok();
        let tx = worker.is_some().then_some(tx);
        Self {
            active,
            stopped,
            tx,
            suspended_peer,
            worker: Mutex::new(worker),
        }
    }

    #[cfg(not(unix))]
    fn with_timings(_socket_path: PathBuf, _target: TargetIdentity) -> Self {
        Self::noop()
    }

    /// Notify the coordinator whether screen-share sound is currently active (`Waiting`,
    /// `AwaitingHost`, or `Receiving`). Lock-free no-op when unchanged.
    pub fn set_sound_active(&self, active: bool) {
        if self.active.swap(active, Ordering::AcqRel) == active {
            return;
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(ControlMsg::SetActive(active));
        }
    }

    /// Returns the `io-fabric` peer currently suspended by this coordinator, if any.
    #[must_use]
    pub fn suspended_peer(&self) -> Option<PeerId> {
        self.suspended_peer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Immediately release any held `SuspendPeerAudio` lease and stop the worker thread.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.active.store(false, Ordering::Release);
        if let Some(tx) = &self.tx {
            let _ = tx.send(ControlMsg::Stop);
        }
    }
}

impl Drop for ScreenShareAudioCoordinator {
    fn drop(&mut self) {
        self.stop();
        drop(self.tx.take());
        // Never block a UI or teardown caller on an in-flight Unix socket RPC; only join if the
        // worker has already exited, letting any in-flight RPC unwind and drop its guard itself.
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            && handle.is_finished()
        {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
fn set_suspended_peer(slot: &Mutex<Option<PeerId>>, peer: Option<PeerId>) {
    *slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = peer;
}

#[cfg(unix)]
fn worker_loop(
    socket_path: PathBuf,
    target: TargetIdentity,
    rx: mpsc::Receiver<ControlMsg>,
    active_flag: Arc<AtomicBool>,
    stopped_flag: Arc<AtomicBool>,
    suspended_peer: Arc<Mutex<Option<PeerId>>>,
) {
    let client = UnixFabricClient::new(socket_path).with_timeout(SOCKET_TIMEOUT);
    let mut active = false;
    let mut held: Option<(PeerId, PeerAudioSuspensionGuard, Instant)> = None;
    let mut next_attempt: Option<Instant> = None;

    loop {
        if stopped_flag.load(Ordering::Acquire) {
            break;
        }
        let msg = if !active {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            }
        } else {
            let now = Instant::now();
            let wait = next_attempt
                .map(|deadline| deadline.saturating_duration_since(now))
                .unwrap_or(Duration::ZERO);
            if wait.is_zero() {
                match rx.try_recv() {
                    Ok(m) => Some(m),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => break,
                }
            } else {
                match rx.recv_timeout(wait) {
                    Ok(m) => Some(m),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        };

        if let Some(mut msg) = msg {
            // Drain queued bursts so rapid Sound toggle clicks settle on the final state.
            loop {
                match msg {
                    ControlMsg::Stop => {
                        drop(held.take());
                        set_suspended_peer(&suspended_peer, None);
                        return;
                    }
                    ControlMsg::SetActive(next_active) => {
                        active = next_active;
                        if !active {
                            drop(held.take());
                            set_suspended_peer(&suspended_peer, None);
                            next_attempt = None;
                        } else if held.is_none() {
                            next_attempt = Some(Instant::now());
                        }
                    }
                }
                match rx.try_recv() {
                    Ok(newer) => msg = newer,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        drop(held.take());
                        set_suspended_peer(&suspended_peer, None);
                        return;
                    }
                }
            }
        }

        if stopped_flag.load(Ordering::Acquire) {
            break;
        }
        if !active || !active_flag.load(Ordering::Acquire) {
            active = false;
            drop(held.take());
            set_suspended_peer(&suspended_peer, None);
            next_attempt = None;
            continue;
        }
        let now = Instant::now();
        if next_attempt.is_some_and(|deadline| now < deadline) {
            continue;
        }

        let acquire_started = Instant::now();
        match acquire_or_renew(&client, &target) {
            Ok(Some((peer_id, new_guard))) => {
                // Re-check live state after blocking RPC: if muted or stopped while in flight,
                // drop the guard immediately instead of spuriously holding a lease.
                if stopped_flag.load(Ordering::Acquire) || !active_flag.load(Ordering::Acquire) {
                    drop(new_guard);
                    drop(held.take());
                    set_suspended_peer(&suspended_peer, None);
                    active = false;
                    next_attempt = None;
                    if stopped_flag.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                }
                // Assign the new guard BEFORE dropping the previous guard so token replacement on
                // the daemon overlaps with zero audio leak window.
                let previous = held.replace((peer_id.clone(), new_guard, acquire_started));
                drop(previous);
                set_suspended_peer(&suspended_peer, Some(peer_id));
                next_attempt = Some(acquire_started + target.renew_interval);
            }
            Ok(None) => {
                // Daemon reachable, but this peer is not connected in io-fabric.
                drop(held.take());
                set_suspended_peer(&suspended_peer, None);
                next_attempt = Some(Instant::now() + target.retry_interval);
            }
            Err(()) => {
                // Fail-open: daemon absent, restarting, or timed out.
                if held.as_ref().is_some_and(|(_, _, acquired)| {
                    acquired.elapsed().as_millis() >= u128::from(target.lease_ttl_ms)
                }) {
                    drop(held.take());
                    set_suspended_peer(&suspended_peer, None);
                }
                next_attempt = Some(Instant::now() + target.retry_interval);
            }
        }
    }

    drop(held.take());
    set_suspended_peer(&suspended_peer, None);
}

#[cfg(unix)]
fn acquire_or_renew(
    client: &UnixFabricClient,
    target: &TargetIdentity,
) -> Result<Option<(PeerId, PeerAudioSuspensionGuard)>, ()> {
    let status = client.status().map_err(|_| ())?;
    let Some(peer_id) = resolve_connected_audio_peer_id(
        &status,
        target.peer_label.as_deref(),
        target.peer_daemon.as_deref(),
        &target.peer_ips,
    ) else {
        return Ok(None);
    };
    let guard = client
        .hold_peer_audio_suspension(peer_id.clone(), target.holder.clone(), target.lease_ttl_ms)
        .map_err(|_| ())?;
    Ok(Some((peer_id, guard)))
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "home(tests): unit tests spawn mock IPC peers and pace assertions"
)]
mod tests {
    use super::*;
    use io_fabric_protocol::{
        CapabilityManifest, DaemonRequest, DaemonResponse, IPC_PROTOCOL_VERSION, OsKind,
        PeerLinkSnapshot, TrustedPeerRecord,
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
        remote_addr: &str,
        state: PeerLinkState,
        fingerprint: Option<&str>,
        manifest: Option<CapabilityManifest>,
    ) -> PeerLinkSnapshot {
        PeerLinkSnapshot {
            peer_id: PeerId::new(peer_id).expect("valid peer id"),
            remote_addr: remote_addr.to_owned(),
            fingerprint: fingerprint.map(str::to_owned),
            state,
            rtt_ms: Some(2),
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
        peers: Vec<PeerLinkSnapshot>,
        trusted_peers: Vec<TrustedPeerRecord>,
    ) -> DaemonStatus {
        let local_manifest = make_manifest("mac", "mac.local", OsKind::MacOs);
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
    fn resolves_connected_peer_by_slug_or_ip_and_refuses_unrelated_or_disconnected() {
        let p_linux = make_peer(
            "maybe",
            "192.168.0.65:45454",
            PeerLinkState::Connected,
            None,
            Some(make_manifest(
                "maybe",
                "actuallymaybe-linux.local",
                OsKind::Linux,
            )),
        );
        let p_offline = make_peer(
            "studio",
            "192.168.0.70:45454",
            PeerLinkState::Disconnected,
            None,
            Some(make_manifest("studio", "studio.local", OsKind::MacOs)),
        );
        let status = make_status(vec![p_linux, p_offline], Vec::new());

        // Matches by hostname slug.
        assert_eq!(
            resolve_connected_audio_peer_id(&status, Some("actuallymaybe-linux"), None, &[]),
            Some(PeerId::new("maybe").expect("valid peer id"))
        );
        // Matches by candidate IP when label differs.
        assert_eq!(
            resolve_connected_audio_peer_id(
                &status,
                Some("Workstation"),
                Some("dmn_01234"),
                &["192.168.0.65".parse().expect("valid ip")],
            ),
            Some(PeerId::new("maybe").expect("valid peer id"))
        );
        // Refuses disconnected peer.
        assert_eq!(
            resolve_connected_audio_peer_id(&status, Some("studio"), None, &[]),
            None
        );
        // Matches IPv4-mapped IPv6 canonical address.
        assert_eq!(
            resolve_connected_audio_peer_id(
                &status,
                Some("Workstation"),
                None,
                &["::ffff:192.168.0.65".parse().expect("valid ip")],
            ),
            Some(PeerId::new("maybe").expect("valid peer id"))
        );
        // Refuses loopback & unspecified addresses.
        let status_lo = make_status(
            vec![make_peer(
                "tun",
                "127.0.0.1:45454",
                PeerLinkState::Connected,
                None,
                None,
            )],
            Vec::new(),
        );
        assert_eq!(
            resolve_connected_audio_peer_id(
                &status_lo,
                None,
                None,
                &["127.0.0.1".parse().expect("valid ip")],
            ),
            None
        );
        // Refuses ambiguous multi-peer NAT/relay IP matches.
        let status_amb = make_status(
            vec![
                make_peer(
                    "a",
                    "203.0.113.5:45454",
                    PeerLinkState::Connected,
                    None,
                    None,
                ),
                make_peer(
                    "b",
                    "203.0.113.5:45455",
                    PeerLinkState::Connected,
                    None,
                    None,
                ),
            ],
            Vec::new(),
        );
        assert_eq!(
            resolve_connected_audio_peer_id(
                &status_amb,
                None,
                None,
                &["203.0.113.5".parse().expect("valid ip")],
            ),
            None
        );
        // Never falls back blindly to sole connected peer for an unrelated host.
        assert_eq!(
            resolve_connected_audio_peer_id(
                &status,
                Some("other-machine"),
                Some("dmn_other"),
                &["10.0.0.9".parse().expect("valid ip")],
            ),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn coordinator_acquires_renews_and_releases_on_mute_and_drop() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!(
            "io-fabric-coex-test-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("io-fabric.sock");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind test unix socket");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");

        let status = make_status(
            vec![make_peer(
                "maybe",
                "192.168.0.65:45454",
                PeerLinkState::Connected,
                None,
                Some(make_manifest("maybe", "actuallymaybe-linux", OsKind::Linux)),
            )],
            Vec::new(),
        );
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_bg = Arc::clone(&stop_srv);
        let suspend_count = Arc::new(AtomicUsize::new(0));
        let active_holds = Arc::new(AtomicUsize::new(0));
        let suspend_count_bg = Arc::clone(&suspend_count);
        let active_holds_bg = Arc::clone(&active_holds);

        let srv = std::thread::spawn(move || {
            let mut hold_threads = Vec::new();
            while !stop_srv_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let status = status.clone();
                        let suspend_count = Arc::clone(&suspend_count_bg);
                        let active_holds = Arc::clone(&active_holds_bg);
                        let stop_child = Arc::clone(&stop_srv_bg);
                        hold_threads.push(std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut line = String::new();
                            let mut reader = BufReader::new(&mut stream);
                            if reader.read_line(&mut line).is_err() {
                                return;
                            }
                            let Ok(req) = serde_json::from_str::<DaemonRequest>(&line) else {
                                return;
                            };
                            match req {
                                DaemonRequest::Status => {
                                    let resp = DaemonResponse::Status {
                                        status: Box::new(status),
                                    };
                                    let mut out = serde_json::to_vec(&resp).expect("serialize");
                                    out.push(b'\n');
                                    let _ = stream.write_all(&out);
                                    let _ = stream.flush();
                                }
                                DaemonRequest::SuspendPeerAudio {
                                    peer_id,
                                    hold_until_disconnect,
                                    ..
                                } => {
                                    suspend_count.fetch_add(1, Ordering::AcqRel);
                                    active_holds.fetch_add(1, Ordering::AcqRel);
                                    let resp = DaemonResponse::Ack {
                                        message: format!("suspended {peer_id}"),
                                    };
                                    let mut out = serde_json::to_vec(&resp).expect("serialize");
                                    out.push(b'\n');
                                    let _ = stream.write_all(&out);
                                    let _ = stream.flush();
                                    if hold_until_disconnect {
                                        let _ = stream
                                            .set_read_timeout(Some(Duration::from_millis(50)));
                                        let mut b = [0u8; 1];
                                        while !stop_child.load(Ordering::Acquire) {
                                            match stream.read(&mut b) {
                                                Ok(0) => break,
                                                Ok(_) => {}
                                                Err(e)
                                                    if matches!(
                                                        e.kind(),
                                                        std::io::ErrorKind::WouldBlock
                                                            | std::io::ErrorKind::TimedOut
                                                    ) => {}
                                                Err(_) => break,
                                            }
                                        }
                                    }
                                    active_holds.fetch_sub(1, Ordering::AcqRel);
                                }
                                _ => {}
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for h in hold_threads {
                let _ = h.join();
            }
        });

        let coord = ScreenShareAudioCoordinator::with_timings(
            sock_path.clone(),
            TargetIdentity {
                holder: "somewhere-screen-share".to_owned(),
                peer_label: Some("actuallymaybe-linux".to_owned()),
                peer_daemon: None,
                peer_ips: Vec::new(),
                lease_ttl_ms: 2_000,
                renew_interval: Duration::from_millis(120),
                retry_interval: Duration::from_millis(80),
            },
        );
        assert_eq!(coord.suspended_peer(), None);

        // Activating sound acquires a held suspension lease and renews it with overlap.
        coord.set_sound_active(true);
        let deadline = Instant::now() + Duration::from_secs(2);
        while suspend_count.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            suspend_count.load(Ordering::Acquire) >= 2,
            "expected initial acquire + overlap renewal"
        );
        assert_eq!(
            coord.suspended_peer(),
            Some(PeerId::new("maybe").expect("valid peer id"))
        );
        assert!(active_holds.load(Ordering::Acquire) >= 1);

        // Muting drops the Unix socket immediately -> server observes EOF and releases hold.
        coord.set_sound_active(false);
        let deadline = Instant::now() + Duration::from_secs(2);
        while (active_holds.load(Ordering::Acquire) > 0 || coord.suspended_peer().is_some())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(active_holds.load(Ordering::Acquire), 0);
        assert_eq!(coord.suspended_peer(), None);

        // Re-activating then dropping coordinator also releases the hold cleanly.
        coord.set_sound_active(true);
        let deadline = Instant::now() + Duration::from_secs(2);
        while active_holds.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(active_holds.load(Ordering::Acquire) >= 1);
        drop(coord);
        let deadline = Instant::now() + Duration::from_secs(2);
        while active_holds.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(active_holds.load(Ordering::Acquire), 0);

        stop_srv.store(true, Ordering::Release);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn coordinator_fails_open_when_socket_is_missing() {
        let missing = std::env::temp_dir().join("nonexistent-io-fabric-coex-socket.sock");
        let coord = ScreenShareAudioCoordinator::with_socket_path(
            missing,
            "somewhere-screen-share",
            Some("maybe".to_owned()),
            None,
            Vec::new(),
        );
        coord.set_sound_active(true);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(coord.suspended_peer(), None);
        drop(coord);
    }
}
