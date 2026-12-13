//! Thin Rune adapter over `plugged-in-session` (video viewer) and `plugged-in-seat-client`
//! (`UnixSeatClient` over `seat.sock`).
//!
//! `Plugged-In.app` is a pure `seat.sock` client for Mouse & Keyboard Sharing (KVM): it NEVER
//! spawns an in-process `KvmController`, `CGEventTap`, or `/dev/uinput` device that could collide
//! with the single-owner `plugged-in-agent`.
//!
//! Screen viewing follows Seat Wire Protocol v2 (ADR-004): in production seat mode the app binds
//! NO unauthenticated UDP listeners. It binds two process-local viewer QUIC endpoints (`VO`
//! control + `VI` media) only for an agent-authorized session, and presents the resulting
//! `ViewerSessionGrant` dual-channel pinned viewer into the shared [`RuneScreenShareHost`].
//! The legacy `plugged-in-session` listener runs only behind explicit CLI harness flags.

mod presentation;

use presentation::Presentations;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;

use plugged_in_desktop_surface::RuneVideoBridge;
use plugged_in_media::VideoFrame;
use plugged_in_platform::{
    NetworkCoordinator, PowerCoordinator, native_network_backend, native_power_backend,
};
use plugged_in_protocol::{
    CandidateAddr, CandidateKind, PermissionKind, PermissionStatus, PinScheme,
    SEAT_KVM_MIN_PROTOCOL_VERSION, SEAT_PROTOCOL_VERSION, ScreenDialDirection, ScreenPermission,
    ScreenShareAnswer, ScreenShareOffer, SeatDescriptor, ViewerSessionGrant,
};
use plugged_in_seat_client::{PrepareScreenViewerParams, SeatClient, UnixSeatClient};
use plugged_in_session::{
    CursorUpdate, FramePresentation, HostSourceMode, PinnedViewerConfig, PinnedViewerHandle,
    PinnedViewerTransport, ScreenShareHandle, ScreenShareHost, SessionConfig, SessionLinkStatus,
    SessionStats, SessionTransportKind, TelemetryHub,
};
use rune::{AppHandle, NativeSurface};

use crate::link_hud::LinkRoute;
use crate::state::{ConnectionStatus, SessionCommand, SessionHandle, ShellTab, ViewerState};

const SEAT_POLL_ACTIVE_INTERVAL: Duration = Duration::from_millis(750);
const SEAT_POLL_IDLE_INTERVAL: Duration = Duration::from_millis(2000);
const SEAT_IO_TIMEOUT: Duration = Duration::from_secs(4);
/// 10 Hz WAN HUD tick: live `CarrierTier` / `NetworkPath` poll plus one waterfall bin.
const WAN_HUD_TICK: Duration = Duration::from_millis(100);
/// Sentinel `AtomicU64` bit pattern (quiet NaN, never equal to any finite `f64::to_bits()`) for
/// `RuneScreenShareHost::pending_rtt_ms_bits` when no coalesced RTT sample is pending.
const RTT_UNSET_BITS: u64 = u64::MAX;

/// Each viewer owns its surface and observer. Only the GPU bridge is shared.
pub(crate) struct RuneScreenShareHost {
    pub(crate) surface: NativeSurface,
    pub(crate) waker: OnceLock<rune::Waker>,
    bridge: Arc<Mutex<RuneVideoBridge>>,
    presentations: Mutex<Presentations>,
    handle: AppHandle<ViewerState>,
    /// Latest-wins mailbox + scheduled flag so 120 Hz `PICR` updates coalesce atomically
    /// to at most one pending Rune UI update closure and never queue a relayout backlog.
    pending_cursor: Arc<Mutex<Option<CursorUpdate>>>,
    cursor_update_scheduled: Arc<AtomicBool>,
    /// Latest finite control RTT (ms) stored lock-free as `f64::to_bits()` (`RTT_UNSET_BITS`
    /// when unset) and drained into the 250 ms `on_stats` UI update instead of scheduling ~8 Hz
    /// unsynchronized `app.update(...)` view rebuilds.
    pending_rtt_ms_bits: AtomicU64,
}

impl RuneScreenShareHost {
    fn new(
        surface: NativeSurface,
        bridge: Arc<Mutex<RuneVideoBridge>>,
        handle: AppHandle<ViewerState>,
    ) -> Arc<Self> {
        let host = Arc::new(Self {
            surface,
            bridge,
            handle,
            waker: OnceLock::new(),
            presentations: Mutex::default(),
            pending_cursor: Arc::default(),
            cursor_update_scheduled: Arc::default(),
            pending_rtt_ms_bits: AtomicU64::new(RTT_UNSET_BITS),
        });
        // The bridge helper deduplicates by ID before checking the draw time.
        let weak = Arc::downgrade(&host);
        host.surface.set_observer(Arc::new(move |timing| {
            if let Some(done) = timing.completed_at
                && let Ok(id) = u32::try_from(timing.frame_id)
                && let Some(host) = weak.upgrade()
            {
                let lag = u64::try_from(done.elapsed().as_micros()).unwrap_or(0);
                let at = plugged_in_media::now_monotonic_us().saturating_sub(lag);
                let confirm = host.frames().complete(id, timing.submitted_at, at);
                if let Some(confirm) = confirm {
                    confirm.deliver();
                }
            }
        }));
        host
    }

    pub(crate) fn for_viewer(&self) -> Arc<Self> {
        // clear() cannot retract a draw already acquired by Rune. Keep each
        // surface and its observer together for their entire lifetime.
        let surface = NativeSurface::new();
        if let Some(waker) = self.waker.get() {
            surface.set_waker(waker.clone());
        }
        Self::new(surface, self.bridge.clone(), self.handle.clone())
    }

    fn frames(&self) -> std::sync::MutexGuard<'_, Presentations> {
        self.presentations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn bind(&self, notify: impl Fn(u32, u64) + Send + Sync + 'static) {
        let pending = self.frames().bind(notify);
        if let Some(pending) = pending {
            pending.deliver();
        }
    }

    pub(crate) fn stop(&self) {
        self.pending_rtt_ms_bits
            .store(RTT_UNSET_BITS, Ordering::Release);
        self.frames().stop();
        self.surface.clear();
    }

    pub(crate) fn take_pending_rtt_ms(&self) -> Option<f64> {
        let bits = self
            .pending_rtt_ms_bits
            .swap(RTT_UNSET_BITS, Ordering::AcqRel);
        (bits != RTT_UNSET_BITS).then(|| f64::from_bits(bits))
    }
}

fn timing_bucket(ms: f64) -> Option<i64> {
    if !ms.is_finite() || ms <= 0.0 {
        None
    } else if ms < 0.1 {
        Some(0)
    } else {
        Some((ms * 10.0).round() as i64)
    }
}

fn quantise(value: f64, scale: f64) -> Option<i64> {
    value.is_finite().then(|| (value * scale).round() as i64)
}

