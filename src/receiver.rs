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
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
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
    SessionStats, SessionTransportKind, TelemetryHub, spawn_pinned_viewer,
};
use rune::{AppHandle, NativeSurface};

use crate::link_hud::LinkRoute;
use crate::state::{ConnectionStatus, SessionCommand, SessionHandle, ShellTab, ViewerState};

const SEAT_POLL_ACTIVE_INTERVAL: Duration = Duration::from_millis(750);
const SEAT_POLL_IDLE_INTERVAL: Duration = Duration::from_millis(2000);
const SEAT_IO_TIMEOUT: Duration = Duration::from_secs(4);
/// 10 Hz WAN HUD tick: live `CarrierTier` / `NetworkPath` poll plus one waterfall bin.
const WAN_HUD_TICK: Duration = Duration::from_millis(100);
/// Longest the exit teardown may hold the calling (UI) thread: the `ReleaseAll` burst, this
/// viewer's `seat.sock` lease stop and the viewer join together. A close must finish in 3 s.
pub(crate) const EXIT_TEARDOWN_BUDGET: Duration = Duration::from_millis(2500);
/// Sentinel `AtomicU64` bit pattern (quiet NaN, never equal to any finite `f64::to_bits()`) for
/// `RuneScreenShareHost::pending_rtt_ms_bits` when no coalesced RTT sample is pending.
const RTT_UNSET_BITS: u64 = u64::MAX;

/// Which viewer a presentation host belongs to.
///
/// A viewer's callbacks queue their state changes for the UI thread. A change that was
/// queued by one viewer can run after its replacement is installed, so each queued update
/// checks its scope when it runs, not when it is queued.
#[derive(Clone)]
pub(crate) struct ViewerScope(Option<(Arc<AtomicU64>, u64)>);

impl ViewerScope {
    /// The shared host of the CLI harness session, which is never replaced.
    const fn shared() -> Self {
        Self(None)
    }

    /// The pinned viewer that was started as `generation` of the `current` counter.
    pub(crate) fn viewer(current: Arc<AtomicU64>, generation: u64) -> Self {
        Self(Some((current, generation)))
    }

    /// No later viewer has been started, and this one has not been retired.
    fn is_current(&self) -> bool {
        self.0
            .as_ref()
            .is_none_or(|(current, generation)| current.load(Ordering::Acquire) == *generation)
    }
}

/// Each viewer owns its surface and observer. Only the GPU bridge is shared.
pub(crate) struct RuneScreenShareHost {
    pub(crate) surface: NativeSurface,
    pub(crate) waker: OnceLock<rune::Waker>,
    scope: ViewerScope,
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
    pub(crate) fn scope(&self) -> ViewerScope {
        self.scope.clone()
    }