/// Apply one coalesced 250 ms `on_stats` snapshot (including any pending control RTT and atomic
/// live input event counter) onto `ViewerState`. Returns `true` only when a currently displayed
/// field changed so Rune skips redundant full UI rebuilds (e.g. HUD-off viewing or idle skip).
pub(crate) fn apply_stats_update(
    st: &mut ViewerState,
    stats: SessionStats,
    pending_rtt_ms: Option<f64>,
) -> bool {
    let prev_status = st.status;
    let prev_rtt = timing_bucket(st.telemetry.rtt_ms);
    let prev_decode = timing_bucket(st.telemetry.decode_ms);
    let prev_gpu = timing_bucket(st.telemetry.gpu_ms);
    let prev_fps = quantise(st.telemetry.fps, 1.0);
    let prev_bitrate = quantise(st.telemetry.bitrate_mbps, 100.0);
    let prev_has_stats = st.telemetry.has_stats;
    let prev_width = st.telemetry.width;
    let prev_height = st.telemetry.height;
    let prev_zero_copy = st.telemetry.zero_copy;
    let prev_frames_nonzero = st.telemetry.frames_rendered > 0;
    let prev_fec = st.telemetry.fec_recovered;
    let prev_needs_kf = st.telemetry.needs_keyframe;

    st.status = match stats.status {
        SessionLinkStatus::Waiting => ConnectionStatus::Waiting,
        SessionLinkStatus::Live => ConnectionStatus::Live,
        SessionLinkStatus::IdleSkipping => ConnectionStatus::IdleSkipping,
        SessionLinkStatus::Degraded => ConnectionStatus::Degraded,
    };
    let notice_changed = if let Some(note) = stats.notice {
        let changed = st.notice.as_deref() != Some(note.as_str());
        st.notice = Some(note);
        changed
    } else {
        false
    };
    if let Some(rtt_ms) = pending_rtt_ms {
        st.telemetry.rtt_ms = rtt_ms;
    }
    let input_changed = st.sync_input_events_sent();
    st.telemetry.width = stats.width;
    st.telemetry.height = stats.height;
    st.sync_cursor_offset();
    st.telemetry.has_stats = true;
    st.telemetry.fps = stats.fps;
    st.telemetry.bitrate_mbps = stats.bitrate_mbps;
    st.telemetry.decode_ms = stats.decode_ms;
    st.telemetry.gpu_ms = stats.gpu_ms;
    st.telemetry.zero_copy = stats.zero_copy;
    st.telemetry.used_nv12_renderer = stats.used_nv12_renderer;
    st.telemetry.frames_rendered = stats.frames_rendered;
    st.telemetry.fec_recovered = stats.fec_recovered;
    st.telemetry.needs_keyframe = stats.needs_keyframe;

    let top_bar_changed = notice_changed || prev_rtt != timing_bucket(st.telemetry.rtt_ms);
    if top_bar_changed {
        return true;
    }
    match st.tab {
        ShellTab::Viewer => {
            if (prev_status == ConnectionStatus::Waiting)
                != (st.status == ConnectionStatus::Waiting)
            {
                return true;
            }
            if st.status == ConnectionStatus::Waiting {
                return false;
            }
            let hud_changed = st.show_hud
                && (prev_status != st.status
                    || prev_frames_nonzero != (st.telemetry.frames_rendered > 0)
                    || prev_zero_copy != st.telemetry.zero_copy
                    || prev_has_stats != st.telemetry.has_stats
                    || prev_width != st.telemetry.width
                    || prev_height != st.telemetry.height
                    || prev_fps != quantise(st.telemetry.fps, 1.0)
                    || prev_bitrate != quantise(st.telemetry.bitrate_mbps, 100.0)
                    || prev_decode != timing_bucket(st.telemetry.decode_ms)
                    || prev_gpu != timing_bucket(st.telemetry.gpu_ms)
                    || prev_fec != st.telemetry.fec_recovered
                    || input_changed);
            let waterfall_changed = st.waterfall.visible
                && (prev_has_stats != st.telemetry.has_stats
                    || prev_fec != st.telemetry.fec_recovered
                    || prev_needs_kf != st.telemetry.needs_keyframe
                    || prev_decode != timing_bucket(st.telemetry.decode_ms)
                    || prev_gpu != timing_bucket(st.telemetry.gpu_ms));
            hud_changed || waterfall_changed
        }
        ShellTab::Peers => input_changed,
        ShellTab::Topology | ShellTab::Onboarding => false,
    }
}

impl ScreenShareHost for RuneScreenShareHost {
    fn on_video_frame(&self, frame: &VideoFrame, is_warmup: bool) -> FramePresentation {
        let mut bridge = self
            .bridge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.frames()
            .begin(frame.frame_id, is_warmup, Instant::now());
        let result = bridge.push_frame(&self.surface, frame);
        let confirm = self.frames().finish(result.is_ok());
        drop(bridge);
        if let Some(confirm) = confirm {
            confirm.deliver();
        }
        match result {
            Ok(res) => FramePresentation {
                presented: true,
                zero_copy: res.used_zero_copy,
                used_nv12_renderer: res.used_nv12_renderer,
                gpu_ms: res
                    .gpu_timing
                    .map_or(0.0, |gt| gt.gpu_done_us as f64 / 1000.0),
            },
            Err(_) => FramePresentation::default(),
        }
    }

    fn presented_frame_count(&self) -> Option<u64> {
        Some(self.frames().completed)
    }

    fn on_transport_discovered(&self, kind: SessionTransportKind, label: String) {
        let route = LinkRoute::from_session_kind(kind);
        self.handle.update(move |st, _tx| {
            // The 10 Hz tick overrides this with the live pinned viewer's `CarrierTier`.
            st.telemetry.route = route;
            st.telemetry.transport_label = label;
        });
    }

    fn on_peer_connected(&self, peer_addr: SocketAddr) {
        let peer_str = peer_addr.to_string();
        self.handle.update(move |st, _tx| {
            st.status = ConnectionStatus::Live;
            st.video_peer_connected = true;
            st.telemetry.peer_label = peer_str;
        });
    }

    fn on_peer_disconnected(&self, listen_addr: SocketAddr) {
        self.pending_rtt_ms_bits
            .store(RTT_UNSET_BITS, Ordering::Release);
        self.frames().disconnect();
        self.surface.clear();
        self.handle.update(move |st, _tx| {
            st.reset_viewer();
            st.telemetry.peer_label = if st.listen_addr.is_some() {
                format!("listening on {listen_addr}")
            } else {
                format!("seat viewer idle ({listen_addr})")
            };
        });
    }

    fn on_stats(&self, stats: SessionStats) {
        let pending_rtt_ms = self.take_pending_rtt_ms();
        self.handle
            .update_if(move |st, _tx| apply_stats_update(st, stats, pending_rtt_ms));
    }

    fn on_cursor(&self, cursor: CursorUpdate) {
        {
            let mut slot = self
                .pending_cursor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = Some(cursor);
        }
        if self
            .cursor_update_scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let pending = Arc::clone(&self.pending_cursor);
            let scheduled = Arc::clone(&self.cursor_update_scheduled);
            self.handle.update_if(move |st, _tx| {
                // Clear scheduled flag BEFORE taking the latest cursor so any concurrent
                // `on_cursor` arriving right after immediately schedules a follow-up.
                scheduled.store(false, Ordering::Release);
                let latest = pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                let Some(cursor) = latest else {
                    return false;
                };
                // Moves land through `cursor_offset` (`Live`); only glyph changes rebuild the view.
                st.apply_remote_cursor(cursor, plugged_in_media::now_monotonic_us())
            });
        }
    }

    fn on_rtt_ms(&self, rtt_ms: f64) {
        if rtt_ms.is_finite() {
            self.pending_rtt_ms_bits
                .store(rtt_ms.to_bits(), Ordering::Release);
        }
    }

    fn on_host_state(
        &self,
        streaming: bool,
        target: Option<SocketAddr>,
        source: HostSourceMode,
        status: String,
    ) {
        self.handle.update(move |st, _tx| {
            st.host_streaming = streaming;
            if let Some(addr) = target {
                st.host_target = Some(addr.to_string());
            } else if !streaming {
                st.host_target = None;
            }
            st.host_source = source;
            st.host_status = Some(status.clone());
            st.notice = Some(status);
        });
    }

    fn on_host_abr(&self, abr_target_kbps: u32, fec_group_size: usize) {
        self.handle.update(move |st, _tx| {
            st.telemetry.abr_target_kbps = abr_target_kbps;
            st.telemetry.fec_group_size = fec_group_size;
        });
    }

    fn on_host_injected_count(&self, count: u64) {
        self.handle.update(move |st, _tx| {
            st.video_host_injected = count;
        });
    }

    fn on_virtual_display(&self, active: bool, notice: String) {
        self.handle.update(move |st, _tx| {
            st.topology.virtual_display_active = active;
            st.notice = Some(notice);
        });
    }

    fn on_notice(&self, message: String) {
        self.handle.update(move |st, _tx| {
            st.notice = Some(message);
        });
    }
}

/// Rolling-upgrade window for `SeatDescriptor` / KVM interop (ADR-004 §3): `v1..=v2`.
#[must_use]
pub(crate) fn seat_descriptor_version_supported(protocol_version: u32) -> bool {
    (SEAT_KVM_MIN_PROTOCOL_VERSION..=SEAT_PROTOCOL_VERSION).contains(&protocol_version)
}

pub(crate) fn apply_seat_descriptor(st: &mut ViewerState, desc: SeatDescriptor) {
    if !seat_descriptor_version_supported(desc.protocol_version) {
        st.seat_agent_connected = false;
        st.seat_agent_error = Some(format!(
            "Incompatible plugged-in-agent seat protocol v{} (this app supports v{}..=v{}); update Plugged-In Agent.app or Plugged-In.app",
            desc.protocol_version, SEAT_KVM_MIN_PROTOCOL_VERSION, SEAT_PROTOCOL_VERSION
        ));
        st.seat_descriptor = None;
        return;
    }
    st.seat_agent_connected = true;
    st.seat_agent_error = None;
    st.permissions = desc.permissions.clone();
    if !desc.host_name.is_empty() {
        st.topology.local_name = desc.host_name.clone();
    }
    if !desc.topology.displays.is_empty() {
        st.topology.local_topology = desc.topology.clone();
    }
    if let Some(ref active) = desc.active_session
        && !active.peer_label.is_empty()
    {
        st.topology.remote_name = active.peer_label.clone();
        st.topology.seam_edge = active.edge;
    }
    st.seat_descriptor = Some(desc);
}

/// Viewer endpoints bound and advertised to `plugged-in-agent` (`PrepareScreenViewer`), waiting
/// for the host's `ScreenShareAnswer` before `CommitScreenViewer`.
#[derive(Debug)]
pub(crate) struct PreparedSeatScreenViewer {
    pub(crate) session_id: String,
    /// v2 offer returned by the agent, to relay to the screen-source host.
    #[allow(
        dead_code,
        reason = "relayed to the host by the seat viewer start flow"
    )]
    pub(crate) offer: ScreenShareOffer,
    /// Process-local `VO` + `VI` endpoints whose identities the offer pins.
    pub(crate) transport: PinnedViewerTransport,
}

/// `true` for Tailscale CGNAT IPv4 (`100.64.0.0/10`) and Tailscale ULA IPv6 (`fd7a:115c:a1e0::/48`).
fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xC0) == 64
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// Build the explicit `VO` (control) and `VI` (media) listener candidates a viewer advertises
/// for `HostDialsViewer` (never `port + 1`: each leg carries its own bound address).
///
/// Fails closed on unspecified or zero-port addresses, identical legs, and loopback addresses
/// unless `loopback_only` is set (same-host harnesses), in which case only loopback is allowed.
pub(crate) fn viewer_listener_candidates(
    control_addr: SocketAddr,
    media_addr: SocketAddr,
    loopback_only: bool,
) -> Result<(Vec<CandidateAddr>, Vec<CandidateAddr>), String> {
    let candidate = |leg: &str, addr: SocketAddr| -> Result<Vec<CandidateAddr>, String> {
        let ip = addr.ip();
        if addr.port() == 0 {
            return Err(format!("{leg} listener {addr} has no bound port"));
        }
        if ip.is_unspecified() {
            return Err(format!(
                "{leg} listener is bound to unspecified {addr}; HostDialsViewer needs a concrete LAN or Tailscale bind IP to advertise"
            ));
        }
        if loopback_only && !ip.is_loopback() {
            return Err(format!(
                "loopback_only viewer must bind loopback, but {leg} listener is {addr}"
            ));
        }
        if !loopback_only && ip.is_loopback() {
            return Err(format!(
                "refusing to advertise loopback {leg} listener {addr} to a remote host (set loopback_only for same-host sessions)"
            ));
        }
        let kind = if is_tailscale_ip(ip) {
            CandidateKind::Tailscale
        } else {
            CandidateKind::DirectLan
        };
        Ok(vec![CandidateAddr { addr, kind }])
    };
    if control_addr == media_addr {
        return Err(format!(
            "control and media listeners must be distinct sockets (both {control_addr})"
        ));
    }
    Ok((
        candidate("control (VO)", control_addr)?,
        candidate("media (VI)", media_addr)?,
    ))
}

/// Bind both viewer legs (`VO` + `VI`) for `direction`, then ask `plugged-in-agent` for a v2
/// `ScreenShareOffer` pinned to their identities (`PrepareScreenViewer`).
///
/// Works on both macOS and Linux from synchronous threads (`plugged-in-session` lazily supplies
/// its internal QUIC reactor when no Tokio runtime is entered). On any error the bound sockets
/// are dropped before returning.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors the PrepareScreenViewer wire fields one-to-one"
)]
pub(crate) fn prepare_seat_screen_viewer<C: SeatClient>(
    client: &C,
    session_id: String,
    peer_label: String,
    source_mode: String,
    allow_input: bool,
    direction: ScreenDialDirection,
    bind_ip: IpAddr,
    loopback_only: bool,
) -> Result<PreparedSeatScreenViewer, String> {
    if session_id.trim().is_empty() {
        return Err("screen viewer session_id must not be empty".into());
    }
    let (transport, advert) = PinnedViewerTransport::bind_for_direction(bind_ip, direction)
        .map_err(|e| format!("could not bind viewer VO+VI QUIC endpoints on {bind_ip}: {e}"))?;
    let (control_candidates, media_candidates) = match direction {
        ScreenDialDirection::ViewerDialsHost => (Vec::new(), Vec::new()),
        ScreenDialDirection::HostDialsViewer => {
            viewer_listener_candidates(advert.control_addr, advert.media_addr, loopback_only)?
        }
    };
    let permissions = if allow_input {
        ScreenPermission::Interactive
    } else {
        ScreenPermission::ViewOnly
    };
    let offer = client
        .prepare_screen_viewer_v2(PrepareScreenViewerParams {
            session_id: session_id.clone(),
            peer_daemon_id: None,
            peer_label,
            source_mode,
            allow_input,
            permissions: Some(permissions),
            pin_scheme: PinScheme::SpkiDerSha256V2,
            viewer_node_id: Some(advert.control_node_id.to_hex()),
            viewer_media_node_id: Some(advert.media_node_id.to_hex()),
            direction,
            control_candidates,
            media_candidates,
        })
        .map_err(|e| format!("plugged-in-agent refused PrepareScreenViewer: {e}"))?;
    if offer.session_id != session_id {
        return Err(format!(
            "plugged-in-agent returned screen offer for session {} (expected {session_id})",
            offer.session_id
        ));
    }
    if offer.direction != direction {
        return Err(format!(
            "plugged-in-agent returned screen offer direction {:?} (requested {direction:?})",
            offer.direction
        ));
    }
    Ok(PreparedSeatScreenViewer {
        session_id,
        offer,
        transport,
    })
}