    fn new(
        surface: NativeSurface,
        bridge: Arc<Mutex<RuneVideoBridge>>,
        handle: AppHandle<ViewerState>,
        scope: ViewerScope,
    ) -> Arc<Self> {
        let host = Arc::new(Self {
            surface,
            scope,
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

    pub(crate) fn for_viewer(&self, scope: ViewerScope) -> Arc<Self> {
        // clear() cannot retract a draw already acquired by Rune. Keep each
        // surface and its observer together for their entire lifetime.
        let surface = NativeSurface::new();
        if let Some(waker) = self.waker.get() {
            surface.set_waker(waker.clone());
        }
        Self::new(surface, self.bridge.clone(), self.handle.clone(), scope)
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
    if prev_status != ConnectionStatus::Waiting && st.status == ConnectionStatus::Waiting {
        // The canvas unmounts with the stream and can no longer hear a key or button come up.
        st.release_all_remote();
    }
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

/// The queued UI update for one stats tick of the viewer in `scope`.
///
/// A viewer that was replaced after it queued the tick changes nothing. Its `Waiting` would
/// otherwise send a `ReleaseAll` to the replacement and drop the keys held there.
fn stats_update(
    scope: ViewerScope,
    stats: SessionStats,
    pending_rtt_ms: Option<f64>,
) -> impl FnOnce(&mut ViewerState) -> bool + Send + 'static {
    move |st| scope.is_current() && apply_stats_update(st, stats, pending_rtt_ms)
}

/// The queued UI update for the peer of the viewer in `scope` going away.
///
/// The session is still the current one, so what the host holds is released before it is
/// forgotten. The stats tick that follows finds `Waiting` already set and releases nothing.
fn disconnect_update(
    scope: ViewerScope,
    listen_addr: SocketAddr,
) -> impl FnOnce(&mut ViewerState) + Send + 'static {
    move |st| {
        if !scope.is_current() {
            return;
        }
        st.release_all_remote();
        st.reset_viewer();
        st.telemetry.peer_label = if st.listen_addr.is_some() {
            format!("listening on {listen_addr}")
        } else {
            format!("seat viewer idle ({listen_addr})")
        };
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
        let scope = self.scope.clone();
        self.handle.update_if(move |st, _tx| {
            if !scope.is_current() {
                return false;
            }
            // The 10 Hz tick overrides this with the live pinned viewer's `CarrierTier`.
            st.telemetry.route = route;
            st.telemetry.transport_label = label;
            true
        });
    }

    fn on_peer_connected(&self, peer_addr: SocketAddr) {
        let peer_str = peer_addr.to_string();
        let scope = self.scope.clone();
        self.handle.update_if(move |st, _tx| {
            if !scope.is_current() {
                return false;
            }
            st.status = ConnectionStatus::Live;
            st.video_peer_connected = true;
            st.telemetry.peer_label = peer_str;
            true
        });
    }

    fn on_peer_disconnected(&self, listen_addr: SocketAddr) {
        self.pending_rtt_ms_bits
            .store(RTT_UNSET_BITS, Ordering::Release);
        self.frames().disconnect();
        self.surface.clear();
        let update = disconnect_update(self.scope.clone(), listen_addr);
        self.handle.update(move |st, _tx| update(st));
    }

    fn on_stats(&self, stats: SessionStats) {
        let update = stats_update(self.scope.clone(), stats, self.take_pending_rtt_ms());
        self.handle.update_if(move |st, _tx| update(st));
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
            let scope = self.scope.clone();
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
                if !scope.is_current() {
                    return false;
                }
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
    Ok(spawn_pinned_viewer(cfg, host))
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

/// The part of a live viewer that the exit teardown drives.
pub(crate) trait ViewerExit: Send + Sync + 'static {
    /// Send the ungated `ReleaseAll` burst on the input channel now.
    fn release_held_inputs(&self);
    /// Ask the viewer to stop. Never blocks.
    fn request_shutdown(&self);
    /// Block until the viewer's own threads have ended. This must not depend on who else
    /// holds the viewer: the WAN HUD ticker or a presentation callback can hold a clone.
    fn wait_stopped(&self);
}

/// How one bounded step of the exit teardown ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExitStep {
    /// Nothing to do: no viewer, or no `seat.sock` client.
    Skipped,
    Done,
    /// The step ran and reported an error (the agent refused, or `seat.sock` is down).
    Failed,
    /// Still running when the budget ran out. It finishes, or dies with the process.
    TimedOut,
}

/// What the exit teardown did. Every step is `Skipped` when no viewer was live or starting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExitTeardown {
    /// `stop_screen_session(Some(session_id))` for this viewer's lease.
    pub(crate) seat_stop: ExitStep,
    /// The viewer's threads have ended.
    pub(crate) viewer_join: ExitStep,
    /// A viewer start was in flight. It was refused and gave its lease back (`Done`), or was
    /// still at it when the budget ran out. [`run_exit_teardown`] leaves this `Skipped`:
    /// `SessionHandle::teardown` knows the starts in flight and fills it in.
    pub(crate) startup: ExitStep,
}

impl ExitTeardown {
    /// No step was still running when the budget ran out.
    #[must_use]
    pub(crate) fn complete(&self) -> bool {
        self.seat_stop != ExitStep::TimedOut
            && self.viewer_join != ExitStep::TimedOut
            && self.startup != ExitStep::TimedOut
    }
}

/// Release, stop and join a live viewer for window close or app quit, holding the calling
/// thread until `deadline` at the latest.
///
/// Order, with `viewer` as `(viewer, session_id)`:
/// 1. `ReleaseAll` on the input channel, on this thread, before anything is torn down.
/// 2. A non-blocking shutdown request, then `stop_presenting`.
/// 3. `stop_screen_session(Some(session_id))` for exactly this viewer's lease (never `None`,
///    which would stop whatever session the agent has), and the viewer join. Both block, so
///    each runs on its own thread and this thread only waits for them until the deadline.
///
/// The join is [`ViewerExit::wait_stopped`]: it reports `Done` when the viewer's threads
/// have ended, not when this function's clone of the viewer is dropped.
///
/// With no viewer nothing is sent: an agent session this app does not own is left alone.
pub(crate) fn run_exit_teardown<V, C>(
    viewer: Option<(Arc<V>, String)>,
    seat_client: Option<C>,
    deadline: Instant,
    stop_presenting: impl FnOnce(),
) -> ExitTeardown
where
    V: ViewerExit,
    C: SeatClient + 'static,
{
    let Some((viewer, session_id)) = viewer else {
        stop_presenting();
        return ExitTeardown {
            seat_stop: ExitStep::Skipped,
            viewer_join: ExitStep::Skipped,
            startup: ExitStep::Skipped,
        };
    };
    viewer.release_held_inputs();
    viewer.request_shutdown();
    stop_presenting();

    let (done, steps) = mpsc::channel::<(bool, ExitStep)>();
    let mut seat_stop = ExitStep::Skipped;
    let mut waiting = 0_u8;
    if let Some(client) = seat_client {
        let done = done.clone();
        let spawned = std::thread::Builder::new()
            .name("plugged-in-exit-seat-stop".into())
            .spawn(move || {
                let step = match client.stop_screen_session(Some(session_id)) {
                    Ok(_) => ExitStep::Done,
                    Err(_) => ExitStep::Failed,
                };
                let _ = done.send((true, step));
            });
        if spawned.is_ok() {
            seat_stop = ExitStep::TimedOut;
            waiting += 1;
        } else {
            seat_stop = ExitStep::Failed;
        }
    }

    // Waiting for the viewer's threads is unbounded, and so is dropping the last handle,
    // which joins them. The viewer sits in a slot so that a failed spawn leaves it here to be
    // leaked instead of joined inline.
    let slot = Arc::new(Mutex::new(Some(viewer)));
    let joiner = Arc::clone(&slot);
    let spawned = std::thread::Builder::new()
        .name("plugged-in-exit-viewer-join".into())
        .spawn(move || {
            let viewer = joiner.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(viewer) = viewer {
                // Dropping this clone proves nothing while another one is held elsewhere.
                // `Done` is sent only after the viewer's own threads have ended.
                viewer.wait_stopped();
                drop(viewer);
            }
            let _ = done.send((false, ExitStep::Done));
        });
    let mut viewer_join = if spawned.is_ok() {
        waiting += 1;
        ExitStep::TimedOut
    } else {
        // `ReleaseAll` and the shutdown request are already out; the process is ending.
        std::mem::forget(slot.lock().unwrap_or_else(PoisonError::into_inner).take());
        ExitStep::Failed
    };

    while waiting > 0 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match steps.recv_timeout(remaining) {
            Ok((true, step)) => seat_stop = step,
            Ok((false, step)) => viewer_join = step,
            Err(_) => break,
        }
        waiting -= 1;
    }
    ExitTeardown {
        seat_stop,
        viewer_join,
        startup: ExitStep::Skipped,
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
            while !shutdown.load(Ordering::Relaxed) {
                std::thread::sleep(WAN_HUD_TICK);
                let sampled = pinned_viewer.load().as_deref().map(|v| {
                    (
                        v.scope(),
                        (v.handle.carrier_tier(), v.handle.network_path()),
                    )
                });
                if sampled.is_none() && !has_harness {
                    continue;
                }
                let (scope, link) = match sampled {
                    Some((scope, link)) => (Some(scope), Some(link)),
                    None => (None, None),
                };
                let now_us = plugged_in_media::now_monotonic_us();
                handle.update_if(move |st, _tx| {
                    if scope.as_ref().is_some_and(|s| !s.is_current()) {
                        return false;
                    }
                    st.on_wan_tick(link, now_us)
                });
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

    let host = RuneScreenShareHost::new(
        surface,
        Arc::new(Mutex::new(bridge)),
        handle.clone(),
        ViewerScope::shared(),
    );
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
            // Synchronous and bounded: releases held keys, stops this viewer's lease and joins
            // the viewer before the app quits. The close and quit hooks share this path.
            let _ = session.teardown();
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
            ViewerScope::shared(),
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

    type ExitLog = Arc<Mutex<Vec<String>>>;

    fn note(log: &ExitLog, what: impl Into<String>) {
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(what.into());
    }

    fn noted(log: &ExitLog) -> Vec<String> {
        log.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Longest a test waits for another thread to reach a point it must reach.
    const WAIT: Duration = Duration::from_secs(5);

    /// The stand-in viewer thread of an [`ExitProbe`]: it runs until the test ends it.
    struct StopGate {
        /// Told when the exit teardown has started to wait for the viewer thread.
        waiting: mpsc::Sender<()>,
        /// Closed or sent to by the test when the viewer thread ends.
        stopped: Mutex<mpsc::Receiver<()>>,
    }

    /// Stand-in viewer: logs what the exit teardown asks of it, and the drop of its last
    /// clone. Without a gate its thread has already ended.
    struct ExitProbe {
        log: ExitLog,
        gate: Option<StopGate>,
    }

    impl ExitProbe {
        fn stopped(log: &ExitLog) -> Arc<Self> {
            Arc::new(Self {
                log: Arc::clone(log),
                gate: None,
            })
        }

        /// A probe whose viewer thread is still running, the receiver that hears the exit
        /// teardown start to wait for it, and the sender that ends it.
        fn running(log: &ExitLog) -> (Arc<Self>, mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (waiting, is_waiting) = mpsc::channel();
            let (stop, stopped) = mpsc::channel();
            let probe = Arc::new(Self {
                log: Arc::clone(log),
                gate: Some(StopGate {
                    waiting,
                    stopped: Mutex::new(stopped),
                }),
            });
            (probe, is_waiting, stop)
        }
    }

    impl ViewerExit for ExitProbe {
        fn release_held_inputs(&self) {
            note(&self.log, "release_all_now");
        }

        fn request_shutdown(&self) {
            note(&self.log, "request_shutdown");
        }

        fn wait_stopped(&self) {
            if let Some(gate) = &self.gate {
                let _ = gate.waiting.send(());
                let _ = gate
                    .stopped
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .recv();
            }
            note(&self.log, "viewer_stopped");
        }
    }

    impl Drop for ExitProbe {
        fn drop(&mut self) {
            note(&self.log, "last_clone_dropped");
        }
    }

    /// Seat client that logs each `StopScreenSession`. With `hold` it then reports on
    /// `asked` and blocks inside the request until the test lets go, like an agent that
    /// stopped answering.
    #[derive(Debug)]
    struct ExitSeatClient {
        log: ExitLog,
        hold: Option<(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>)>,
    }

    impl SeatClient for ExitSeatClient {
        fn request(&self, req: &SeatRequest) -> Result<SeatResponse, SeatClientError> {
            match req {
                SeatRequest::StopScreenSession { session_id } => {
                    note(&self.log, format!("stop_screen_session({session_id:?})"));
                    if let Some((asked, hold)) = &self.hold {
                        let _ = asked.send(());
                        let _ = hold.lock().unwrap_or_else(PoisonError::into_inner).recv();
                    }
                    Ok(SeatResponse::Ok {
                        message: "stopped".into(),
                    })
                }
                other => Ok(SeatResponse::Error {
                    code: "unexpected".into(),
                    message: format!("{other:?}"),
                }),
            }
        }
    }

    #[test]
    fn exit_teardown_releases_before_shutdown_and_stops_the_exact_session() {
        let log = ExitLog::default();
        let viewer = ExitProbe::stopped(&log);
        let client = ExitSeatClient {
            log: Arc::clone(&log),
            hold: None,
        };
        let presenting = Arc::clone(&log);
        let outcome = run_exit_teardown(
            Some((viewer, "scr-exit-7".to_owned())),
            Some(client),
            Instant::now() + WAIT,
            move || note(&presenting, "stop_presenting"),
        );
        assert_eq!(
            outcome,
            ExitTeardown {
                seat_stop: ExitStep::Done,
                viewer_join: ExitStep::Done,
                startup: ExitStep::Skipped,
            }
        );
        assert!(outcome.complete());

        // ReleaseAll goes out first, on the calling thread, before anything is torn down.
        let seen = noted(&log);
        assert_eq!(
            seen[..3],
            ["release_all_now", "request_shutdown", "stop_presenting"]
        );
        // The lease stop names this session (never `None`) and the viewer is joined. The two
        // run side by side, so only their presence is fixed, not their order.
        let mut rest = seen[3..].to_vec();
        rest.sort();
        assert_eq!(
            rest,
            [
                "last_clone_dropped",
                "stop_screen_session(Some(\"scr-exit-7\"))",
                "viewer_stopped",
            ]
        );
    }

    #[test]
    fn exit_teardown_without_a_viewer_never_touches_the_agent() {
        let log = ExitLog::default();
        let client = ExitSeatClient {
            log: Arc::clone(&log),
            hold: None,
        };
        let outcome =
            run_exit_teardown::<ExitProbe, _>(None, Some(client), Instant::now() + WAIT, || {});
        assert_eq!(
            outcome,
            ExitTeardown {
                seat_stop: ExitStep::Skipped,
                viewer_join: ExitStep::Skipped,
                startup: ExitStep::Skipped,
            }
        );
        assert!(
            noted(&log).is_empty(),
            "a screen session this app does not own must not be stopped"
        );
    }

    /// The viewer join is held open here on purpose, so the only step that can end is the
    /// one under test and the outcome does not depend on thread scheduling.
    #[test]
    fn exit_teardown_returns_at_the_deadline_when_the_agent_hangs() {
        const BUDGET: Duration = Duration::from_millis(250);
        // Slack for the wake-up after the deadline on a loaded machine.
        const SLACK: Duration = Duration::from_millis(500);

        let log = ExitLog::default();
        let (asked, was_asked) = mpsc::channel::<()>();
        let (let_go, hold) = mpsc::channel::<()>();
        let (viewer, _is_waiting, end_viewer) = ExitProbe::running(&log);
        let client = ExitSeatClient {
            log: Arc::clone(&log),
            hold: Some((asked, Mutex::new(hold))),
        };
        let started = Instant::now();
        let outcome = run_exit_teardown(
            Some((viewer, "scr-hung".to_owned())),
            Some(client),
            started + BUDGET,
            || {},
        );
        let waited = started.elapsed();
        assert_eq!(outcome.seat_stop, ExitStep::TimedOut);
        assert_eq!(outcome.viewer_join, ExitStep::TimedOut);
        assert!(!outcome.complete());
        assert!(
            waited >= BUDGET,
            "nothing ended, so the whole budget is used (waited {waited:?})"
        );
        assert!(
            waited < BUDGET + SLACK,
            "a hung agent must not hold the UI thread past the deadline (waited {waited:?})"
        );
        // The agent was asked for exactly this lease and is still inside the request.
        was_asked
            .recv_timeout(WAIT)
            .expect("the lease stop reached the agent");
        // The hung agent did not hold up the release.
        assert_eq!(noted(&log)[..2], ["release_all_now", "request_shutdown"]);
        assert!(noted(&log).contains(&"stop_screen_session(Some(\"scr-hung\"))".to_owned()));
        drop(let_go);
        drop(end_viewer);
    }

    /// The join ends by itself here while the agent hangs, with a deadline far away: the
    /// test, not the clock, decides when the teardown may return.
    #[test]
    fn exit_teardown_reports_the_join_done_while_the_agent_still_hangs() {
        let log = ExitLog::default();
        let (asked, was_asked) = mpsc::channel::<()>();
        let (let_go, hold) = mpsc::channel::<()>();
        let (viewer, is_waiting, end_viewer) = ExitProbe::running(&log);
        let client = ExitSeatClient {
            log: Arc::clone(&log),
            hold: Some((asked, Mutex::new(hold))),
        };
        let (report, outcome) = mpsc::channel();
        let teardown = std::thread::spawn(move || {
            let _ = report.send(run_exit_teardown(
                Some((viewer, "scr-slow-agent".to_owned())),
                Some(client),
                Instant::now() + WAIT,
                || {},
            ));
        });
        // Both steps are under way and neither has ended.
        was_asked.recv_timeout(WAIT).expect("agent asked");
        is_waiting.recv_timeout(WAIT).expect("join waiting");
        assert!(outcome.try_recv().is_err());

        // The viewer ends first, then the agent answers.
        end_viewer.send(()).expect("end the viewer thread");
        let ended = Instant::now();
        while !noted(&log).contains(&"last_clone_dropped".to_owned()) {
            assert!(ended.elapsed() < WAIT, "the join never ended");
            std::thread::yield_now();
        }
        assert!(outcome.try_recv().is_err(), "the lease stop is still out");
        let_go.send(()).expect("let the agent answer");
        let outcome = outcome.recv_timeout(WAIT).expect("teardown returns");
        assert_eq!(
            outcome,
            ExitTeardown {
                seat_stop: ExitStep::Done,
                viewer_join: ExitStep::Done,
                startup: ExitStep::Skipped,
            }
        );
        teardown.join().expect("teardown thread");
    }

    #[test]
    fn exit_join_waits_for_the_viewer_thread_not_for_the_last_clone() {
        let log = ExitLog::default();
        let (viewer, is_waiting, end_viewer) = ExitProbe::running(&log);
        // What the WAN HUD ticker or a presentation callback holds across the teardown.
        let extra = Arc::clone(&viewer);
        let (report, outcome) = mpsc::channel();
        let teardown = std::thread::spawn(move || {
            let _ = report.send(run_exit_teardown::<_, ExitSeatClient>(
                Some((viewer, "scr-extra-clone".to_owned())),
                None,
                Instant::now() + WAIT,
                || {},
            ));
        });

        // The join waits for the viewer thread itself. It is still running, so there is no
        // outcome yet, whoever holds a clone.
        is_waiting
            .recv_timeout(WAIT)
            .expect("the join waits for the viewer thread");
        assert!(
            outcome.try_recv().is_err(),
            "Done must not precede the end of the viewer thread"
        );
        assert!(!noted(&log).contains(&"viewer_stopped".to_owned()));

        // The viewer thread ends: now the join is done, with the extra clone still held.
        end_viewer.send(()).expect("end the viewer thread");
        let outcome = outcome.recv_timeout(WAIT).expect("teardown returns");
        assert_eq!(outcome.viewer_join, ExitStep::Done);
        assert_eq!(outcome.seat_stop, ExitStep::Skipped);
        teardown.join().expect("teardown thread");
        let seen = noted(&log);
        assert_eq!(seen.last().map(String::as_str), Some("viewer_stopped"));
        assert!(
            !seen.contains(&"last_clone_dropped".to_owned()),
            "the teardown's clone was not the last one: {seen:?}"
        );
        assert_eq!(Arc::strong_count(&extra), 1);

        // A viewer thread that never ends is a timeout, never `Done`, although the
        // teardown's own clone is the only thing it could drop.
        let (viewer, _is_waiting, end_viewer) = ExitProbe::running(&log);
        let extra = Arc::clone(&viewer);
        let outcome = run_exit_teardown::<_, ExitSeatClient>(
            Some((viewer, "scr-never-ends".to_owned())),
            None,
            Instant::now() + Duration::from_millis(100),
            || {},
        );
        assert_eq!(outcome.viewer_join, ExitStep::TimedOut);
        assert!(!outcome.complete());
        drop(end_viewer);
        drop(extra);
    }

    #[test]
    fn close_then_quit_runs_the_session_teardown_once() {
        let app = rune::App::new(rune::AppSpec::new(
            "exit-teardown-test",
            (640.0, 480.0),
            ViewerState::default,
            crate::ui::view,
        ));
        let handle = app.handle();
        let host = RuneScreenShareHost::new(
            NativeSurface::new(),
            Arc::new(Mutex::new(RuneVideoBridge::without_wgpu())),
            handle.clone(),
            ViewerScope::shared(),
        );
        let polling_stopped = Arc::new(AtomicBool::new(false));
        let session = SessionHandle::new(host, None, None, handle, Arc::clone(&polling_stopped));
        let mut st = ViewerState {
            session: Some(session.clone()),
            ..ViewerState::default()
        };

        // `on_close`: no viewer is attached, so nothing is sent, but the teardown ran.
        assert_eq!(
            st.teardown_for_exit(),
            Some(ExitTeardown {
                seat_stop: ExitStep::Skipped,
                viewer_join: ExitStep::Skipped,
                startup: ExitStep::Skipped,
            })
        );
        assert!(
            polling_stopped.load(Ordering::SeqCst),
            "the seat poller and the WAN HUD ticker are told to stop"
        );
        // `on_quit`, and any other clone of the handle (`SessionCommand::Shutdown`): no-op.
        assert_eq!(st.teardown_for_exit(), None);
        assert_eq!(session.teardown(), None);
        session.shutdown();
    }

    fn waiting_stats() -> SessionStats {
        SessionStats {
            status: SessionLinkStatus::Waiting,
            width: 1920,
            height: 1080,
            fps: 0.0,
            bitrate_mbps: 0.0,
            decode_ms: 0.0,
            gpu_ms: 0.0,
            zero_copy: true,
            used_nv12_renderer: false,
            frames_rendered: 500,
            fec_recovered: 0,
            needs_keyframe: false,
            notice: None,
        }
    }

    #[test]
    fn stream_dropping_to_waiting_releases_what_the_host_holds() {
        use crate::state::WireInput;

        let mut st = ViewerState::scene_viewer_live();
        assert!(st.forward_key(0x04, true));
        assert!(st.forward_button(true));
        st.wire_log.clear();
        let waiting = waiting_stats();
        apply_stats_update(&mut st, waiting.clone(), None);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert!(!st.remote_held.any());
        // Staying in Waiting sends nothing more.
        apply_stats_update(&mut st, waiting, None);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
    }

    #[test]
    fn disconnect_before_stats_releases_what_the_host_holds() {
        use crate::state::WireInput;

        let current = Arc::new(AtomicU64::new(1));
        let scope = ViewerScope::viewer(Arc::clone(&current), 1);
        let listen: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        let mut st = ViewerState::scene_viewer_live();
        assert!(st.forward_key(0x04, true));
        assert!(st.forward_button(true));
        st.wire_log.clear();

        // The peer goes away before any `Waiting` stats tick. The disconnect itself releases
        // on the host, before it forgets what the host holds.
        disconnect_update(scope.clone(), listen)(&mut st);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert!(!st.remote_held.any());
        assert_eq!(st.status, ConnectionStatus::Waiting);

        // The tick that follows finds `Waiting` already set. Nothing more is sent.
        let _ = stats_update(scope, waiting_stats(), None)(&mut st);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);

        // The shared harness host is never replaced: its disconnect always releases.
        assert!(ViewerScope::shared().is_current());
        assert!(st.forward_key(0x04, true));
        disconnect_update(ViewerScope::shared(), listen)(&mut st);
        assert_eq!(st.wire_log.last(), Some(&WireInput::ReleaseAll));
        assert!(!st.remote_held.any());
    }

    #[test]
    fn late_updates_from_a_replaced_viewer_never_reach_the_replacement() {
        use crate::state::WireInput;

        let current = Arc::new(AtomicU64::new(1));
        let old = ViewerScope::viewer(Arc::clone(&current), 1);
        let listen: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        // Queued by the old viewer while it was the current one. Both would release.
        let late_stats = stats_update(old.clone(), waiting_stats(), Some(9.5));
        let late_disconnect = disconnect_update(old, listen);

        // Its replacement is installed and holds a key and the button on the host.
        current.store(2, Ordering::Release);
        let mut st = ViewerState::scene_viewer_live();
        assert!(st.forward_key(0x04, true));
        assert!(st.forward_button(true));
        st.wire_log.clear();
        let rtt_ms = st.telemetry.rtt_ms;

        // The old viewer's updates run only now.
        assert!(
            !late_stats(&mut st),
            "a late tick changes nothing, so it redraws nothing"
        );
        late_disconnect(&mut st);
        assert!(
            st.wire_log.is_empty(),
            "no ReleaseAll reaches the replacement: {:?}",
            st.wire_log
        );
        assert!(st.remote_held.key_down(0x04) && st.remote_held.button_down());
        assert_eq!(st.status, ConnectionStatus::Live);
        assert!(st.video_peer_connected);
        assert!((st.telemetry.rtt_ms - rtt_ms).abs() < f64::EPSILON);

        // The replacement's own `Waiting` tick still releases what it holds.
        let replacement = ViewerScope::viewer(current, 2);
        let _ = stats_update(replacement, waiting_stats(), None)(&mut st);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert!(!st.remote_held.any());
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

        /// Run `test` on a production-shaped session: no harness, and no `seat.sock` client
        /// of its own, so each test passes the agent it wants.
        fn with_session(test: impl FnOnce(SessionHandle)) {
            let app = rune::App::new(rune::AppSpec::new(
                "viewer-lifecycle-test",
                (640.0, 480.0),
                ViewerState::default,
                crate::ui::view,
            ));
            let handle = app.handle();
            let host = RuneScreenShareHost::new(
                NativeSurface::new(),
                Arc::new(Mutex::new(RuneVideoBridge::without_wgpu())),
                handle.clone(),
                ViewerScope::shared(),
            );
            test(SessionHandle::new(
                host,
                None,
                None,
                handle,
                Arc::new(AtomicBool::new(false)),
            ));
        }

        /// A viewer prepared on loopback for `session_id`, and the host's answer to it.
        fn prepare_and_answer(
            agent: &FakeSeatClient,
            session_id: &str,
        ) -> (PreparedSeatScreenViewer, ScreenShareAnswer) {
            let prepared = prepare_seat_screen_viewer(
                agent,
                session_id.to_owned(),
                "maybe".into(),
                "display".into(),
                true,
                ScreenDialDirection::ViewerDialsHost,
                LOOPBACK,
                true,
            )
            .expect("prepare seat screen viewer");
            let answer = agent
                .accept_screen_offer(prepared.offer.clone())
                .expect("host answer");
            (prepared, answer)
        }

        /// The session of every `StopScreenSession` the agent has seen, in order.
        fn lease_stops(agent: &FakeSeatClient) -> Vec<Option<String>> {
            agent
                .recorded_requests()
                .into_iter()
                .filter_map(|req| match req {
                    SeatRequest::StopScreenSession { session_id } => Some(session_id),
                    _ => None,
                })
                .collect()
        }

        fn commits(agent: &FakeSeatClient) -> usize {
            agent
                .recorded_requests()
                .iter()
                .filter(|req| matches!(req, SeatRequest::CommitScreenViewer { .. }))
                .count()
        }

        /// Agent that grants the lease and then holds its `CommitScreenViewer` reply until
        /// the test lets go: the start is paused between the lease grant and the install.
        #[derive(Debug)]
        struct PausedCommitClient {
            agent: FakeSeatClient,
            granted: mpsc::Sender<()>,
            resume: Mutex<mpsc::Receiver<()>>,
        }

        impl SeatClient for PausedCommitClient {
            fn request(&self, req: &SeatRequest) -> Result<SeatResponse, SeatClientError> {
                let reply = self.agent.request(req);
                if matches!(req, SeatRequest::CommitScreenViewer { .. }) {
                    let _ = self.granted.send(());
                    let _ = self
                        .resume
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .recv();
                }
                reply
            }
        }

        #[test]
        fn exit_waits_for_a_viewer_start_in_flight_and_its_exact_lease_stop() {
            with_session(|session| {
                let agent = fake_client();
                let sid = "scr-start-in-flight";
                let (prepared, answer) = prepare_and_answer(&agent, sid);
                let (granted, was_granted) = mpsc::channel();
                let (resume, resumed) = mpsc::channel();
                let client = PausedCommitClient {
                    agent: agent.clone(),
                    granted,
                    resume: Mutex::new(resumed),
                };
                let starting = {
                    let session = session.clone();
                    std::thread::spawn(move || {
                        session.commit_viewer_with(&client, prepared, answer)
                    })
                };
                was_granted
                    .recv_timeout(WAIT)
                    .expect("the agent granted the lease");
                assert!(session.active_pinned_viewer().is_none());

                // Exit begins while the start holds a lease and has no viewer installed.
                let (report, outcome) = mpsc::channel();
                let exiting = {
                    let session = session.clone();
                    std::thread::spawn(move || {
                        let _ = report.send(session.teardown());
                    })
                };
                let began = Instant::now();
                while !session.has_exited() {
                    assert!(began.elapsed() < WAIT, "exit never began");
                    std::thread::yield_now();
                }
                // It finds no viewer to stop, and must still not return: the lease is out.
                assert!(
                    outcome.recv_timeout(Duration::from_millis(200)).is_err(),
                    "exit must wait for the viewer start in flight"
                );
                assert!(lease_stops(&agent).is_empty());

                // The start goes on. Its install is refused and it gives the lease back.
                resume.send(()).expect("resume the start");
                let outcome = outcome
                    .recv_timeout(WAIT)
                    .expect("exit returns")
                    .expect("the first teardown reports");
                assert_eq!(
                    lease_stops(&agent),
                    [Some(sid.to_owned())],
                    "exit returned after the stop of exactly this lease"
                );
                assert_eq!(
                    outcome,
                    ExitTeardown {
                        seat_stop: ExitStep::Skipped,
                        viewer_join: ExitStep::Skipped,
                        startup: ExitStep::Done,
                    }
                );
                assert!(outcome.complete());
                starting
                    .join()
                    .expect("start thread")
                    .expect_err("the install is refused once exit has begun");
                exiting.join().expect("exit thread");
                assert!(session.active_pinned_viewer().is_none());

                // A start that comes after exit is refused before it reaches the agent.
                let (late, late_answer) = prepare_and_answer(&agent, "scr-after-exit");
                let commits_before = commits(&agent);
                session
                    .commit_viewer_with(&agent, late, late_answer)
                    .expect_err("no viewer is started after exit");
                assert_eq!(commits(&agent), commits_before);
                assert_eq!(lease_stops(&agent), [Some(sid.to_owned())]);
            });
        }

        #[test]
        fn sink_stops_run_outside_the_viewer_lifecycle_lock() {
            with_session(|session| {
                // Stopping a sink clears its surface, and the surface calls Rune's waker on
                // the spot. The waker stands in for every callback of that kind: it must find
                // `viewer_lifecycle` free. Only calls on this thread are judged, because a
                // viewer thread can wake at any moment.
                let lifecycle_free = session.lifecycle_probe();
                let test_thread = std::thread::current().id();
                let wakes = Arc::new(AtomicUsize::new(0));
                let under_lock = Arc::new(AtomicUsize::new(0));
                let waker: rune::Waker = {
                    let wakes = Arc::clone(&wakes);
                    let under_lock = Arc::clone(&under_lock);
                    Arc::new(move || {
                        if std::thread::current().id() != test_thread {
                            return;
                        }
                        wakes.fetch_add(1, Ordering::SeqCst);
                        if !lifecycle_free() {
                            under_lock.fetch_add(1, Ordering::SeqCst);
                        }
                    })
                };
                assert!(session.host.waker.set(waker).is_ok());
                let agent = fake_client();
                let start = |sid: &str| {
                    let (prepared, answer) = prepare_and_answer(&agent, sid);
                    session
                        .commit_viewer_with(&agent, prepared, answer)
                        .expect("viewer starts");
                };

                // Retire: the viewer's sink is stopped.
                start("scr-lock-retired");
                session.retire_pinned_viewer();
                let after_retire = wakes.load(Ordering::SeqCst);
                assert!(after_retire >= 1, "a stopped sink wakes Rune");

                // Replace: starting the next viewer stops the sink of the one before.
                start("scr-lock-replaced");
                start("scr-lock-exit");
                let after_replace = wakes.load(Ordering::SeqCst);
                assert!(after_replace > after_retire);

                // Exit: the last viewer's sink is stopped.
                let _ = session.teardown().expect("first teardown");
                assert!(wakes.load(Ordering::SeqCst) > after_replace);

                assert_eq!(
                    under_lock.load(Ordering::SeqCst),
                    0,
                    "a callback ran while viewer_lifecycle was locked"
                );
            });
        }

        #[test]
        fn exit_reports_the_join_done_only_when_the_viewer_has_stopped() {
            with_session(|session| {
                let agent = fake_client();
                let (prepared, answer) = prepare_and_answer(&agent, "scr-extra-clone");
                session
                    .commit_viewer_with(&agent, prepared, answer)
                    .expect("viewer starts");
                // What the WAN HUD ticker or a presentation callback holds for a moment.
                let extra = session.pinned_viewer.load_full().expect("installed");
                let extra_handle = Arc::clone(&extra.handle);

                let outcome = session.teardown().expect("first teardown");
                assert_eq!(outcome.viewer_join, ExitStep::Done);
                assert!(
                    extra.has_stopped(),
                    "Done means the viewer's threads have ended, not that a clone was dropped"
                );
                assert!(Arc::strong_count(&extra_handle) >= 2);
                drop(extra_handle);
                drop(extra);
            });
        }
    }
}