/// `CommitScreenViewer` and extract the agent-issued [`ViewerSessionGrant`].
///
/// Fails closed when the agent commits without a grant: no viewer may start unauthorized.
pub(crate) fn commit_seat_screen_viewer_grant<C: SeatClient>(
    client: &C,
    session_id: &str,
    answer: ScreenShareAnswer,
) -> Result<ViewerSessionGrant, String> {
    let (message, grant) = client
        .commit_screen_viewer_with_grant(session_id, answer)
        .map_err(|e| format!("plugged-in-agent refused CommitScreenViewer: {e}"))?;
    grant.ok_or_else(|| {
        format!(
            "plugged-in-agent committed screen session {session_id} without a ViewerSessionGrant ({message}); refusing to start an unauthorized viewer"
        )
    })
}

/// Spawn the dual-channel pinned viewer described by `grant` on the caller-bound `transport`,
/// presenting into `host` and recording into `telemetry` (a private hub when `None`).
pub(crate) fn spawn_seat_pinned_viewer(
    grant: &ViewerSessionGrant,
    transport: PinnedViewerTransport,
    host: Arc<dyn ScreenShareHost>,
    telemetry: Option<Arc<TelemetryHub>>,
) -> Result<PinnedViewerHandle, String> {
    // Private coordinators stop their native monitors when the viewer exits. The core
    // registers listeners and coalesces bursts on the viewer runtime (75 ms, max 150 ms).
    let mut cfg = PinnedViewerConfig::from_grant_with_network(
        grant,
        transport,
        Some(NetworkCoordinator::with_backend(native_network_backend())),
    )?
    .with_power(PowerCoordinator::with_backend(native_power_backend()));
    cfg.telemetry = telemetry;
    #[cfg(target_os = "macos")]
    {
        let track = plugged_in_session::audio::desktop_track(&cfg.session_binding_token);
        Ok(match plugged_in_session::mac_audio::playback(track) {
            Ok(audio) => {
                plugged_in_session::spawn_pinned_viewer_with_audio(cfg, host, audio.wait_for_user())
            }
            Err(error) => {
                eprintln!("Screen audio playback unavailable: {error}");
                plugged_in_session::spawn_pinned_viewer_audio_unavailable(cfg, host)
            }
        })
    }
    #[cfg(not(target_os = "macos"))]
    Ok(plugged_in_session::spawn_pinned_viewer(cfg, host))
}

/// Commit a prepared viewer with the host's `ScreenShareAnswer`, then attach the granted
/// dual-channel pinned viewer to `host`.
///
/// If the grant is unusable after a successful commit, the agent session is stopped again
/// (best effort) so it never records a viewer lease nobody is presenting.
pub(crate) fn commit_and_attach_seat_screen_viewer<C: SeatClient>(
    client: &C,
    prepared: PreparedSeatScreenViewer,
    answer: ScreenShareAnswer,
    host: Arc<dyn ScreenShareHost>,
    telemetry: Option<Arc<TelemetryHub>>,
) -> Result<(ViewerSessionGrant, PinnedViewerHandle), String> {
    let PreparedSeatScreenViewer {
        session_id,
        transport,
        ..
    } = prepared;
    let grant = commit_seat_screen_viewer_grant(client, &session_id, answer)?;
    match spawn_seat_pinned_viewer(&grant, transport, host, telemetry) {
        Ok(handle) => Ok((grant, handle)),
        Err(err) => {
            let _ = client.stop_screen_session(Some(session_id));
            Err(format!("viewer grant rejected: {err}"))
        }
    }
}

fn spawn_seat_poller(
    seat_client: Option<UnixSeatClient>,
    handle: AppHandle<ViewerState>,
    shutdown: Arc<AtomicBool>,
) {
    let _ = std::thread::Builder::new()
        .name("plugged-in-seat-poll".into())
        .spawn(move || {
            let mut last_connected: Option<bool> = None;
            let mut last_desc: Option<SeatDescriptor> = None;
            let mut last_err: Option<String> = None;

            while !shutdown.load(Ordering::Relaxed) {
                match seat_client.as_ref() {
                    Some(client) => match client.status() {
                        Ok(desc) => {
                            let changed = last_connected != Some(true)
                                || last_desc.as_ref() != Some(&desc);
                            if changed {
                                last_connected = Some(true);
                                last_err = None;
                                last_desc = Some(desc.clone());
                                handle.update(move |st, _tx| {
                                    apply_seat_descriptor(st, desc);
                                });
                            }
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            let changed = last_connected != Some(false)
                                || last_err.as_deref() != Some(msg.as_str());
                            if changed {
                                last_connected = Some(false);
                                last_desc = None;
                                last_err = Some(msg.clone());
                                let local_perms = plugged_in_platform::probe_permissions();
                                handle.update(move |st, _tx| {
                                    st.seat_agent_connected = false;
                                    st.seat_agent_error = Some(msg);
                                    st.seat_descriptor = None;
                                    st.permissions = local_perms;
                                });
                            }
                        }
                    },
                    None => {
                        let msg =
                            "Could not resolve user-private seat.sock path (set HOME or XDG_RUNTIME_DIR)"
                                .to_owned();
                        if last_connected != Some(false) {
                            last_connected = Some(false);
                            let local_perms = plugged_in_platform::probe_permissions();
                            handle.update(move |st, _tx| {
                                st.seat_agent_connected = false;
                                st.seat_agent_error = Some(msg);
                                st.seat_descriptor = None;
                                st.permissions = local_perms;
                            });
                        }
                    }
                }
                let sleep_dur = if last_desc
                    .as_ref()
                    .and_then(|d| d.active_session.as_ref())
                    .is_some()
                {
                    SEAT_POLL_ACTIVE_INTERVAL
                } else {
                    SEAT_POLL_IDLE_INTERVAL
                };
                std::thread::sleep(sleep_dur);
            }
        });
}

/// 10 Hz WAN HUD ticker: polls the live pinned viewer's `(carrier_tier, network_path)` and
/// records one waterfall bin per tick. Sleeps without touching the UI while no viewer or
/// harness session exists.
fn spawn_wan_hud_ticker(
    pinned_viewer: Arc<ArcSwapOption<crate::state::ActiveViewer>>,
    has_harness: bool,
    handle: AppHandle<ViewerState>,
    shutdown: Arc<AtomicBool>,
) {
    let _ = std::thread::Builder::new()
        .name("plugged-in-wan-hud".into())
        .spawn(move || {
            #[cfg(target_os = "macos")]
            let mut last_sound = None;
            while !shutdown.load(Ordering::Relaxed) {
                std::thread::sleep(WAN_HUD_TICK);
                let link = pinned_viewer
                    .load()
                    .as_deref()
                    .map(|v| (v.handle.carrier_tier(), v.handle.network_path()));
                if link.is_none() && !has_harness {
                    continue;
                }
                let now_us = plugged_in_media::now_monotonic_us();
                // An audio timeout must redraw even when the picture and route are static.
                #[cfg(target_os = "macos")]
                let sound_changed = {
                    let sound = pinned_viewer
                        .load()
                        .as_ref()
                        .and_then(|v| v.handle.sound_state());
                    std::mem::replace(&mut last_sound, sound) != sound
                };
                #[cfg(not(target_os = "macos"))]
                let sound_changed = false;
                handle.update_if(move |st, _tx| st.on_wan_tick(link, now_us) || sound_changed);
            }
        });
}

/// Write the flight-recorder bundle JSON (with the viewer trace drained from `telemetry`).
fn write_flight_bundle(
    path: &std::path::Path,
    snapshot: &crate::link_hud::FlightBundleSnapshot,
    telemetry: &TelemetryHub,
) -> Result<usize, String> {
    telemetry.flush_and_drain();
    let events = telemetry
        .flight_recorder()
        .to_trace_events("desktop_export");
    let ts_unix_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let json = snapshot.to_json(&events, ts_unix_s);
    std::fs::write(path, &json).map_err(|e| e.to_string())?;
    Ok(events.len())
}

/// Spawn the shared zero-copy presentation host, the pure `seat.sock` poller and, ONLY when the
/// user explicitly passed CLI harness flags, the legacy `plugged-in-session` harness.
///
/// With `harness == None` (production seat mode) no UDP socket is bound at launch: screen
/// viewing waits for an agent-authorized `ViewerSessionGrant` (ADR-004).
pub(crate) fn spawn_session(
    harness: Option<SessionConfig>,
    surface: NativeSurface,
    handle: AppHandle<ViewerState>,
) -> SessionHandle {
    // Linux NV12 DMA-BUF frames now present zero-copy directly via Rune's `push_dmabuf`, and
    // `RuneVideoBridge` initializes `HeadlessVideoRenderer` lazily only if fallback is needed.
    let bridge = RuneVideoBridge::without_wgpu();

    let gpu_label = bridge.gpu_adapter_label();
    handle.update(move |st, _tx| {
        st.telemetry.gpu_label = gpu_label;
    });

    let host = RuneScreenShareHost::new(surface, Arc::new(Mutex::new(bridge)), handle.clone());
    let harness_session = harness.map(|cfg| {
        let session = Arc::new(ScreenShareHandle::spawn(
            cfg,
            Arc::clone(&host) as Arc<dyn ScreenShareHost>,
        ));
        let weak_session = Arc::downgrade(&session);
        host.bind(move |frame_id, present_ts_us| {
            if let Some(sess) = weak_session.upgrade() {
                sess.frame_presented(frame_id, present_ts_us);
            }
        });
        session
    });
    let seat_client = UnixSeatClient::default_user().map(|c| c.with_timeout(SEAT_IO_TIMEOUT));
    let poll_shutdown = Arc::new(AtomicBool::new(false));
    spawn_seat_poller(
        seat_client.clone(),
        handle.clone(),
        Arc::clone(&poll_shutdown),
    );
    let has_harness = harness_session.is_some();
    let session = SessionHandle::new(
        host,
        harness_session,
        seat_client,
        handle.clone(),
        Arc::clone(&poll_shutdown),
    );
    spawn_wan_hud_ticker(
        Arc::clone(&session.pinned_viewer),
        has_harness,
        handle,
        poll_shutdown,
    );
    session
}

fn post_notice(handle: &AppHandle<ViewerState>, msg: String) {
    handle.update(move |st, _tx| {
        st.notice = Some(msg);
    });
}

/// Harness session for `what`, or a clear UI notice in production seat mode (never panics).
fn harness_or_notice<'a>(session: &'a SessionHandle, what: &str) -> Option<&'a ScreenShareHandle> {
    let harness = session.harness_session.as_deref();
    if harness.is_none() {
        post_notice(
            &session.app,
            format!(
                "{what} needs the explicit CLI harness (--listen / --host); production seat mode binds no direct listeners."
            ),
        );
    }
    harness
}

/// Dispatch a UI-originated `SessionCommand` into the authorized pinned viewer, the optional CLI
/// harness session, or `plugged-in-agent` over `seat.sock`.
#[allow(clippy::too_many_lines)]
pub(crate) fn dispatch_command(session: &SessionHandle, cmd: SessionCommand) {
    let seat_client = session.seat_client.as_ref();
    let handle = &session.app;
    match cmd {
        SessionCommand::ForwardInput(ev) => {
            if let Some(viewer) = session.active_pinned_viewer().as_deref() {
                // View-only grants never forward input (the host also hard-refuses it).
                if viewer.handle.allow_input() {
                    viewer.handle.forward_input(ev);
                }
            } else if let Some(harness) = session.harness_session.as_deref() {
                harness.send(plugged_in_session::SessionCommand::ForwardInput(ev));
            }
        }
        SessionCommand::ReleaseAllNow => {
            if let Some(viewer) = session.active_pinned_viewer().as_deref() {
                viewer.handle.release_all_now();
            } else if let Some(harness) = session.harness_session.as_deref() {
                harness.release_all_now();
            }
        }
        SessionCommand::ForceKeyframe => {
            if let Some(viewer) = session.active_pinned_viewer().as_deref() {
                viewer.handle.force_keyframe();
            } else if let Some(harness) = session.harness_session.as_deref() {
                harness.send(plugged_in_session::SessionCommand::ForceKeyframe);
            }
        }
        SessionCommand::StartHost { target, source } => {
            if let Some(harness) = harness_or_notice(session, "Direct host sharing") {
                harness.start_host(target, source);
            }
        }
        SessionCommand::StopHost => {
            if let Some(harness) = harness_or_notice(session, "Stopping direct host sharing") {
                harness.stop_host();
            }
        }
        SessionCommand::SetVirtualDisplay(active) => {
            if let Some(harness) = harness_or_notice(session, "Virtual display") {
                harness.send(plugged_in_session::SessionCommand::SetVirtualDisplay(
                    active,
                ));
            }
        }
        SessionCommand::DumpFlightRecorder { path, reason } => {
            if let Some(harness) = harness_or_notice(session, "Flight recorder dump") {
                harness.dump_flight_recorder(path, reason);
            }
        }
        SessionCommand::Stress(directive) => {
            if let Some(viewer) = session.active_pinned_viewer().as_deref() {
                if !viewer.handle.send_stress_directive(&directive) {
                    post_notice(
                        handle,
                        "Stress directive not sent: the pinned VO control leg is not up yet."
                            .into(),
                    );
                }
            } else {
                post_notice(
                    handle,
                    "Stress armed locally only: no authorized pinned viewer session to send STRS to."
                        .into(),
                );
            }
        }
        SessionCommand::ExportFlightBundle {
            path,
            snapshot,
            telemetry,
        } => {
            let h = handle.clone();
            let _ = std::thread::Builder::new()
                .name("plugged-in-flight-bundle".into())
                .spawn(move || {
                    let msg = match write_flight_bundle(&path, &snapshot, &telemetry) {
                        Ok(events) => format!(
                            "Flight-recorder bundle written to {} ({} waterfall bins, {events} trace events).",
                            path.display(),
                            snapshot.waterfall.len()
                        ),
                        Err(err) => format!(
                            "Flight-recorder bundle export to {} failed: {err}",
                            path.display()
                        ),
                    };
                    post_notice(&h, msg);
                });
        }
        SessionCommand::AttachViewerGrant { grant, transport } => {
            if let Err(err) = session.attach_pinned_viewer(*grant, *transport) {
                post_notice(
                    handle,
                    format!("Could not start authorized screen viewer: {err}"),
                );
            }
        }
        SessionCommand::Shutdown => {
            // Synchronous: releases held keys and joins the viewer before the app quits.
            session.shutdown_pinned_viewer_blocking();
            session.host.stop();
            if let Some(harness) = session.harness_session.as_deref() {
                harness.shutdown();
            }
        }
        SessionCommand::RequestSeatFocus(remote) => {
            let client = seat_client.cloned();
            let h = handle.clone();
            let _ = std::thread::Builder::new()
                .name("plugged-in-seat-focus".into())
                .spawn(move || {
                    let Some(client) = client else {
                        h.update(|st, _tx| {
                            st.notice = Some("seat.sock path unavailable on this platform.".into());
                        });
                        return;
                    };
                    match client.request_focus(remote) {
                        Ok(msg) => {
                            let refreshed = client.status().ok();
                            h.update(move |st, _tx| {
                                if let Some(desc) = refreshed {
                                    apply_seat_descriptor(st, desc);
                                }
                                st.notice = Some(msg);
                            });
                        }
                        Err(err) => {
                            let msg = format!("Seat focus request failed: {err}");
                            h.update(move |st, _tx| {
                                st.notice = Some(msg);
                            });
                        }
                    }
                });
        }
        SessionCommand::StopSeatSession(session_id) => {
            let client = seat_client.cloned();
            let h = handle.clone();
            let _ = std::thread::Builder::new()
                .name("plugged-in-seat-stop".into())
                .spawn(move || {
                    let Some(client) = client else {
                        h.update(|st, _tx| {
                            st.notice = Some("seat.sock path unavailable on this platform.".into());
                        });
                        return;
                    };
                    match client.stop_session(session_id) {
                        Ok(msg) => {
                            let refreshed = client.status().ok();
                            h.update(move |st, _tx| {
                                if let Some(desc) = refreshed {
                                    apply_seat_descriptor(st, desc);
                                }
                                st.notice = Some(msg);
                            });
                        }
                        Err(err) => {
                            let msg = format!("Could not stop seat session: {err}");
                            h.update(move |st, _tx| {
                                st.notice = Some(msg);
                            });
                        }
                    }
                });
        }
        SessionCommand::StopSeatScreenSession(session_id) => {
            // Stop local presentation first so input stops flowing even if seat.sock is down.
            session.retire_pinned_viewer();
            let client = seat_client.cloned();
            let h = handle.clone();
            let _ = std::thread::Builder::new()
                .name("plugged-in-seat-screen-stop".into())
                .spawn(move || {
                    let Some(client) = client else {
                        h.update(|st, _tx| {
                            st.notice = Some("seat.sock path unavailable on this platform.".into());
                        });
                        return;
                    };
                    match client.stop_screen_session(session_id) {
                        Ok(msg) => {
                            let refreshed = client.status().ok();
                            h.update(move |st, _tx| {
                                if let Some(desc) = refreshed {
                                    apply_seat_descriptor(st, desc);
                                }
                                st.notice = Some(msg);
                            });
                        }
                        Err(err) => {
                            let msg = format!("Could not stop screen-sharing session: {err}");
                            h.update(move |st, _tx| {
                                st.notice = Some(msg);
                            });
                        }
                    }
                });
        }
        SessionCommand::RefreshSeat => {
            let client = seat_client.cloned();
            let h = handle.clone();
            let _ = std::thread::Builder::new()
                .name("plugged-in-seat-refresh".into())
                .spawn(move || match client.as_ref().map(SeatClient::status) {
                    Some(Ok(desc)) => {
                        h.update(move |st, _tx| {
                            apply_seat_descriptor(st, desc);
                            st.notice = Some("Refreshed live status from plugged-in-agent.".into());
                        });
                    }
                    Some(Err(err)) => {
                        let msg = err.to_string();
                        let fresh = plugged_in_platform::probe_permissions();
                        h.update(move |st, _tx| {
                            st.seat_agent_connected = false;
                            st.seat_agent_error = Some(msg.clone());
                            st.seat_descriptor = None;
                            st.permissions = fresh;
                            st.notice = Some(format!(
                                "plugged-in-agent not reachable ({msg}); showing local probe."
                            ));
                        });
                    }
                    None => {
                        let fresh = plugged_in_platform::probe_permissions();
                        h.update(move |st, _tx| {
                            st.permissions = fresh;
                            st.notice = Some("Refreshed local OS permission statuses.".into());
                        });
                    }
                });
        }
        SessionCommand::RequestPermission(kind) => {
            let client = seat_client.cloned();
            let h = handle.clone();
            let _ = std::thread::Builder::new()
                .name("plugged-in-perms-request".into())
                .spawn(move || {
                    if let Some(ref client) = client {
                        match client.request_permission(kind) {
                            Ok(desc) => {
                                let perm_title = desc.permissions.display_title(kind).to_owned();
                                let app_name = desc.permissions.responsible_app.clone();
                                h.update(move |st, _tx| {
                                    apply_seat_descriptor(st, desc);
                                    st.notice = Some(format!(
                                        "Requested {perm_title} for {app_name} via plugged-in-agent."
                                    ));
                                });
                                // Poll agent status for 60 s so live Accessibility toggle turns green automatically.
                                if cfg!(target_os = "macos") && kind == PermissionKind::Accessibility
                                {
                                    for _ in 0..120 {
                                        std::thread::sleep(Duration::from_millis(500));
                                        if let Ok(fresh_desc) = client.status()
                                            && fresh_desc.permissions.status(kind)
                                                == PermissionStatus::Granted
                                        {
                                            let title = fresh_desc
                                                .permissions
                                                .display_title(kind)
                                                .to_owned();
                                            h.update(move |st, _tx| {
                                                apply_seat_descriptor(st, fresh_desc);
                                                st.notice = Some(format!(
                                                    "{title} granted! Plugged-In Agent is ready."
                                                ));
                                            });
                                            break;
                                        }
                                    }
                                }
                                return;
                            }
                            Err(err) => {
                                let msg = format!(
                                    "plugged-in-agent permission request failed ({err}); falling back to local settings."
                                );
                                h.update(move |st, _tx| {
                                    st.notice = Some(msg);
                                });
                            }
                        }
                    }

                    // Fallback when plugged-in-agent is not yet running.
                    let req_err = plugged_in_platform::request_and_open_settings(kind).err();
                    let fresh = plugged_in_platform::probe_permissions();
                    let err_msg = req_err.map(|e| format!("{}: {e}", kind.title()));
                    h.update(move |st, _tx| {
                        st.permissions = fresh;
                        if let Some(msg) = err_msg {
                            st.notice = Some(msg);
                        }
                    });
                });
        }
        SessionCommand::RevealAgentInFinder => {
            let client = seat_client.cloned();
            let h = handle.clone();
            let _ = std::thread::Builder::new()
                .name("plugged-in-reveal-finder".into())
                .spawn(move || {
                    if let Some(ref client) = client
                        && let Ok(msg) = client.reveal_agent_in_finder()
                    {
                        h.update(move |st, _tx| {
                            st.notice = Some(msg);
                        });
                        return;
                    }
                    let msg = match plugged_in_platform::reveal_current_app_in_finder() {
                        Ok(()) => "Revealed Plugged-In.app in Finder (install Plugged-In Agent.app for single-owner seat control)."
                            .into(),
                        Err(err) => format!("Could not reveal app in Finder: {err}"),
                    };
                    h.update(move |st, _tx| {
                        st.notice = Some(msg);
                    });
                });
        }
        SessionCommand::RelaunchApp => {
            let h = handle.clone();
            let _ = std::thread::Builder::new()
                .name("plugged-in-relaunch".into())
                .spawn(move || {
                    if let Err(err) = plugged_in_platform::relaunch_current_app() {
                        let msg = format!("Relaunch unavailable: {err}");
                        h.update(move |st, _tx| {
                            st.notice = Some(msg);
                        });
                    }
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use plugged_in_protocol::{PermissionStatus, SeatRequest, SeatResponse};
    use plugged_in_seat_client::{FakeSeatClient, SeatClientError};

    use super::*;
    use crate::state::{fixture_permission_report, fixture_seat_descriptor};

    const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    fn descriptor_v(version: u32) -> SeatDescriptor {
        let perms = fixture_permission_report(
            PermissionStatus::Granted,
            PermissionStatus::Granted,
            PermissionStatus::Missing,
        );
        let mut desc = fixture_seat_descriptor(perms, None);
        desc.protocol_version = version;
        desc
    }

    fn fake_client() -> FakeSeatClient {
        FakeSeatClient::new(descriptor_v(SEAT_PROTOCOL_VERSION))
    }

    #[test]
    fn apply_seat_descriptor_accepts_v1_and_v2_rejects_v0_and_v3() {
        for version in [1, 2] {
            let mut st = ViewerState {
                seat_agent_connected: false,
                ..ViewerState::default()
            };
            apply_seat_descriptor(&mut st, descriptor_v(version));
            assert!(st.seat_agent_connected, "v{version} must be accepted");
            assert!(st.seat_agent_error.is_none());
            assert_eq!(
                st.seat_descriptor.as_ref().map(|d| d.protocol_version),
                Some(version)
            );
        }
        for version in [0, 3] {
            let mut st = ViewerState::default();
            apply_seat_descriptor(&mut st, descriptor_v(version));
            assert!(!st.seat_agent_connected, "v{version} must be rejected");
            assert!(st.seat_descriptor.is_none());
            let err = st.seat_agent_error.expect("rejection explains itself");
            assert!(
                err.contains(&format!("v{version}")) && err.contains("v1..=v2"),
                "unclear error: {err}"
            );
        }
    }

    #[test]
    fn prepare_rejects_unadvertisable_host_dials_viewer_ip_before_contacting_agent() {
        let fake = fake_client();
        let err = prepare_seat_screen_viewer(
            &fake,
            "scr-bad-ip".into(),
            "maybe".into(),
            "display".into(),
            true,
            ScreenDialDirection::HostDialsViewer,
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            false,
        )
        .expect_err("unspecified HostDialsViewer bind IP must fail closed");
        assert!(err.contains("unspecified"), "{err}");
        assert!(
            fake.recorded_requests().is_empty(),
            "the agent must never see an offer for unadvertisable endpoints"
        );
    }

    #[test]
    fn host_dials_viewer_candidates_are_explicit_and_fail_closed() {
        let ctrl: SocketAddr = "127.0.0.1:41500".parse().expect("addr");
        let media: SocketAddr = "127.0.0.1:41501".parse().expect("addr");
        let (c, m) = viewer_listener_candidates(ctrl, media, true).expect("loopback harness");
        assert_eq!(
            c,
            vec![CandidateAddr {
                addr: ctrl,
                kind: CandidateKind::DirectLan
            }]
        );
        assert_eq!(
            m,
            vec![CandidateAddr {
                addr: media,
                kind: CandidateKind::DirectLan
            }]
        );

        // Loopback is never advertised to a remote host; LAN is never accepted as loopback-only.
        assert!(viewer_listener_candidates(ctrl, media, false).is_err());
        let lan_c: SocketAddr = "192.168.0.10:41500".parse().expect("addr");
        let lan_m: SocketAddr = "192.168.0.10:41501".parse().expect("addr");
        assert!(viewer_listener_candidates(lan_c, lan_m, true).is_err());
        let (c, _) = viewer_listener_candidates(lan_c, lan_m, false).expect("LAN");
        assert_eq!(c[0].kind, CandidateKind::DirectLan);

        // Tailscale addresses are classified as such (swd rejects CGNAT `direct_lan`).
        let ts_c: SocketAddr = "100.101.102.103:41500".parse().expect("addr");
        let ts_m: SocketAddr = "[fd7a:115c:a1e0::1]:41501".parse().expect("addr");
        let (c, m) = viewer_listener_candidates(ts_c, ts_m, false).expect("tailscale");
        assert_eq!(c[0].kind, CandidateKind::Tailscale);
        assert_eq!(m[0].kind, CandidateKind::Tailscale);

        // Unspecified binds, zero ports, and a shared socket for both legs are rejected.
        let any_c: SocketAddr = "0.0.0.0:41500".parse().expect("addr");
        let any_m: SocketAddr = "0.0.0.0:41501".parse().expect("addr");
        assert!(viewer_listener_candidates(any_c, any_m, false).is_err());
        let zero: SocketAddr = "192.168.0.10:0".parse().expect("addr");
        assert!(viewer_listener_candidates(zero, lan_m, false).is_err());
        assert!(viewer_listener_candidates(lan_c, lan_c, false).is_err());
    }

    /// Seat client whose `CommitScreenViewer` succeeds without a `ViewerSessionGrant`.
    #[derive(Debug)]
    struct GrantlessSeatClient;

    impl SeatClient for GrantlessSeatClient {
        fn request(&self, req: &SeatRequest) -> Result<SeatResponse, SeatClientError> {
            match req {
                SeatRequest::CommitScreenViewer { .. } => Ok(SeatResponse::ScreenCommitted {
                    connected: true,
                    message: "legacy commit".into(),
                    viewer_grant: None,
                }),
                other => Ok(SeatResponse::Error {
                    code: "unexpected".into(),
                    message: format!("{other:?}"),
                }),
            }
        }
    }

    #[test]
    fn commit_without_viewer_grant_fails_closed() {
        let fake = fake_client();
        let mut answer = fake
            .accept_screen_offer(ScreenShareOffer {
                protocol_version: SEAT_PROTOCOL_VERSION,
                session_id: "scr-grantless".into(),
                pin_scheme: PinScheme::SpkiDerSha256V2,
                direction: ScreenDialDirection::ViewerDialsHost,
                viewer_node_id: "aa".repeat(32),
                viewer_media_node_id: Some("bb".repeat(32)),
                viewer_label: "viewer".into(),
                source_mode: "display".into(),
                permissions: ScreenPermission::ViewOnly,
                allow_input: false,
                control_candidates: Vec::new(),
                media_candidates: Vec::new(),
                candidates: Vec::new(),
                session_binding_token: "ab".repeat(16),
                expires_at_unix_s: u64::MAX,
                ttl_secs: 30,
                ..ScreenShareOffer::default()
            })
            .expect("fake answer");
        answer.session_id = "scr-grantless".into();
        let err = commit_seat_screen_viewer_grant(&GrantlessSeatClient, "scr-grantless", answer)
            .expect_err("missing grant must fail closed");
        assert!(err.contains("without a ViewerSessionGrant"), "{err}");
    }

    #[test]
    fn on_rtt_ms_coalesces_lock_free_into_on_stats_and_syncs_input_count() {
        let app = rune::App::new(rune::AppSpec::new(
            "rtt-coalesce-test",
            (640.0, 480.0),
            ViewerState::default,
            crate::ui::view,
        ));
        let host = RuneScreenShareHost::new(
            NativeSurface::new(),
            Arc::new(Mutex::new(RuneVideoBridge::without_wgpu())),
            app.handle(),
        );
        assert_eq!(host.take_pending_rtt_ms(), None);

        // Multiple high-frequency RTT samples coalesce latest-wins; non-finite values are ignored.
        host.on_rtt_ms(12.5);
        host.on_rtt_ms(4.25);
        host.on_rtt_ms(f64::NAN);
        host.on_rtt_ms(f64::INFINITY);
        host.on_rtt_ms(3.75);
        let drained = host.take_pending_rtt_ms();
        assert_eq!(drained, Some(3.75));
        assert_eq!(host.take_pending_rtt_ms(), None);

        // Applying one stats tick updates RTT and flushes the atomic live input counter together.
        let mut st = ViewerState::scene_viewer_live();
        st.send_input_kind(plugged_in_protocol::InputKind::MouseAbs, 0, 10, 20);
        st.send_input_kind(plugged_in_protocol::InputKind::MouseAbs, 0, 15, 25);
        assert_eq!(st.input_events_sent, 1_240);
        assert_eq!(st.live_input_events_sent(), 1_242);

        let stats = SessionStats {
            status: SessionLinkStatus::Live,
            width: 1920,
            height: 1080,
            fps: 60.0,
            bitrate_mbps: 14.5,
            decode_ms: 1.8,
            gpu_ms: 0.4,
            zero_copy: true,
            used_nv12_renderer: false,
            frames_rendered: 500,
            fec_recovered: 1,
            needs_keyframe: false,
            notice: None,
        };
        apply_stats_update(&mut st, stats, drained);
        assert!((st.telemetry.rtt_ms - 3.75).abs() < 1e-9);
        assert_eq!(st.input_events_sent, 1_242);
        assert!(st.telemetry.zero_copy);

        // Disconnecting / stopping clears any stale pending RTT.
        host.on_rtt_ms(99.0);
        host.stop();
        assert_eq!(host.take_pending_rtt_ms(), None);
        host.on_rtt_ms(88.0);
        host.on_peer_disconnected(SocketAddr::from(([127, 0, 0, 1], 24940)));
        assert_eq!(host.take_pending_rtt_ms(), None);
    }

    #[test]
    fn apply_stats_update_skips_redundant_rebuilds_when_hud_hidden_or_metrics_unchanged() {
        let mut st = ViewerState::scene_viewer_live();
        st.show_hud = false;
        st.waterfall.visible = false;
        st.telemetry.rtt_ms = 4.1;

        let base = SessionStats {
            status: SessionLinkStatus::Live,
            width: 1920,
            height: 1080,
            fps: 120.0,
            bitrate_mbps: 24.5,
            decode_ms: 1.8,
            gpu_ms: 0.4,
            zero_copy: true,
            used_nv12_renderer: false,
            frames_rendered: 5_000,
            fec_recovered: 0,
            needs_keyframe: false,
            notice: None,
        };
        // With HUD and waterfall hidden, changing hidden video stats without a visible RTT/status/notice
        // delta updates state without triggering a full Rune UI rebuild.
        assert!(
            !apply_stats_update(&mut st, base.clone(), Some(4.12)),
            "HUD-off stats tick with unchanged rounded RTT (4.1 ms) must skip UI rebuild"
        );
        assert_eq!(st.telemetry.frames_rendered, 5_000);
        assert!(
            apply_stats_update(&mut st, base.clone(), Some(4.3)),
            "visible top-bar RTT change (4.1 -> 4.3 ms) must rebuild"
        );

        // With HUD visible, identical ticks skip rebuild while visible metric deltas rebuild.
        st.show_hud = true;
        assert!(
            !apply_stats_update(&mut st, base.clone(), None),
            "unchanged HUD-on stats tick must skip UI rebuild"
        );
        let mut next = base.clone();
        next.fps = 118.0;
        assert!(
            apply_stats_update(&mut st, next, None),
            "visible HUD fps change must trigger UI rebuild"
        );

        // On Peers tab, new forwarded input events trigger a rebuild while unchanged ticks skip.
        st.tab = ShellTab::Peers;
        assert!(!apply_stats_update(&mut st, base.clone(), None));
        st.send_input_kind(plugged_in_protocol::InputKind::MouseAbs, 0, 100, 200);
        assert!(apply_stats_update(&mut st, base, None));
    }

    mod live {
        use std::sync::atomic::AtomicUsize;

        use plugged_in_protocol::is_valid_session_binding_token;

        use super::*;

        #[derive(Default)]
        struct CountingSink {
            disconnected: AtomicUsize,
        }

        impl ScreenShareHost for CountingSink {
            fn on_video_frame(&self, _frame: &VideoFrame, _is_warmup: bool) -> FramePresentation {
                FramePresentation::default()
            }

            fn on_peer_disconnected(&self, _listen_addr: SocketAddr) {
                self.disconnected.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn run_seat_viewer_handoff(direction: ScreenDialDirection, allow_input: bool) {
            let fake = fake_client();
            let sid = format!("scr-e2e-{direction:?}").to_lowercase();
            let prepared = prepare_seat_screen_viewer(
                &fake,
                sid.clone(),
                "maybe".into(),
                "display".into(),
                allow_input,
                direction,
                LOOPBACK,
                true,
            )
            .expect("prepare seat screen viewer");

            // Distinct VO / VI identities, both pinned in the v2 offer.
            let (ctrl_peer, media_peer) = prepared.transport.peers();
            let ctrl_id = ctrl_peer.node_id().to_hex();
            let media_id = media_peer.node_id().to_hex();
            assert_ne!(ctrl_id, media_id, "VO and VI must use distinct identities");
            let offer = prepared.offer.clone();
            assert_eq!(offer.protocol_version, SEAT_PROTOCOL_VERSION);
            assert_eq!(offer.session_id, sid);
            assert_eq!(offer.direction, direction);
            assert_eq!(offer.viewer_node_id, ctrl_id);
            assert_eq!(
                offer.viewer_media_node_id.as_deref(),
                Some(media_id.as_str())
            );
            assert!(
                offer.candidates.is_empty(),
                "no legacy single-array candidates"
            );
            match direction {
                ScreenDialDirection::ViewerDialsHost => {
                    assert!(offer.control_candidates.is_empty());
                    assert!(offer.media_candidates.is_empty());
                }
                ScreenDialDirection::HostDialsViewer => {
                    let ctrl_addr = ctrl_peer.local_addr().expect("ctrl addr");
                    let media_addr = media_peer.local_addr().expect("media addr");
                    assert_ne!(ctrl_addr.port(), media_addr.port());
                    assert_eq!(offer.control_candidates.len(), 1);
                    assert_eq!(offer.media_candidates.len(), 1);
                    assert_eq!(offer.control_candidates[0].addr, ctrl_addr);
                    assert_eq!(offer.media_candidates[0].addr, media_addr);
                }
            }
            assert!(fake.recorded_requests().iter().any(|req| matches!(
                req,
                SeatRequest::PrepareScreenViewer {
                    viewer_node_id: Some(_),
                    viewer_media_node_id: Some(_),
                    ..
                }
            )));

            let answer = fake.accept_screen_offer(offer).expect("host answer");
            let sink = Arc::new(CountingSink::default());
            let (grant, handle) = commit_and_attach_seat_screen_viewer(
                &fake,
                prepared,
                answer,
                Arc::clone(&sink) as Arc<dyn ScreenShareHost>,
                Some(Arc::new(TelemetryHub::in_memory())),
            )
            .expect("commit and attach");

            // Wave 6: the live handle reports a carrier tier and accepts stress directives
            // without panicking before the `VO` leg is up.
            let _ = handle.carrier_tier();
            let _ = handle.network_path();
            let _ = handle.send_stress_directive(&plugged_in_protocol::StressDirective::Stop);

            assert_eq!(grant.session_id, sid);
            assert_eq!(grant.direction, direction);
            assert!(is_valid_session_binding_token(&grant.session_binding_token));
            assert_eq!(grant.host_node_id, "33".repeat(32));
            assert_eq!(
                grant.host_media_node_id.as_deref(),
                Some("44".repeat(32).as_str())
            );
            let expected_perm = if allow_input {
                ScreenPermission::Interactive
            } else {
                ScreenPermission::ViewOnly
            };
            assert_eq!(grant.permissions, expected_perm);
            assert_eq!(handle.allow_input(), allow_input);

            // Clean shutdown: dropping the last handle joins the viewer thread.
            handle.shutdown();
            drop(handle);
            assert!(
                sink.disconnected.load(Ordering::SeqCst) >= 1,
                "viewer must report disconnect on shutdown"
            );
        }

        #[test]
        fn seat_viewer_handoff_viewer_dials_host_interactive() {
            run_seat_viewer_handoff(ScreenDialDirection::ViewerDialsHost, true);
        }

        #[test]
        fn seat_viewer_handoff_host_dials_viewer_view_only() {
            run_seat_viewer_handoff(ScreenDialDirection::HostDialsViewer, false);
        }
    }
}
