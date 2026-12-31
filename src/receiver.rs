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

use presentation::{Presentations, PushErrorSnapshot};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use plugged_in_desktop_surface::{RuneVideoBridge, STALE_SURFACE_GENERATION_ERROR};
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
use crate::state::{
    ActiveViewer, ConnectionStatus, HARNESS_RECONNECT_REASON, IdleCursorSchedule,
    ReconnectAttachWindow, ReconnectOutcome, ReconnectRequest, ReconnectRoute,
    STANDALONE_RECONNECT_REASON, SessionCommand, SessionHandle, ShellTab, ViewerState, WanHudStop,
};

const SEAT_POLL_ACTIVE_INTERVAL: Duration = Duration::from_millis(750);
const SEAT_POLL_IDLE_INTERVAL: Duration = Duration::from_millis(2000);
const SEAT_IO_TIMEOUT: Duration = Duration::from_secs(4);
/// 10 Hz WAN HUD tick when HUD or waterfall overlay is visible.
const WAN_HUD_TICK_ACTIVE: Duration = Duration::from_millis(100);
/// 1 Hz background link-route poll when both HUD and waterfall overlay are hidden.
const WAN_HUD_TICK_IDLE: Duration = Duration::from_millis(1000);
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
    pub(crate) const fn shared() -> Self {
        Self(None)
    }

    /// The pinned viewer that was started as `generation` of the `current` counter.
    pub(crate) fn viewer(current: Arc<AtomicU64>, generation: u64) -> Self {
        Self(Some((current, generation)))
    }

    /// No later viewer has been started, and this one has not been retired.
    pub(crate) fn is_current(&self) -> bool {
        self.0
            .as_ref()
            .is_none_or(|(current, generation)| current.load(Ordering::Acquire) == *generation)
    }

    /// The viewer generation this scope stands for. `None` for the shared CLI harness host.
    pub(crate) fn generation(&self) -> Option<u64> {
        self.0.as_ref().map(|(_, generation)| *generation)
    }
}

/// Each viewer owns its surface and observer. Only the GPU bridge is shared.
pub(crate) struct RuneScreenShareHost {
    pub(crate) surface: NativeSurface,
    pub(crate) waker: OnceLock<rune::Waker>,
    scope: ViewerScope,
    bridge: Arc<Mutex<RuneVideoBridge>>,
    /// Bridge surface generation this viewer's frames belong to. `None` for a host that is
    /// never replaced (the CLI harness), whose frames are pushed without a generation check.
    surface_gen: Option<u64>,
    presentations: Mutex<Presentations>,
    handle: AppHandle<ViewerState>,
    drops: Option<Arc<AtomicU64>>,
    last_error_notice: Mutex<Option<String>>,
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

    pub(crate) fn new(
        surface: NativeSurface,
        bridge: Arc<Mutex<RuneVideoBridge>>,
        handle: AppHandle<ViewerState>,
        scope: ViewerScope,
    ) -> Arc<Self> {
        Self::new_with_drops(surface, bridge, handle, scope, None)
    }

    fn new_with_drops(
        surface: NativeSurface,
        bridge: Arc<Mutex<RuneVideoBridge>>,
        handle: AppHandle<ViewerState>,
        scope: ViewerScope,
        drops: Option<Arc<AtomicU64>>,
    ) -> Arc<Self> {
        Self::new_for_generation(surface, bridge, handle, scope, drops, None)
    }

    fn new_for_generation(
        surface: NativeSurface,
        bridge: Arc<Mutex<RuneVideoBridge>>,
        handle: AppHandle<ViewerState>,
        scope: ViewerScope,
        drops: Option<Arc<AtomicU64>>,
        surface_gen: Option<u64>,
    ) -> Arc<Self> {
        let host = Arc::new(Self {
            surface,
            scope,
            bridge,
            surface_gen,
            handle,
            drops,
            last_error_notice: Mutex::default(),
            waker: OnceLock::new(),
            presentations: Mutex::default(),
            pending_cursor: Arc::default(),
            cursor_update_scheduled: Arc::default(),
            pending_rtt_ms_bits: AtomicU64::new(RTT_UNSET_BITS),
        });
        // The bridge helper deduplicates by ID before checking the draw time.
        let weak = Arc::downgrade(&host);
        host.surface
            .set_completion_observer(Arc::new(move |timing| {
                if let Some(done) = timing.completed_at
                    && let Ok(id) = u32::try_from(timing.frame_id)
                    && let Some(host) = weak.upgrade()
                {
                    let lag = u64::try_from(done.elapsed().as_micros()).unwrap_or(0);
                    let at = plugged_in_media::now_monotonic_us().saturating_sub(lag);
                    let confirm = host.frames().complete(id, timing.submitted_at, done, at);
                    if let Some(confirm) = confirm {
                        confirm.deliver();
                    }
                }
            }));
        host
    }

    pub(crate) fn for_viewer(&self, scope: ViewerScope, drops: Arc<AtomicU64>) -> Arc<Self> {
        // clear() cannot retract a draw already acquired by Rune. Keep each
        // surface and its observer together for their entire lifetime.
        let surface = NativeSurface::new();
        if let Some(waker) = self.waker.get() {
            surface.set_waker(waker.clone());
        }
        // The new viewer takes over the shared bridge. From here on the bridge refuses frames
        // that a retired viewer delivers late.
        let surface_gen = self
            .bridge
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .advance_surface_generation();
        Self::new_for_generation(
            surface,
            self.bridge.clone(),
            self.handle.clone(),
            scope,
            Some(drops),
            Some(surface_gen),
        )
    }

    fn frames(&self) -> std::sync::MutexGuard<'_, Presentations> {
        self.presentations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn push_error_snapshot(&self) -> PushErrorSnapshot {
        self.frames().push_error_snapshot()
    }

    pub(crate) fn last_push_error(&self) -> Option<String> {
        self.frames().last_push_error()
    }

    pub(crate) fn confirmation_snapshot(&self) -> presentation::PresentationConfirmation {
        self.frames().confirmation_snapshot()
    }

    fn record_last_error_notice(&self, message: String) {
        *self
            .last_error_notice
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message);
    }

    fn clear_last_error_notice(&self) {
        *self
            .last_error_notice
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn take_last_error_notice(&self) -> Option<String> {
        self.last_error_notice
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn take_disconnect_reason(&self) -> Option<String> {
        self.take_last_error_notice()
            .or_else(|| self.last_push_error())
    }

    #[cfg(test)]
    pub(crate) fn active_disconnect_reason(&self) -> Option<String> {
        self.last_error_notice
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .or_else(|| self.last_push_error())
    }

    pub(crate) fn bind(&self, notify: impl Fn(u32, u64) + Send + Sync + 'static) {
        let pending = self.frames().bind(notify);
        if let Some(pending) = pending {
            pending.deliver();
        }
    }

    #[cfg(target_os = "linux")]
    fn clear_dmabuf_cache_if_current(&self) {
        let clear = |bridge: &mut RuneVideoBridge| {
            if self
                .surface_gen
                .is_none_or(|surface_gen| surface_gen == bridge.surface_generation())
            {
                bridge.clear_dmabuf_cache();
            }
        };
        match self.bridge.try_lock() {
            Ok(mut bridge) => clear(&mut bridge),
            Err(std::sync::TryLockError::Poisoned(err)) => clear(&mut err.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                // Never block teardown behind an in-flight render or GPU recovery; retire the
                // Linux DMA-BUF cache asynchronously once the bridge lock becomes available.
                let bridge = Arc::clone(&self.bridge);
                let surface_gen = self.surface_gen;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "home(receiver::clear_dmabuf_cache_if_current): one-shot `pi-dmabuf-clear` thread retires the Linux DMA-BUF cache off teardown"
                )]
                let _ = std::thread::Builder::new()
                    .name("pi-dmabuf-clear".into())
                    .spawn(move || {
                        let mut guard = bridge.lock().unwrap_or_else(PoisonError::into_inner);
                        if surface_gen.is_none_or(|g| g == guard.surface_generation()) {
                            guard.clear_dmabuf_cache();
                        }
                    });
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn clear_dmabuf_cache_if_current(&self) {}

    pub(crate) fn stop(&self) {
        self.pending_rtt_ms_bits
            .store(RTT_UNSET_BITS, Ordering::Release);
        self.clear_last_error_notice();
        self.frames().stop();
        self.surface.clear();
        self.clear_dmabuf_cache_if_current();
    }

    pub(crate) fn take_pending_rtt_ms(&self) -> Option<f64> {
        let bits = self
            .pending_rtt_ms_bits
            .swap(RTT_UNSET_BITS, Ordering::AcqRel);
        (bits != RTT_UNSET_BITS).then(|| f64::from_bits(bits))
    }
}

/// Whole-millisecond bucket for the top-bar RTT pill so sub-millisecond jitter never rebuilds
/// the full UI during steady-state streaming (especially with HUD hidden).
pub(crate) fn rtt_bucket(ms: f64) -> Option<i64> {
    if !ms.is_finite() || ms <= 0.0 {
        None
    } else if ms < 1.0 {
        Some(0)
    } else {
        Some(ms.round() as i64)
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
#[cfg(test)]
pub(crate) fn apply_stats_update(
    st: &mut ViewerState,
    stats: SessionStats,
    pending_rtt_ms: Option<f64>,
) -> bool {
    apply_stats_update_with_push_errors(
        st,
        &ViewerScope::shared(),
        stats,
        pending_rtt_ms,
        PushErrorSnapshot::default(),
    )
}

/// Apply one coalesced 250 ms `on_stats` snapshot of the viewer in `scope`, together with the
/// receiver's `push_frame` error counters, onto `ViewerState`.
///
/// A tick is telemetry. It moves the status between `Waiting` and the stream states and
/// nothing else: it never ends `Reconnecting`, never leaves `Disconnected`, and never brings
/// back a session the user dismissed. Those end with a peer that connects
/// ([`peer_connected_update`]), a recovery that reports the session back
/// ([`recovery_status_update`]) or a new viewer.
pub(crate) fn apply_stats_update_with_push_errors(
    st: &mut ViewerState,
    scope: &ViewerScope,
    stats: SessionStats,
    pending_rtt_ms: Option<f64>,
    push_errors: PushErrorSnapshot,
) -> bool {
    let prev_status = st.status;
    let prev_rtt = rtt_bucket(st.telemetry.rtt_ms);
    let prev_rtt_tenths = timing_bucket(st.telemetry.rtt_ms);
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
    let prev_push_errors = st.telemetry.push_frame_errors;
    let prev_consecutive_push_errors = st.telemetry.consecutive_push_frame_errors;

    let link_status = match stats.status {
        SessionLinkStatus::Waiting => ConnectionStatus::Waiting,
        SessionLinkStatus::Reconnecting => ConnectionStatus::Reconnecting,
        SessionLinkStatus::Live => ConnectionStatus::Live,
        SessionLinkStatus::IdleSkipping => ConnectionStatus::IdleSkipping,
        SessionLinkStatus::Degraded => ConnectionStatus::Degraded,
    };
    st.status = match prev_status {
        // Whoever started the reconnect ends it: the recovery owner, the result of the manual
        // request, or a peer that connects. A stats tick in between says nothing about it.
        ConnectionStatus::Reconnecting => ConnectionStatus::Reconnecting,
        // A lost session stays lost, whatever its telemetry says afterwards. A viewer whose
        // recovery gave up keeps ticking `Live`, `IdleSkipping` or `Degraded` until it ends,
        // and none of those is a connection: the card stays and input stays closed.
        ConnectionStatus::Disconnected => ConnectionStatus::Disconnected,
        // The user dismissed the lost session. A tick that trails it does not bring its
        // stream back either.
        ConnectionStatus::Waiting if st.reconnect.is_dismissed() => ConnectionStatus::Waiting,
        _ => link_status,
    };
    if prev_status != ConnectionStatus::Waiting && st.status == ConnectionStatus::Waiting {
        // The canvas unmounts with the stream and can no longer hear a key or button come up.
        st.release_all_for_scope(scope);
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
    if prev_width != stats.width || prev_height != stats.height {
        st.sync_cursor_offset();
    }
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
    st.telemetry.push_frame_errors = push_errors.total;
    st.telemetry.consecutive_push_frame_errors = push_errors.consecutive;

    let immersive = st.immersive_fullscreen.load(Ordering::Acquire);
    let top_bar_changed =
        notice_changed || (!immersive && prev_rtt != rtt_bucket(st.telemetry.rtt_ms));
    if top_bar_changed {
        return true;
    }
    match st.tab {
        ShellTab::Viewer => {
            // `Waiting` and `Disconnected` draw no stream and no HUD.
            let draws_stream = |status: ConnectionStatus| {
                !matches!(
                    status,
                    ConnectionStatus::Waiting | ConnectionStatus::Disconnected
                )
            };
            if draws_stream(prev_status) != draws_stream(st.status) {
                return true;
            }
            if !draws_stream(st.status) {
                return false;
            }
            let hud_changed = !immersive
                && st.show_hud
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
                    || prev_push_errors != st.telemetry.push_frame_errors
                    || prev_consecutive_push_errors != st.telemetry.consecutive_push_frame_errors
                    || input_changed);
            let waterfall_changed = !immersive
                && st.waterfall.visible
                && (prev_has_stats != st.telemetry.has_stats
                    || prev_fec != st.telemetry.fec_recovered
                    || prev_needs_kf != st.telemetry.needs_keyframe
                    || prev_decode != timing_bucket(st.telemetry.decode_ms)
                    || prev_gpu != timing_bucket(st.telemetry.gpu_ms));
            hud_changed || waterfall_changed
        }
        ShellTab::Peers => input_changed || prev_rtt_tenths != timing_bucket(st.telemetry.rtt_ms),
        ShellTab::Topology => {
            prev_has_stats != st.telemetry.has_stats
                || prev_width != st.telemetry.width
                || prev_height != st.telemetry.height
        }
        ShellTab::Onboarding => false,
    }
}

/// The queued UI update for one stats tick of the viewer in `scope`.
///
/// A viewer that was replaced after it queued the tick changes nothing. Its `Waiting` would
/// otherwise send a `ReleaseAll` to the replacement and drop the keys held there.
#[cfg(test)]
fn stats_update(
    scope: ViewerScope,
    stats: SessionStats,
    pending_rtt_ms: Option<f64>,
    push_errors: PushErrorSnapshot,
) -> impl FnOnce(&mut ViewerState) -> bool + Send + 'static {
    stats_update_with_confirmations(
        scope,
        stats,
        pending_rtt_ms,
        push_errors,
        presentation::PresentationConfirmation::default(),
    )
}

fn stats_update_with_confirmations(
    scope: ViewerScope,
    stats: SessionStats,
    pending_rtt_ms: Option<f64>,
    push_errors: PushErrorSnapshot,
    confirmations: presentation::PresentationConfirmation,
) -> impl FnOnce(&mut ViewerState) -> bool + Send + 'static {
    move |st| {
        if !scope.is_current() {
            return false;
        }
        let prev_present = timing_bucket(st.telemetry.present_ms);
        st.telemetry.gpu_confirmed_frames = confirmations.session_completed;
        st.telemetry.recovery_epoch = confirmations.recovery_epoch;
        st.telemetry.recovery_confirmed_frames = confirmations.recovery_completed;
        st.telemetry.present_ms = confirmations.last_present_us as f64 / 1000.0;
        let changed =
            apply_stats_update_with_push_errors(st, &scope, stats, pending_rtt_ms, push_errors);
        let present_changed = prev_present != timing_bucket(st.telemetry.present_ms)
            && st.tab == ShellTab::Viewer
            && !st.immersive_fullscreen.load(Ordering::Acquire)
            && !matches!(
                st.status,
                ConnectionStatus::Waiting | ConnectionStatus::Disconnected
            )
            && (st.show_hud || st.waterfall.visible);
        changed || present_changed
    }
}

/// Classify whether a session notice represents a genuine error/failure that should be preserved
/// as a disconnect reason (rather than an informational notice such as a successful network
/// rebind).
#[must_use]
pub(crate) fn is_error_session_notice(message: &str) -> bool {
    let lower = message.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const ERROR_MARKERS: &[&str] = &[
        "error:",
        "error ",
        " error",
        "failed",
        "failure",
        "disconnected",
        "timeout",
        "timed out",
        "refused",
        "rejected",
        "denied",
        "unauthorized",
        "unauthorised",
        "mismatch",
        "invalid",
        "unreachable",
        "could not",
        "cannot ",
        "unable to",
        "decode error",
        "decode fail",
        "decoder error",
        "decoder fail",
        "closed unexpectedly",
        "aborted",
        "broken pipe",
        "connection reset",
        "lost connection",
    ];
    lower == "error" || ERROR_MARKERS.iter().any(|needle| lower.contains(needle))
}

/// `true` when `stats` reports a healthy stream with no active error notice or pending keyframe
/// recovery, allowing transient decode/session error notices to clear.
#[must_use]
pub(crate) fn is_healthy_stats(stats: &SessionStats) -> bool {
    matches!(
        stats.status,
        SessionLinkStatus::Live | SessionLinkStatus::IdleSkipping
    ) && stats.notice.is_none()
        && !stats.needs_keyframe
}

/// Generation-fenced UI notice update for a throttled `bridge.push_frame` presentation warning.
pub(crate) fn push_error_notice_update(
    scope: ViewerScope,
    message: String,
) -> impl FnOnce(&mut ViewerState) -> bool + Send + 'static {
    move |st| {
        if !scope.is_current() || st.notice.as_deref() == Some(message.as_str()) {
            return false;
        }
        st.notice = Some(message);
        true
    }
}

/// Generation-fenced UI update that clears a presentation warning once `bridge.push_frame`
/// recovers, leaving any unrelated notice untouched.
pub(crate) fn clear_matching_notice_update(
    scope: ViewerScope,
    expected: String,
) -> impl FnOnce(&mut ViewerState) -> bool + Send + 'static {
    move |st| {
        if !scope.is_current() || st.notice.as_deref() != Some(expected.as_str()) {
            return false;
        }
        st.notice = None;
        true
    }
}

/// Generation-fenced UI completion update for a manual `StopSeatScreenSession`.
///
/// Leaves any successor viewer's `notice`, `seat_descriptor`, `surface`, and `seat_viewer`
/// untouched if a new viewer started before the `seat.sock` response returned.
pub(crate) fn manual_screen_stop_update(
    scope: ViewerScope,
    refreshed: Option<SeatDescriptor>,
    notice: String,
) -> impl FnOnce(&mut ViewerState) -> bool + Send + 'static {
    move |st| {
        if !scope.is_current() {
            return false;
        }
        if let Some(desc) = refreshed {
            apply_seat_descriptor(st, desc);
        }
        st.notice = Some(notice);
        true
    }
}

/// Turn internal disconnect strings into plain, user-readable messages.
#[must_use]
pub(crate) fn humanize_disconnect_reason(reason: &str) -> String {
    let cleaned = crate::state::clean_error_text(reason);
    if cleaned.eq_ignore_ascii_case("host encoder thread exited")
        || cleaned.contains("Host encoder thread exited")
    {
        return "The remote screen share stopped unexpectedly.".to_owned();
    }
    cleaned
}

/// Format an explicit, user-visible disconnect notice preserving any captured session/error reason.
#[must_use]
pub(crate) fn format_disconnect_notice(
    peer_label: Option<&str>,
    listen_addr: SocketAddr,
    reason: Option<&str>,
) -> String {
    let reason = reason
        .map(humanize_disconnect_reason)
        .filter(|r| !r.is_empty());
    let peer = peer_label.map(str::trim).filter(|p| !p.is_empty());
    match (peer, reason) {
        (Some(peer), Some(reason)) => {
            format!("Screen session with {peer} disconnected ({listen_addr}): {reason}")
        }
        (Some(peer), None) => {
            format!("Screen session with {peer} disconnected ({listen_addr}).")
        }
        (None, Some(reason)) => {
            format!("Screen peer disconnected ({listen_addr}): {reason}")
        }
        (None, None) => {
            format!("Screen peer disconnected ({listen_addr}).")
        }
    }
}

/// The queued UI update for the peer of the viewer in `scope` going away.
///
/// The session is still the current one, so what the host holds is released before it is
/// forgotten, the cursor and the stream state are cleared, and the fallback surface is
/// restored when provided. The viewer then shows `Disconnected` with the genuine reason (the
/// session's own error, a presentation error, or the plain fact that the peer went away) and
/// the peer it lost, and offers a manual reconnect. The reason is also kept in `st.notice`.
///
/// A disconnect queued by a viewer that has since been replaced or retired changes nothing:
/// it can never put the card over a newer session. The stats tick that follows finds
/// `Disconnected` already set and releases nothing.
///
/// A session the user already dismissed or stopped (a recovery that gave up showed its card
/// before the viewer ended) is cleaned up the same way, and nothing more: no card and no
/// notice come back for it.
#[cfg(test)]
pub(crate) fn disconnect_update(
    scope: ViewerScope,
    listen_addr: SocketAddr,
    reason: Option<String>,
    restored_surface: Option<NativeSurface>,
) -> impl FnOnce(&mut ViewerState) + Send + 'static {
    disconnect_update_with_confirmations(scope, listen_addr, reason, restored_surface, None)
}

pub(crate) fn disconnect_update_with_confirmations(
    scope: ViewerScope,
    listen_addr: SocketAddr,
    reason: Option<String>,
    restored_surface: Option<NativeSurface>,
    final_confirmations: Option<presentation::PresentationConfirmation>,
) -> impl FnOnce(&mut ViewerState) + Send + 'static {
    move |st| {
        if !scope.is_current() {
            return;
        }
        if let Some(c) = final_confirmations {
            st.telemetry.gpu_confirmed_frames = c.session_completed;
            st.telemetry.recovery_epoch = c.recovery_epoch;
            st.telemetry.recovery_confirmed_frames = c.recovery_completed;
            st.telemetry.present_ms = c.last_present_us as f64 / 1000.0;
        }
        let dismissed = st.reconnect.is_dismissed();
        let prev_peer = st.seat_viewer.as_ref().map(|v| v.host_label.clone());
        let raw_peer_label = prev_peer.clone().or_else(|| {
            st.video_peer_connected
                .then(|| st.telemetry.peer_label.clone())
        });
        // Avoid leaking ephemeral client UDP source ports (e.g. `127.0.0.1:37006`) next to the
        // listener port (`127.0.0.1:24940`) when there is no human peer label.
        let is_raw_ephemeral = prev_peer.is_none()
            && raw_peer_label
                .as_deref()
                .is_some_and(|l| l.parse::<SocketAddr>().is_ok());
        let peer_addr = st.video_peer_addr;
        let peer_label = if is_raw_ephemeral {
            Some(listen_addr.to_string())
        } else {
            raw_peer_label
        };
        // A recovery that gave up already said why. A disconnect with no reason of its own
        // keeps that one.
        let earlier_reason = (st.status == ConnectionStatus::Disconnected)
            .then(|| st.reconnect.reason.clone())
            .flatten();
        let pre_disconnect_summary = st.redacted_attempt_summary_input();
        st.release_all_for_scope(&scope);
        st.consumed_keys.clear();
        st.reset_viewer();
        if !dismissed {
            st.last_disconnect_summary = Some(pre_disconnect_summary);
        }
        if let Some(surface) = restored_surface {
            st.surface = surface;
        }
        st.telemetry.peer_label = if st.listen_addr.is_some() {
            format!("listening on {listen_addr}")
        } else {
            format!("seat viewer idle ({listen_addr})")
        };
        if dismissed {
            // The user put this session aside before it ended. It stays aside.
            return;
        }
        let reason = reason
            .map(|r| humanize_disconnect_reason(&r))
            .filter(|r| !r.is_empty())
            .or(earlier_reason);
        st.show_disconnect_notice(format_disconnect_notice(
            prev_peer.as_deref(),
            listen_addr,
            reason.as_deref(),
        ));
        st.note_disconnected(
            reason.unwrap_or_else(|| format!("Screen peer disconnected ({listen_addr})")),
            peer_label,
            peer_addr,
        );
    }
}

/// The queued UI update for a peer that connected to the viewer in `scope`. Returns whether
/// the view must re-run.
///
/// A connection is the explicit start of a stream. It ends `Disconnected` and `Reconnecting`,
/// which no stats tick does, and with them the lost session's card, the notice that said the
/// peer went away, and any reconnect request for it. A notice about anything else stays.
pub(crate) fn peer_connected_update(
    scope: ViewerScope,
    peer_addr: SocketAddr,
) -> impl FnOnce(&mut ViewerState) -> bool + Send + 'static {
    move |st| {
        if !scope.is_current() {
            return false;
        }
        st.status = ConnectionStatus::Live;
        st.video_peer_connected = true;
        st.video_peer_addr = Some(peer_addr);
        st.telemetry.peer_label = peer_addr.to_string();
        st.telemetry.gpu_confirmed_frames = 0;
        st.telemetry.recovery_epoch = 0;
        st.telemetry.recovery_confirmed_frames = 0;
        st.telemetry.present_ms = 0.0;
        st.last_disconnect_summary = None;
        st.note_connected_for_scope(&scope);
        true
    }
}

/// Progress of a recovery that keeps the session (a path or pin change), as its owner reports
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecoveryStatus {
    /// Attempt `attempt` of `max_attempts` is running (`max_attempts == 0`: no known limit).
    Reconnecting {
        attempt: u32,
        max_attempts: u32,
        /// Delay until the next attempt, when this one is already known to have failed.
        next_retry_ms: Option<u64>,
        reason: Option<String>,
    },
    /// The session is usable again.
    Live,
    /// Recovery gave up. The viewer offers a manual reconnect.
    Disconnected { reason: String },
}

impl RecoveryStatus {
    pub(crate) fn from_session(status: plugged_in_session::RecoveryStatus) -> Option<Self> {
        use plugged_in_session::RecoveryPhase;
        match status.phase {
            RecoveryPhase::Reconnecting => Some(Self::Reconnecting {
                attempt: status.attempt,
                max_attempts: status.max_attempts,
                next_retry_ms: status.next_retry_ms,
                reason: status.reason,
            }),
            RecoveryPhase::AwaitingFirstFrame => Some(Self::Reconnecting {
                attempt: status.attempt,
                max_attempts: status.max_attempts,
                next_retry_ms: None,
                reason: status
                    .reason
                    .or_else(|| Some("Awaiting fresh video frame".into())),
            }),
            RecoveryPhase::Recovered => Some(Self::Live),
            RecoveryPhase::FailedTerminal => Some(Self::Disconnected {
                reason: status
                    .reason
                    .unwrap_or_else(|| "Screen recovery exhausted".into()),
            }),
            RecoveryPhase::Idle | RecoveryPhase::Cancelled => None,
        }
    }
}

/// The queued UI update for a recovery report of the viewer in `scope`. Returns whether the
/// view must re-run.
///
/// Entering `Reconnecting` pauses input: everything the host holds is released first, and
/// nothing more is forwarded until the recovery reports `Live`. The cursor is cleared with
/// it: a local prediction and the last remote position both belong to the path that was
/// lost, so the first `PICR` position after it is shown at once. `Live` only ends a
/// `Reconnecting` it finds. It never revives a session that was stopped or lost in the
/// meantime. A report queued by a viewer that has since been replaced changes nothing, and
/// neither does one for a session the user dismissed.
pub(crate) fn recovery_status_update(
    scope: ViewerScope,
    status: RecoveryStatus,
) -> impl FnOnce(&mut ViewerState) -> bool + Send + 'static {
    move |st| {
        if !scope.is_current() || st.reconnect.is_dismissed() {
            return false;
        }
        match status {
            RecoveryStatus::Reconnecting {
                attempt,
                max_attempts,
                next_retry_ms,
                reason,
            } => {
                if st.status == ConnectionStatus::Disconnected {
                    // The session is already gone. Only a new one brings it back.
                    return false;
                }
                let entered = st.status != ConnectionStatus::Reconnecting;
                if entered {
                    // The canvas stays mounted, so its keys can still come up. They are
                    // released on the host now, and their releases are dropped afterwards.
                    st.release_all_for_scope(&scope);
                    st.consumed_keys.clear();
                    // No stale cursor survives the reconnect: a local prediction that is
                    // still armed would otherwise come back with the stream and keep the
                    // first fresh remote position out.
                    st.cursor.clear_on_disconnect();
                    st.host_takeover.reset();
                    st.sync_cursor_offset();
                    st.status = ConnectionStatus::Reconnecting;
                }
                let reason = reason
                    .map(|r| r.trim().to_owned())
                    .filter(|r| !r.is_empty());
                let peer_label = st.seat_viewer.as_ref().map(|v| v.host_label.clone());
                let reconnect = &mut st.reconnect;
                let changed = entered
                    || reconnect.attempt != attempt
                    || reconnect.max_attempts != max_attempts
                    || reconnect.next_retry_ms != next_retry_ms
                    || reconnect.reason != reason;
                reconnect.attempt = attempt;
                reconnect.max_attempts = max_attempts;
                reconnect.next_retry_ms = next_retry_ms;
                reconnect.reason = reason;
                reconnect.can_manual_reconnect = false;
                if peer_label.is_some() {
                    reconnect.last_peer_label = peer_label;
                }
                if st.video_peer_addr.is_some() {
                    reconnect.last_peer_addr = st.video_peer_addr;
                }
                changed
            }
            RecoveryStatus::Live => {
                if st.status != ConnectionStatus::Reconnecting || st.reconnect.in_flight {
                    return false;
                }
                st.status = ConnectionStatus::Live;
                st.note_connected_for_scope(&scope);
                true
            }
            RecoveryStatus::Disconnected { reason } => {
                if st.status == ConnectionStatus::Disconnected {
                    return false;
                }
                st.release_all_for_scope(&scope);
                st.consumed_keys.clear();
                st.cursor.clear_on_disconnect();
                st.host_takeover.reset();
                st.sync_cursor_offset();
                let peer_label = st.seat_viewer.as_ref().map(|v| v.host_label.clone());
                let peer_addr = st.video_peer_addr;
                st.note_disconnected(reason, peer_label, peer_addr);
                true
            }
        }
    }
}

/// The queued UI update for the result of manual reconnect `request_seq`. Returns whether the
/// view must re-run. A result whose request is no longer in flight changes nothing (see
/// [`ViewerState::finish_manual_reconnect`]).
pub(crate) fn manual_reconnect_result_update(
    request_seq: u64,
    outcome: ReconnectOutcome,
) -> impl FnOnce(&mut ViewerState) -> bool + Send + 'static {
    move |st| st.finish_manual_reconnect(request_seq, outcome)
}

/// Run one manual reconnect on `route` and say how it ended.
///
/// Authority comes only from the signalling owner, which gets a brand-new
/// `ViewerSessionGrant` for it. Nothing is cached here and nothing old is sent again. With no
/// owner and no harness, `refresh_seat` runs and the user is told what is missing.
///
/// The CLI harness viewer listens for its peer, so there is nothing to dial for the session
/// that was lost. The harness `--host` target is outgoing sharing to another machine. It is
/// not the peer that went away, and it is never started or restarted here: this function is
/// given no way to do so.
pub(crate) fn run_manual_reconnect(
    route: &ReconnectRoute,
    request: &ReconnectRequest,
    refresh_seat: impl FnOnce(),
) -> ReconnectOutcome {
    match route {
        ReconnectRoute::Owner(handler) => match handler(request) {
            Ok(()) => ReconnectOutcome::Started,
            Err(err) => {
                let err = err.trim();
                ReconnectOutcome::Refused(if err.is_empty() {
                    "Reconnect failed: the signaling coordinator gave no fresh authorization."
                        .to_owned()
                } else {
                    format!("Reconnect failed: {err}")
                })
            }
        },
        ReconnectRoute::Harness => ReconnectOutcome::Refused(HARNESS_RECONNECT_REASON.to_owned()),
        ReconnectRoute::Standalone => {
            refresh_seat();
            ReconnectOutcome::Refused(STANDALONE_RECONNECT_REASON.to_owned())
        }
    }
}

/// Reports the result of one manual reconnect when dropped. A signalling owner that panics
/// still ends the request, as a refusal, so the viewer never stays on `Reconnecting`.
struct ReconnectCompletion {
    handle: AppHandle<ViewerState>,
    request_seq: u64,
    /// Open while the signalling owner works on the request. `None` on a route that has no
    /// owner, where nothing may attach a viewer.
    attach_window: Option<ReconnectAttachWindow>,
    outcome: Option<ReconnectOutcome>,
}

impl Drop for ReconnectCompletion {
    fn drop(&mut self) {
        // The owner is done: a viewer it presents for this request from here on is refused.
        if let Some(window) = self.attach_window.take() {
            window.close();
        }
        let outcome = self.outcome.take().unwrap_or_else(|| {
            ReconnectOutcome::Refused("Reconnect failed: the request ended unexpectedly.".into())
        });
        let update = manual_reconnect_result_update(self.request_seq, outcome);
        self.handle.update_if(move |st, _tx| update(st));
    }
}

impl ScreenShareHost for RuneScreenShareHost {
    fn on_video_frame(&self, frame: &VideoFrame, is_warmup: bool) -> FramePresentation {
        let mut bridge = self
            .bridge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        self.frames().begin(frame.frame_id, is_warmup, now);
        let result = match self.surface_gen {
            Some(surface_gen) => {
                bridge.push_frame_for_generation(&self.surface, frame, surface_gen)
            }
            None => bridge.push_frame(&self.surface, frame),
        };
        let stale = matches!(
            &result,
            Err(err) if err.starts_with(STALE_SURFACE_GENERATION_ERROR)
        );
        let (confirm, push_notice, cleared_notice) = {
            let mut frames = self.frames();
            if stale {
                // A late frame from a viewer that has been replaced. The bridge left the surface
                // and its own state alone. Drop the frame quietly: it is not a presentation error,
                // so it adds no error count, drop count, notice or disconnect reason.
                frames.finish(false);
                return FramePresentation::default();
            }
            let confirm = frames.finish(result.is_ok());
            match &result {
                Ok(_) => (confirm, None, frames.record_push_success()),
                Err(err) => (confirm, frames.record_push_error(err, now), None),
            }
        };
        drop(bridge);
        if let Some(confirm) = confirm {
            confirm.deliver();
        }
        match result {
            Ok(res) => {
                if let Some(expected) = cleared_notice {
                    let update = clear_matching_notice_update(self.scope.clone(), expected);
                    self.handle.update_if(move |st, _tx| update(st));
                }
                FramePresentation {
                    presented: true,
                    zero_copy: res.used_zero_copy,
                    used_nv12_renderer: res.used_nv12_renderer,
                    gpu_ms: res
                        .gpu_timing
                        .map_or(0.0, |gt| gt.gpu_done_us as f64 / 1000.0),
                }
            }
            Err(_err) => {
                if let Some(drops) = &self.drops {
                    drops.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(msg) = push_notice {
                    let update = push_error_notice_update(self.scope.clone(), msg);
                    self.handle.update_if(move |st, _tx| update(st));
                }
                FramePresentation::default()
            }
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
        let update = peer_connected_update(self.scope.clone(), peer_addr);
        self.handle.update_if(move |st, _tx| update(st));
    }

    fn on_peer_disconnected(&self, listen_addr: SocketAddr) {
        self.pending_rtt_ms_bits
            .store(RTT_UNSET_BITS, Ordering::Release);
        let reason = self.take_disconnect_reason();
        let final_confirmations = self.frames().confirmation_snapshot();
        self.frames().disconnect();
        self.surface.clear();
        self.clear_dmabuf_cache_if_current();
        let update = disconnect_update_with_confirmations(
            self.scope.clone(),
            listen_addr,
            reason,
            None,
            Some(final_confirmations),
        );
        // ast-grep-ignore: no-unconditional-ui-update -- disconnect always transitions UI and flushes pointer mode
        self.handle.update(move |st, tx| {
            update(st);
            st.flush_pointer_mode(tx);
        });
    }

    fn on_recovery_state(&self, status: plugged_in_session::RecoveryStatus) {
        if let Some(mapped) = RecoveryStatus::from_session(status) {
            if matches!(mapped, RecoveryStatus::Reconnecting { .. }) {
                self.frames().begin_recovery();
            }
            let update = recovery_status_update(self.scope.clone(), mapped);
            self.handle.update_if(move |st, tx| {
                let changed = update(st);
                st.flush_pointer_mode(tx);
                changed
            });
        }
    }

    fn on_stats(&self, stats: SessionStats) {
        match stats.notice.as_deref() {
            Some(note) if is_error_session_notice(note) => {
                self.record_last_error_notice(note.to_owned());
            }
            None if is_healthy_stats(&stats) => {
                self.clear_last_error_notice();
            }
            _ => {}
        }
        let push_errors = self.push_error_snapshot();
        let confirmations = self.frames().confirmation_snapshot();
        let update = stats_update_with_confirmations(
            self.scope.clone(),
            stats,
            self.take_pending_rtt_ms(),
            push_errors,
            confirmations,
        );
        self.handle.update_if(move |st, tx| {
            let changed = update(st);
            st.flush_pointer_mode(tx);
            changed
        });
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
            self.handle.update_if(move |st, tx| {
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
                let now_us = plugged_in_media::now_monotonic_us();
                // Moves land through `cursor_offset` (`Live`); only glyph changes or
                // auto-lock capture transitions rebuild the view.
                let cursor_changed = st.apply_remote_cursor(cursor, now_us);
                let lock_changed = st.evaluate_auto_lock(Some(tx), now_us);
                st.schedule_auto_lock_wake(tx);
                cursor_changed || lock_changed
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
        self.handle.update_if(move |st, _tx| {
            let status = humanize_disconnect_reason(&status);
            let mut changed = false;
            if st.host_streaming != streaming {
                st.host_streaming = streaming;
                changed = true;
            }
            if let Some(addr) = target {
                let next = addr.to_string();
                if st.host_target.as_deref() != Some(next.as_str()) {
                    st.host_target = Some(next);
                    changed = true;
                }
            } else if !streaming && st.host_target.take().is_some() {
                changed = true;
            }
            if st.host_source != source {
                st.host_source = source;
                changed = true;
            }
            if st.host_status.as_deref() != Some(status.as_str()) {
                st.host_status = Some(status.clone());
                changed = true;
            }
            if st.notice.as_deref() != Some(status.as_str()) {
                st.notice = Some(status);
                changed = true;
            }
            changed
        });
    }

    fn on_host_abr(&self, abr_target_kbps: u32, fec_group_size: usize) {
        self.handle.update_if(move |st, _tx| {
            let abr_changed = st.telemetry.abr_target_kbps != abr_target_kbps;
            let fec_changed = st.telemetry.fec_group_size != fec_group_size;
            st.telemetry.abr_target_kbps = abr_target_kbps;
            st.telemetry.fec_group_size = fec_group_size;
            (st.tab == ShellTab::Viewer && st.waterfall.visible && abr_changed)
                || (st.tab == ShellTab::Peers && st.host_streaming && (abr_changed || fec_changed))
        });
    }

    fn on_host_injected_count(&self, count: u64) {
        self.handle.update_if(move |st, _tx| {
            st.video_host_injected = count;
            // Not currently rendered anywhere in the UI tree.
            false
        });
    }

    fn on_virtual_display(&self, active: bool, notice: String) {
        self.handle.update_if(move |st, _tx| {
            let mut changed = false;
            if st.topology.virtual_display_active != active {
                st.topology.virtual_display_active = active;
                changed = true;
            }
            if st.notice.as_deref() != Some(notice.as_str()) {
                st.notice = Some(notice);
                changed = true;
            }
            changed
        });
    }

    fn on_notice(&self, message: String) {
        if is_error_session_notice(&message) {
            self.record_last_error_notice(message.clone());
        }
        let scope = self.scope.clone();
        self.handle.update_if(move |st, _tx| {
            if !scope.is_current() || st.notice.as_deref() == Some(message.as_str()) {
                return false;
            }
            st.notice = Some(message);
            true
        });
    }
}

/// Rolling-upgrade window for `SeatDescriptor` / KVM interop (ADR-004 §3): `v1..=v2`.
#[must_use]
pub(crate) fn seat_descriptor_version_supported(protocol_version: u32) -> bool {
    (SEAT_KVM_MIN_PROTOCOL_VERSION..=SEAT_PROTOCOL_VERSION).contains(&protocol_version)
}

/// Return `true` when changing from `prev` to `next` affects something rendered on `tab`.
/// On tabs other than `ShellTab::Peers`, high-frequency KVM session counters do not render and
/// must not trigger a 750 ms UI rebuild.
fn seat_descriptor_visibly_changed(
    prev: Option<&SeatDescriptor>,
    next: &SeatDescriptor,
    tab: ShellTab,
) -> bool {
    let Some(prev) = prev else {
        return true;
    };
    if tab == ShellTab::Peers {
        return prev != next;
    }
    if prev.active_session == next.active_session {
        return prev != next;
    }
    // Compare everything except the 6 KVM telemetry counters inside `active_session`.
    let active_changed_visibly = match (&prev.active_session, &next.active_session) {
        (Some(a), Some(b)) => {
            a.session_id != b.session_id
                || a.peer_daemon_id != b.peer_daemon_id
                || a.peer_label != b.peer_label
                || a.role != b.role
                || a.edge != b.edge
                || a.local_addr != b.local_addr
                || a.peer_addr != b.peer_addr
                || a.connected != b.connected
                || a.focus_remote != b.focus_remote
        }
        (None, None) => false,
        _ => true,
    };
    if active_changed_visibly {
        return true;
    }
    prev.protocol_version != next.protocol_version
        || prev.os != next.os
        || prev.host_name != next.host_name
        || prev.form_factor != next.form_factor
        || prev.roles != next.roles
        || prev.readiness != next.readiness
        || prev.permissions != next.permissions
        || prev.topology != next.topology
        || prev.owner_pid != next.owner_pid
        || prev.owner_generation != next.owner_generation
        || prev.active_screen_session != next.active_screen_session
        || prev.more_screen_sessions != next.more_screen_sessions
        || prev.recent_logs != next.recent_logs
        || prev.sources != next.sources
}

pub(crate) fn apply_seat_descriptor(st: &mut ViewerState, desc: SeatDescriptor) -> bool {
    let mut changed = false;
    if !seat_descriptor_version_supported(desc.protocol_version) {
        let msg = format!(
            "Incompatible plugged-in-agent seat protocol v{} (this app supports v{}..=v{}); update Plugged-In Agent.app or Plugged-In.app",
            desc.protocol_version, SEAT_KVM_MIN_PROTOCOL_VERSION, SEAT_PROTOCOL_VERSION
        );
        if st.seat_agent_connected {
            st.seat_agent_connected = false;
            changed = true;
        }
        if st.seat_agent_error.as_deref() != Some(msg.as_str()) {
            st.seat_agent_error = Some(msg);
            changed = true;
        }
        if st.seat_descriptor.take().is_some() {
            changed = true;
        }
        st.io_fabric_last_synced_focus.clear();
        return changed;
    }
    if !st.seat_agent_connected {
        st.seat_agent_connected = true;
        changed = true;
    }
    if st.seat_agent_error.take().is_some() {
        changed = true;
    }
    if st.permissions_probing {
        st.permissions_probing = false;
        changed = true;
    }
    if st.permissions != desc.permissions {
        st.permissions = desc.permissions.clone();
        changed = true;
    }
    if !desc.host_name.is_empty() && st.topology.local_name != desc.host_name {
        st.topology.local_name = desc.host_name.clone();
        changed = true;
    }
    if !desc.topology.displays.is_empty() && st.topology.local_topology != desc.topology {
        st.topology.local_topology = desc.topology.clone();
        changed = true;
    }
    if let Some(ref active) = desc.active_session
        && !active.peer_label.is_empty()
    {
        if st.topology.remote_name != active.peer_label {
            st.topology.remote_name = active.peer_label.clone();
            changed = true;
        }
        if st.topology.seam_edge != active.edge {
            st.topology.seam_edge = active.edge;
            changed = true;
        }
    }
    if seat_descriptor_visibly_changed(st.seat_descriptor.as_ref(), &desc, st.tab) {
        changed = true;
    }
    if st.seat_descriptor.as_ref() != Some(&desc) {
        st.seat_descriptor = Some(desc);
    }
    st.sync_io_fabric_focus_from_seat(false);
    changed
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
    // Warm VideoToolbox once with a local test frame while the agent negotiates the grant.
    #[cfg(target_os = "macos")]
    plugged_in_media::prewarm_platform_decoder_async();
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
            max_fps: Some(120),
            requested_width: None,
            requested_height: None,
            video_chroma: None,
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let track = plugged_in_session::audio::desktop_track(&cfg.session_binding_token);
        Ok(match plugged_in_session::audio::desktop_playback(track) {
            Ok(audio) => {
                plugged_in_session::spawn_pinned_viewer_with_audio(cfg, host, audio.wait_for_user())
            }
            Err(error) => {
                eprintln!("Screen audio playback unavailable: {error}");
                plugged_in_session::spawn_pinned_viewer_audio_unavailable(cfg, host)
            }
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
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
        offer,
        transport,
    } = prepared;
    let pifs_caps = plugged_in_protocol::negotiate_pifs_capabilities(
        answer.pifs_capabilities,
        offer.pifs_capabilities,
    );
    let grant = commit_seat_screen_viewer_grant(client, &session_id, answer)?;
    match spawn_seat_pinned_viewer(&grant, transport, host, telemetry) {
        Ok(handle) => {
            handle.set_pifs_capabilities(pifs_caps);
            Ok((grant, handle))
        }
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
        #[expect(
            clippy::disallowed_methods,
            reason = "home(receiver::run_exit_teardown): `plugged-in-exit-seat-stop` thread bounded by the exit teardown budget"
        )]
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
    #[expect(
        clippy::disallowed_methods,
        reason = "home(receiver::run_exit_teardown): `plugged-in-exit-viewer-join` thread joins the viewer outside its slot"
    )]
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
    poll_stop: Arc<WanHudStop>,
) {
    #[expect(clippy::disallowed_methods, reason = "home(receiver::spawn_seat_poller): `plugged-in-seat-poll` loop with shared shutdown and WanHudStop")]
    let _ = std::thread::Builder::new()
        .name("plugged-in-seat-poll".into())
        .spawn(move || {
            let mut last_connected: Option<bool> = None;
            let mut last_desc: Option<SeatDescriptor> = None;
            let mut last_err: Option<String> = None;

            while !shutdown.load(Ordering::Relaxed) && !poll_stop.is_stopped() {
                match seat_client.as_ref() {
                    Some(client) => match client.status() {
                        Ok(desc) => {
                            let changed = last_connected != Some(true)
                                || last_desc.as_ref() != Some(&desc);
                            if changed {
                                last_connected = Some(true);
                                last_err = None;
                                last_desc = Some(desc.clone());
                                handle.update_if(move |st, _tx| apply_seat_descriptor(st, desc));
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
                                let local_perms = crate::state::probe_local_permissions();
                                handle.update_if(move |st, _tx| {
                                    let mut ui_changed = false;
                                    if st.seat_agent_connected {
                                        st.seat_agent_connected = false;
                                        ui_changed = true;
                                    }
                                    if st.seat_agent_error.as_deref() != Some(msg.as_str()) {
                                        st.seat_agent_error = Some(msg);
                                        ui_changed = true;
                                    }
                                    if st.seat_descriptor.take().is_some() {
                                        ui_changed = true;
                                    }
                                    if st.permissions_probing {
                                        st.permissions_probing = false;
                                        ui_changed = true;
                                    }
                                    if st.permissions != local_perms {
                                        st.permissions = local_perms;
                                        ui_changed = true;
                                    }
                                    ui_changed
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
                            let local_perms = crate::state::probe_local_permissions();
                            handle.update_if(move |st, _tx| {
                                let mut ui_changed = false;
                                if st.seat_agent_connected {
                                    st.seat_agent_connected = false;
                                    ui_changed = true;
                                }
                                if st.seat_agent_error.as_deref() != Some(msg.as_str()) {
                                    st.seat_agent_error = Some(msg);
                                    ui_changed = true;
                                }
                                if st.seat_descriptor.take().is_some() {
                                    ui_changed = true;
                                }
                                if st.permissions_probing {
                                    st.permissions_probing = false;
                                    ui_changed = true;
                                }
                                if st.permissions != local_perms {
                                    st.permissions = local_perms;
                                    ui_changed = true;
                                }
                                ui_changed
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
                if poll_stop.wait_timeout(sleep_dur) {
                    break;
                }
            }
        });
}

/// Rate-gated WAN HUD ticker for the explicit CLI harness session (no pinned viewer):
/// 10 Hz while HUD/waterfall are visible, 1 Hz while hidden, waking immediately on toggle/stop.
fn spawn_harness_wan_hud_ticker(
    handle: AppHandle<ViewerState>,
    shutdown: Arc<AtomicBool>,
    poll_stop: Arc<WanHudStop>,
) {
    #[expect(
        clippy::disallowed_methods,
        reason = "home(receiver::spawn_harness_wan_hud_ticker): `plugged-in-wan-hud` harness ticker with shared shutdown"
    )]
    let _ = std::thread::Builder::new()
        .name("plugged-in-wan-hud".into())
        .spawn(move || {
            while !shutdown.load(Ordering::Relaxed) && !poll_stop.is_stopped() {
                let (stopped, woke_for_change, now_active) =
                    poll_stop.wait_timeout_or_wake(WAN_HUD_TICK_ACTIVE, WAN_HUD_TICK_IDLE);
                if stopped || shutdown.load(Ordering::Relaxed) {
                    break;
                }
                if woke_for_change && !now_active {
                    continue;
                }
                let now_us = plugged_in_media::now_monotonic_us();
                handle.update_if(move |st, _tx| st.on_wan_tick(None, now_us));
            }
        });
}

/// Ensures [`WanHudStop::mark_exited`] always runs when the per-viewer ticker thread exits.
#[must_use]
struct ViewerWanHudExitGuard(Arc<WanHudStop>);

impl Drop for ViewerWanHudExitGuard {
    fn drop(&mut self) {
        self.0.mark_exited();
    }
}

/// Per-session rate-gated WAN HUD ticker for an installed pinned viewer:
/// 10 Hz while HUD/waterfall are visible, 1 Hz while hidden.
///
/// Holds only a [`Weak`] reference to [`ActiveViewer`] and waits on `stop` (`Condvar`), so
/// disconnecting, retiring, replacing, or exiting wakes and terminates the thread immediately
/// without polling a dead viewer or holding the final `Arc<PinnedViewerHandle>`.
pub(crate) fn spawn_viewer_wan_hud_ticker(
    viewer: Weak<ActiveViewer>,
    scope: ViewerScope,
    stop: Arc<WanHudStop>,
    app_shutdown: Arc<AtomicBool>,
    handle: AppHandle<ViewerState>,
) {
    let thread_stop = Arc::clone(&stop);
    #[expect(
        clippy::disallowed_methods,
        reason = "home(receiver::spawn_viewer_wan_hud_ticker): `plugged-in-wan-hud` viewer ticker with ViewerWanHudExitGuard"
    )]
    let spawned = std::thread::Builder::new()
        .name("plugged-in-wan-hud".into())
        .spawn(move || {
            let _exit_guard = ViewerWanHudExitGuard(Arc::clone(&thread_stop));
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let mut last_sound = None;
            while !thread_stop.is_stopped() && !app_shutdown.load(Ordering::Relaxed) {
                let (stopped, woke_for_change, now_active) =
                    thread_stop.wait_timeout_or_wake(WAN_HUD_TICK_ACTIVE, WAN_HUD_TICK_IDLE);
                if stopped || app_shutdown.load(Ordering::Relaxed) {
                    break;
                }
                if woke_for_change && !now_active {
                    continue;
                }
                if !scope.is_current() {
                    thread_stop.stop();
                    break;
                }
                let Some(active) = viewer.upgrade() else {
                    thread_stop.stop();
                    break;
                };
                let link = (active.handle.carrier_tier(), active.handle.network_path());
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                let sound_changed = {
                    let sound = active.handle.sound_state();
                    let sound_active = matches!(
                        sound,
                        Some(
                            plugged_in_session::audio::SoundState::Waiting
                                | plugged_in_session::audio::SoundState::AwaitingHost
                                | plugged_in_session::audio::SoundState::Receiving
                        )
                    );
                    active.audio_coex.set_sound_active(sound_active);
                    std::mem::replace(&mut last_sound, sound) != sound
                };
                #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                let sound_changed = false;
                drop(active);
                let now_us = plugged_in_media::now_monotonic_us();
                let tick_scope = scope.clone();
                handle.update_if(move |st, _tx| {
                    if !tick_scope.is_current() {
                        return false;
                    }
                    st.on_wan_tick(Some(link), now_us) || sound_changed
                });
            }
        });
    if spawned.is_err() {
        stop.stop();
        stop.mark_exited();
    }
}

/// Ensures [`IdleCursorSchedule::mark_exited`] always runs when its worker thread exits.
#[must_use]
struct IdleCursorExitGuard(Arc<IdleCursorSchedule>);

impl Drop for IdleCursorExitGuard {
    fn drop(&mut self) {
        self.0.mark_exited();
    }
}

/// Worker that hands the cursor overlay back to the remote position once the local pointer
/// has rested for `LOCAL_CURSOR_AUTHORITY_US`.
///
/// It sleeps on `schedule` until the deadline the last pointer move armed, and waits without
/// polling while none is armed. When a deadline comes due it queues one UI update, fenced by
/// `scope`: a viewer that was replaced in the meantime moves nothing. The update moves the
/// overlay through its `Live` binding and re-runs the view only when the glyph appears or
/// disappears. The thread ends when `schedule` is stopped: on disconnect, on replacement, at
/// exit teardown, or when its owner is dropped.
pub(crate) fn spawn_idle_cursor_worker(
    schedule: Arc<IdleCursorSchedule>,
    scope: ViewerScope,
    handle: AppHandle<ViewerState>,
) {
    let worker = Arc::clone(&schedule);
    #[expect(
        clippy::disallowed_methods,
        reason = "home(receiver::spawn_idle_cursor_worker): `plugged-in-idle-cursor` worker with IdleCursorExitGuard"
    )]
    let spawned = std::thread::Builder::new()
        .name("plugged-in-idle-cursor".into())
        .spawn(move || {
            let _exit_guard = IdleCursorExitGuard(Arc::clone(&worker));
            worker.run(plugged_in_media::now_monotonic_us, || {
                if !scope.is_current() {
                    worker.stop();
                    return;
                }
                let update = idle_cursor_update(scope.clone());
                handle.update_if(move |st, _tx| update(st, plugged_in_media::now_monotonic_us()));
            });
        });
    if spawned.is_err() {
        // No worker: the cursor is reconciled by the next `PICR` packet, as before.
        schedule.stop();
        schedule.mark_exited();
    }
}

/// The queued UI update for a due idle cursor deadline of the viewer in `scope`. Returns
/// whether the view must re-run (the glyph appeared or disappeared).
fn idle_cursor_update(
    scope: ViewerScope,
) -> impl FnOnce(&mut ViewerState, u64) -> bool + Send + 'static {
    move |st, now_us| scope.is_current() && st.reconcile_idle_cursor(now_us)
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
    handle.update_if(move |st, _tx| {
        if st.telemetry.gpu_label == gpu_label {
            return false;
        }
        st.telemetry.gpu_label = gpu_label;
        true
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
    let poll_stop = Arc::new(WanHudStop::default());
    spawn_seat_poller(
        seat_client.clone(),
        handle.clone(),
        Arc::clone(&poll_shutdown),
        Arc::clone(&poll_stop),
    );
    let has_harness = harness_session.is_some();
    let session = SessionHandle::new(
        host,
        harness_session,
        seat_client,
        handle.clone(),
        Arc::clone(&poll_shutdown),
        Some(Arc::clone(&poll_stop)),
    );
    if has_harness {
        // The harness host is never replaced, so its cursor worker lives as long as the
        // session handle does.
        let idle_cursor = Arc::new(IdleCursorSchedule::default());
        spawn_idle_cursor_worker(
            Arc::clone(&idle_cursor),
            ViewerScope::shared(),
            handle.clone(),
        );
        spawn_harness_wan_hud_ticker(handle, poll_shutdown, poll_stop);
        return session.with_harness_idle_cursor(idle_cursor);
    }
    session
}

fn post_notice(handle: &AppHandle<ViewerState>, msg: String) {
    handle.update_if(move |st, _tx| {
        if st.notice.as_deref() == Some(msg.as_str()) {
            return false;
        }
        st.notice = Some(msg);
        true
    });
}

fn apply_manual_screen_stop_result<C: SeatClient>(
    client: Option<&C>,
    session_id: Option<String>,
    scope: ViewerScope,
    handle: &AppHandle<ViewerState>,
) {
    let Some(client) = client else {
        let update = manual_screen_stop_update(
            scope,
            None,
            "seat.sock path unavailable on this platform.".into(),
        );
        handle.update_if(move |st, _tx| update(st));
        return;
    };
    match client.stop_screen_session(session_id) {
        Ok(msg) => {
            let refreshed = client.status().ok();
            let update = manual_screen_stop_update(scope, refreshed, msg);
            handle.update_if(move |st, _tx| update(st));
        }
        Err(err) => {
            let msg = format!("Could not stop screen-sharing session: {err}");
            let update = manual_screen_stop_update(scope, None, msg);
            handle.update_if(move |st, _tx| update(st));
        }
    }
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
#[allow(
    clippy::too_many_lines,
    reason = "single top-level SessionCommand dispatcher mirroring every UI command arm"
)]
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
        SessionCommand::ReleaseAllNow => session.release_all_now(),
        SessionCommand::ReleaseAllFor(generation) => {
            let _ = session.release_all_for_generation(generation);
        }
        SessionCommand::ForceKeyframe => {
            if let Some(viewer) = session.active_pinned_viewer().as_deref() {
                viewer.handle.force_keyframe();
            } else if let Some(harness) = session.harness_session.as_deref() {
                harness.send(plugged_in_session::SessionCommand::ForceKeyframe);
            }
        }
        SessionCommand::SetQualityPreset(preset) => {
            session.apply_quality_preset(preset);
        }
        SessionCommand::StartHost { target, source } => {
            #[cfg(test)]
            session.note_dispatch(crate::state::DispatchNote::StartHost(target));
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
            #[expect(clippy::disallowed_methods, reason = "home(receiver::dispatch_command): one-shot `plugged-in-flight-bundle` diagnostic bundle writer")]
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
            #[expect(
                clippy::disallowed_methods,
                reason = "home(receiver::dispatch_command): one-shot `plugged-in-seat-focus` RPC off the UI thread"
            )]
            let _ = std::thread::Builder::new()
                .name("plugged-in-seat-focus".into())
                .spawn(move || {
                    let Some(client) = client else {
                        // ast-grep-ignore: no-unconditional-ui-update -- one-shot seat focus command sets notice
                        h.update(|st, _tx| {
                            st.notice = Some("seat.sock path unavailable on this platform.".into());
                        });
                        return;
                    };
                    match client.request_focus(remote) {
                        Ok(msg) => {
                            let refreshed = client.status().ok();
                            // ast-grep-ignore: no-unconditional-ui-update -- one-shot seat focus command updates seat and notice
                            h.update(move |st, _tx| {
                                if let Some(desc) = refreshed {
                                    apply_seat_descriptor(st, desc);
                                }
                                st.notice = Some(msg);
                            });
                        }
                        Err(err) => {
                            let msg = format!("Seat focus request failed: {err}");
                            // ast-grep-ignore: no-unconditional-ui-update -- one-shot seat focus error sets notice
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
            #[expect(
                clippy::disallowed_methods,
                reason = "home(receiver::dispatch_command): one-shot `plugged-in-seat-stop` RPC off the UI thread"
            )]
            let _ = std::thread::Builder::new()
                .name("plugged-in-seat-stop".into())
                .spawn(move || {
                    let Some(client) = client else {
                        // ast-grep-ignore: no-unconditional-ui-update -- one-shot seat stop command sets notice
                        h.update(|st, _tx| {
                            st.notice = Some("seat.sock path unavailable on this platform.".into());
                        });
                        return;
                    };
                    match client.stop_session(session_id) {
                        Ok(msg) => {
                            let refreshed = client.status().ok();
                            // ast-grep-ignore: no-unconditional-ui-update -- one-shot seat stop command updates seat and notice
                            h.update(move |st, _tx| {
                                if let Some(desc) = refreshed {
                                    apply_seat_descriptor(st, desc);
                                }
                                st.notice = Some(msg);
                            });
                        }
                        Err(err) => {
                            let msg = format!("Could not stop seat session: {err}");
                            // ast-grep-ignore: no-unconditional-ui-update -- one-shot seat stop error sets notice
                            h.update(move |st, _tx| {
                                st.notice = Some(msg);
                            });
                        }
                    }
                });
        }
        SessionCommand::StopSeatScreenSession(session_id) => {
            // Stop local presentation first so input stops flowing even if seat.sock is down.
            let retired_scope = session.retire_pinned_viewer();
            let client = seat_client.cloned();
            let h = handle.clone();
            #[expect(
                clippy::disallowed_methods,
                reason = "home(receiver::dispatch_command): one-shot `plugged-in-seat-screen-stop` RPC off the UI thread"
            )]
            let _ = std::thread::Builder::new()
                .name("plugged-in-seat-screen-stop".into())
                .spawn(move || {
                    apply_manual_screen_stop_result(client.as_ref(), session_id, retired_scope, &h);
                });
        }
        SessionCommand::RefreshSeat => {
            let client = seat_client.cloned();
            let h = handle.clone();
            #[expect(
                clippy::disallowed_methods,
                reason = "home(receiver::dispatch_command): one-shot `plugged-in-seat-refresh` RPC off the UI thread"
            )]
            let _ = std::thread::Builder::new()
                .name("plugged-in-seat-refresh".into())
                .spawn(move || match client.as_ref().map(SeatClient::status) {
                    Some(Ok(desc)) => {
                        // ast-grep-ignore: no-unconditional-ui-update -- user-triggered refresh updates seat descriptor and notice
                        h.update(move |st, _tx| {
                            apply_seat_descriptor(st, desc);
                            st.notice = Some("Refreshed live status from plugged-in-agent.".into());
                        });
                    }
                    Some(Err(err)) => {
                        let msg = err.to_string();
                        let fresh = crate::state::probe_local_permissions();
                        // ast-grep-ignore: no-unconditional-ui-update -- user-triggered refresh error updates fallback permissions and notice
                        h.update(move |st, _tx| {
                            st.seat_agent_connected = false;
                            st.seat_agent_error = Some(msg.clone());
                            st.seat_descriptor = None;
                            st.permissions_probing = false;
                            st.permissions = fresh;
                            st.notice = Some(format!(
                                "plugged-in-agent not reachable ({}); showing local probe.",
                                crate::state::clean_error_text(&msg)
                            ));
                        });
                    }
                    None => {
                        let fresh = crate::state::probe_local_permissions();
                        // ast-grep-ignore: no-unconditional-ui-update -- user-triggered refresh updates local permissions and notice
                        h.update(move |st, _tx| {
                            st.permissions_probing = false;
                            st.permissions = fresh;
                            st.notice = Some("Refreshed local OS permission statuses.".into());
                        });
                    }
                });
        }
        SessionCommand::ManualReconnect { request } => {
            let route = session.reconnect_route();
            let owner_route = matches!(route, ReconnectRoute::Owner(_));
            // Reports the result when dropped, wherever the request ends. Only the signalling
            // owner may attach a viewer for the request, and only until it is done with it.
            let mut completion = ReconnectCompletion {
                handle: handle.clone(),
                request_seq: request.request_seq,
                attach_window: owner_route
                    .then(|| session.open_reconnect_window(request.request_seq)),
                outcome: None,
            };
            if owner_route {
                // The signalling owner talks to the agent and the peer: off the UI thread.
                #[expect(
                    clippy::disallowed_methods,
                    reason = "home(receiver::dispatch_command): `plugged-in-viewer-reconnect` worker reporting completion"
                )]
                let spawned = std::thread::Builder::new()
                    .name("plugged-in-viewer-reconnect".into())
                    .spawn(move || {
                        let mut completion = completion;
                        completion.outcome = Some(run_manual_reconnect(&route, &request, || {}));
                    });
                if spawned.is_err() {
                    // The dropped closure reported "ended unexpectedly". Say why.
                    post_notice(
                        handle,
                        "Could not start the reconnect worker thread.".into(),
                    );
                }
            } else {
                completion.outcome = Some(run_manual_reconnect(&route, &request, || {
                    dispatch_command(session, SessionCommand::RefreshSeat);
                }));
            }
        }
        SessionCommand::RequestPermission(kind) => {
            let client = seat_client.cloned();
            let h = handle.clone();
            #[expect(clippy::disallowed_methods, reason = "home(receiver::dispatch_command): one-shot `plugged-in-perms-request` RPC off the UI thread")]
            let _ = std::thread::Builder::new()
                .name("plugged-in-perms-request".into())
                .spawn(move || {
                    if let Some(ref client) = client {
                        match client.request_permission(kind) {
                            Ok(desc) => {
                                let perm_title = desc.permissions.display_title(kind).to_owned();
                                let app_name = desc.permissions.responsible_app.clone();
                                // ast-grep-ignore: no-unconditional-ui-update -- one-shot permission request updates seat descriptor and notice
                                h.update(move |st, _tx| {
                                    apply_seat_descriptor(st, desc);
                                    st.notice = Some(format!(
                                        "Requested {perm_title} for {app_name} via plugged-in-agent."
                                    ));
                                });
                                // Poll agent status for 60 s so live Accessibility toggle turns green automatically.
                                if cfg!(target_os = "macos") && kind == PermissionKind::Accessibility
                                {
                                    #[expect(
                                        clippy::disallowed_methods,
                                        reason = "home(macos-tcc): bounded 60s poll for live Accessibility grant"
                                    )]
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
                                            // ast-grep-ignore: no-unconditional-ui-update -- Accessibility grant edge updates seat descriptor and notice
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
                                // ast-grep-ignore: no-unconditional-ui-update -- permission request failure notice before local fallback
                                h.update(move |st, _tx| {
                                    st.notice = Some(msg);
                                });
                            }
                        }
                    }

                    // Fallback when plugged-in-agent is not yet running.
                    let req_err = plugged_in_platform::request_and_open_settings(kind).err();
                    let fresh = crate::state::probe_local_permissions();
                    let err_msg = req_err.map(|e| format!("{}: {e}", kind.title()));
                    // ast-grep-ignore: no-unconditional-ui-update -- local permission request updates probe state and notice
                    h.update(move |st, _tx| {
                        st.permissions_probing = false;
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
            #[expect(clippy::disallowed_methods, reason = "home(receiver::dispatch_command): one-shot `plugged-in-reveal-finder` RPC off the UI thread")]
            let _ = std::thread::Builder::new()
                .name("plugged-in-reveal-finder".into())
                .spawn(move || {
                    if let Some(ref client) = client
                        && let Ok(msg) = client.reveal_agent_in_finder()
                    {
                        // ast-grep-ignore: no-unconditional-ui-update -- one-shot reveal command sets notice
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
                    // ast-grep-ignore: no-unconditional-ui-update -- one-shot reveal fallback sets notice
                    h.update(move |st, _tx| {
                        st.notice = Some(msg);
                    });
                });
        }
        SessionCommand::RelaunchApp => {
            let h = handle.clone();
            #[expect(
                clippy::disallowed_methods,
                reason = "home(receiver::dispatch_command): one-shot `plugged-in-relaunch` off the UI thread"
            )]
            let _ = std::thread::Builder::new()
                .name("plugged-in-relaunch".into())
                .spawn(move || {
                    if let Err(err) = plugged_in_platform::relaunch_current_app() {
                        let msg = format!("Relaunch unavailable: {err}");
                        // ast-grep-ignore: no-unconditional-ui-update -- one-shot relaunch error sets notice
                        h.update(move |st, _tx| {
                            st.notice = Some(msg);
                        });
                    }
                });
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "home(tests): unit tests spawn concurrent teardown/toggle actors and pace assertions"
)]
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
    fn rtt_bucket_quantises_to_whole_milliseconds() {
        assert_eq!(rtt_bucket(f64::NAN), None);
        assert_eq!(rtt_bucket(0.0), None);
        assert_eq!(rtt_bucket(-1.0), None);
        assert_eq!(rtt_bucket(0.05), Some(0));
        assert_eq!(rtt_bucket(0.9), Some(0));
        assert_eq!(rtt_bucket(1.0), Some(1));
        assert_eq!(rtt_bucket(4.1), Some(4));
        assert_eq!(rtt_bucket(4.4), Some(4));
        assert_eq!(rtt_bucket(4.6), Some(5));
    }

    #[test]
    fn wan_hud_stop_wakes_immediately_on_stop_and_diagnostics_toggle() {
        let latch = Arc::new(WanHudStop::default());
        assert!(!latch.is_diagnostics_active());

        let t_latch = Arc::clone(&latch);
        let toggle_handle = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let res = t_latch.wait_timeout_or_wake(Duration::from_secs(5), Duration::from_secs(5));
            (res, start.elapsed())
        });
        std::thread::sleep(Duration::from_millis(15));
        latch.set_diagnostics_active(true);
        let (res, elapsed) = toggle_handle.join().expect("toggle waiter thread");
        assert_eq!(res, (false, true, true));
        assert!(
            elapsed < Duration::from_millis(500),
            "expected immediate wake on diagnostics toggle, got {elapsed:?}"
        );

        let s_latch = Arc::clone(&latch);
        let stop_handle = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let stopped = s_latch.wait_timeout(Duration::from_secs(5));
            (stopped, start.elapsed())
        });
        std::thread::sleep(Duration::from_millis(15));
        latch.stop();
        let (stopped, elapsed) = stop_handle.join().expect("stop waiter thread");
        assert!(stopped);
        assert!(
            elapsed < Duration::from_millis(500),
            "expected immediate wake on stop, got {elapsed:?}"
        );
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
            !apply_stats_update(&mut st, base.clone(), Some(4.3)),
            "HUD-off stats tick with unchanged whole-ms RTT (4 ms) must skip UI rebuild"
        );
        assert_eq!(st.telemetry.frames_rendered, 5_000);
        assert!(
            apply_stats_update(&mut st, base.clone(), Some(5.0)),
            "visible top-bar RTT change (4 -> 5 ms) must rebuild"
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

        // On Peers tab, new forwarded input events and 0.1 ms RTT changes trigger rebuilds while
        // unchanged ticks skip.
        st.tab = ShellTab::Peers;
        assert!(!apply_stats_update(&mut st, base.clone(), None));
        st.send_input_kind(plugged_in_protocol::InputKind::MouseAbs, 0, 100, 200);
        assert!(apply_stats_update(&mut st, base.clone(), None));
        assert!(
            apply_stats_update(&mut st, base.clone(), Some(5.2)),
            "Peers tab displays tenths of ms RTT, so 5.0 -> 5.2 must rebuild"
        );
        assert!(!apply_stats_update(&mut st, base.clone(), Some(5.21)));

        // On Topology tab, dimension changes trigger a rebuild because Topology displays stream size.
        st.tab = ShellTab::Topology;
        assert!(!apply_stats_update(&mut st, base.clone(), None));
        let mut resized = base;
        resized.width = 2560;
        resized.height = 1440;
        assert!(
            apply_stats_update(&mut st, resized, None),
            "Topology tab displays stream dimensions, so resize must rebuild"
        );

        // In immersive fullscreen, top-bar RTT and HUD/waterfall metric deltas skip rebuilds
        // even when both HUD and waterfall are enabled.
        st.tab = ShellTab::Viewer;
        st.show_hud = true;
        st.waterfall.visible = true;
        st.immersive_fullscreen.store(true, Ordering::Release);
        let immersive_next = SessionStats {
            status: SessionLinkStatus::Live,
            width: 2560,
            height: 1440,
            fps: 90.0,
            bitrate_mbps: 12.0,
            decode_ms: 4.2,
            gpu_ms: 1.9,
            zero_copy: true,
            used_nv12_renderer: false,
            frames_rendered: 6_000,
            fec_recovered: 3,
            needs_keyframe: true,
            notice: None,
        };
        assert!(
            !apply_stats_update(&mut st, immersive_next, Some(18.0)),
            "immersive fullscreen must skip UI rebuilds for hidden RTT/HUD/waterfall deltas"
        );
        st.immersive_fullscreen.store(false, Ordering::Release);
    }

    #[test]
    fn session_handle_new_keeps_poll_stop_alive_until_drop() {
        let app = rune::App::new(rune::AppSpec::new(
            "poll-stop-constructor-test",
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
        let poll_shutdown = Arc::new(AtomicBool::new(false));
        let poll_stop = Arc::new(WanHudStop::default());
        let session = SessionHandle::new(
            host,
            None,
            None,
            handle,
            Arc::clone(&poll_shutdown),
            Some(Arc::clone(&poll_stop)),
        );
        assert!(
            !poll_shutdown.load(Ordering::SeqCst),
            "constructor must never trip poll_shutdown"
        );
        assert!(
            !poll_stop.is_stopped(),
            "constructor must never stop the shared WanHudStop latch"
        );
        session.set_diagnostics_active(true);
        assert!(poll_stop.is_diagnostics_active());
        drop(session);
        assert!(poll_shutdown.load(Ordering::SeqCst));
        assert!(poll_stop.is_stopped());
    }

    #[test]
    fn apply_seat_descriptor_skips_kvm_counter_rebuilds_off_peers_tab() {
        let mut st = ViewerState::scene_viewer_live();
        st.permissions_probing = false;
        let mut desc = st.seat_descriptor.clone().expect("fixture descriptor");
        let active = plugged_in_protocol::ActiveSeatSession {
            session_id: "sess-1".into(),
            peer_label: "Desk".into(),
            role: "sender".into(),
            edge: plugged_in_protocol::Edge::Right,
            local_addr: "127.0.0.1:1".into(),
            connected: true,
            focus_remote: false,
            events_forwarded: 10,
            ..Default::default()
        };
        desc.active_session = Some(active);
        assert!(apply_seat_descriptor(&mut st, desc.clone()));

        // Counter-only update while on Viewer/Topology/Onboarding updates stored descriptor
        // without requesting a UI rebuild.
        let mut expected = 25u64;
        {
            let active = desc.active_session.as_mut().expect("active session");
            active.events_forwarded = expected;
            active.wakeup_send_p50_us = 120;
        }
        for tab in [ShellTab::Viewer, ShellTab::Topology, ShellTab::Onboarding] {
            st.tab = tab;
            assert!(
                !apply_seat_descriptor(&mut st, desc.clone()),
                "KVM counter tick must skip rebuild on {tab:?}"
            );
            assert_eq!(
                st.active_seat_session().map(|s| s.events_forwarded),
                Some(expected)
            );
            expected += 1;
            desc.active_session
                .as_mut()
                .expect("active session")
                .events_forwarded = expected;
        }

        // Changing focus_remote (rendered in top bar) always rebuilds on Viewer.
        st.tab = ShellTab::Viewer;
        desc.active_session
            .as_mut()
            .expect("active session")
            .focus_remote = true;
        assert!(apply_seat_descriptor(&mut st, desc.clone()));

        // On Peers tab, counter-only updates do rebuild.
        st.tab = ShellTab::Peers;
        desc.active_session
            .as_mut()
            .expect("active session")
            .events_forwarded += 5;
        assert!(apply_seat_descriptor(&mut st, desc));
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
        let session =
            SessionHandle::new(host, None, None, handle, Arc::clone(&polling_stopped), None);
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
        disconnect_update(scope.clone(), listen, None, None)(&mut st);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert!(!st.remote_held.any());
        assert_eq!(st.status, ConnectionStatus::Disconnected);

        // The tick that follows finds the session gone already. Nothing more is sent, and
        // the disconnect card stays.
        let _ = stats_update(scope, waiting_stats(), None, PushErrorSnapshot::default())(&mut st);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert_eq!(st.status, ConnectionStatus::Disconnected);

        // The shared harness host is never replaced: its disconnect always releases. Its
        // peer dials in again first.
        assert!(ViewerScope::shared().is_current());
        st.status = ConnectionStatus::Live;
        assert!(st.forward_key(0x04, true));
        disconnect_update(ViewerScope::shared(), listen, None, None)(&mut st);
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
        let late_stats = stats_update(
            old.clone(),
            waiting_stats(),
            Some(9.5),
            PushErrorSnapshot::default(),
        );
        let late_disconnect = disconnect_update(old, listen, Some("stale disconnect".into()), None);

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
        let _ = stats_update(
            replacement,
            waiting_stats(),
            None,
            PushErrorSnapshot::default(),
        )(&mut st);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert!(!st.remote_held.any());
    }

    #[test]
    fn disconnect_update_preserves_reason_and_peer_and_fences_stale_generation() {
        use crate::state::{SeatViewerSummary, WireInput};

        let current = Arc::new(AtomicU64::new(2));
        let scope = ViewerScope::viewer(Arc::clone(&current), 2);
        let addr: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        let fallback_surface = NativeSurface::new();

        let mut st = ViewerState::scene_viewer_live();
        st.seat_viewer = Some(SeatViewerSummary {
            session_id: "scr-reason-1".into(),
            host_label: "maybe".into(),
            interactive: true,
        });
        assert!(st.forward_key(0x04, true));
        st.wire_log.clear();

        // Active generation disconnect preserves the peer, address, and error reason.
        disconnect_update(
            scope.clone(),
            addr,
            Some("QUIC transport idle timeout".into()),
            Some(fallback_surface),
        )(&mut st);
        assert_eq!(st.status, ConnectionStatus::Disconnected);
        assert!(!st.video_peer_connected);
        assert!(st.seat_viewer.is_none());
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        let notice = st.notice.as_deref().expect("disconnect notice surfaced");
        assert!(notice.contains("maybe"), "{notice}");
        assert!(notice.contains("127.0.0.1:24940"), "{notice}");
        assert!(notice.contains("QUIC transport idle timeout"), "{notice}");
        // The card gets the genuine reason and the peer, and offers a manual reconnect.
        assert_eq!(
            st.reconnect.reason.as_deref(),
            Some("QUIC transport idle timeout")
        );
        assert_eq!(st.reconnect.last_peer_label.as_deref(), Some("maybe"));
        assert!(st.reconnect.can_manual_reconnect && !st.reconnect.in_flight);
        assert!(st.shows_disconnect_card());

        // Abrupt disconnect without an explicit prior notice still explains the disconnect.
        st.seat_viewer = Some(SeatViewerSummary {
            session_id: "scr-reason-2".into(),
            host_label: "macbook".into(),
            interactive: true,
        });
        disconnect_update(scope.clone(), addr, None, None)(&mut st);
        let notice = st.notice.as_deref().expect("fallback disconnect notice");
        assert!(notice.contains("macbook"), "{notice}");
        assert!(notice.contains("disconnected"), "{notice}");

        // Stale disconnect queued before a newer viewer started never clobbers the replacement.
        let stale = disconnect_update(scope, addr, Some("stale failure".into()), None);
        current.store(3, Ordering::Release);
        let mut live_replacement = ViewerState::scene_viewer_live();
        live_replacement.seat_viewer = Some(SeatViewerSummary {
            session_id: "scr-new-3".into(),
            host_label: "new-host".into(),
            interactive: true,
        });
        live_replacement.notice =
            Some("Authorized interactive screen session with new-host".into());
        assert!(live_replacement.forward_key(0x04, true));
        live_replacement.wire_log.clear();
        stale(&mut live_replacement);
        assert_eq!(live_replacement.status, ConnectionStatus::Live);
        assert!(live_replacement.video_peer_connected);
        assert_eq!(
            live_replacement
                .seat_viewer
                .as_ref()
                .map(|s| s.session_id.as_str()),
            Some("scr-new-3")
        );
        assert_eq!(
            live_replacement.notice.as_deref(),
            Some("Authorized interactive screen session with new-host")
        );
        assert!(live_replacement.wire_log.is_empty());
        assert!(live_replacement.remote_held.key_down(0x04));
    }

    #[test]
    fn push_frame_errors_record_drops_throttle_notices_without_vsync_misclassification() {
        use plugged_in_media::{
            ColorMatrix, FrameBacking, PixelFormat, generate_test_card_with_format,
        };

        let app = rune::App::new(rune::AppSpec::new(
            "push-frame-error-test",
            (640.0, 480.0),
            ViewerState::default,
            crate::ui::view,
        ));
        let current = Arc::new(AtomicU64::new(1));
        let drops = Arc::new(AtomicU64::new(0));
        let host = RuneScreenShareHost::new_with_drops(
            NativeSurface::new(),
            Arc::new(Mutex::new(RuneVideoBridge::without_wgpu())),
            app.handle(),
            ViewerScope::viewer(Arc::clone(&current), 1),
            Some(Arc::clone(&drops)),
        );

        let (nv12_bad, _) = generate_test_card_with_format(320, 240, 1, PixelFormat::Nv12);
        let mut invalid_frame = VideoFrame {
            frame_id: 1,
            width: 0,
            height: 0,
            pixel_format: PixelFormat::Nv12,
            matrix: ColorMatrix::Bt709Full,
            is_keyframe: true,
            capture_ts_us: 0,
            decode_done_us: 0,
            backing: FrameBacking::CpuNv12(nv12_bad),
        };

        // First push_frame error updates desktop counters and emits a UI warning immediately
        // without emitting a misclassified `ViewerVsyncMissed` flight-recorder event.
        let res = host.on_video_frame(&invalid_frame, false);
        assert!(!res.presented);
        assert_eq!(
            host.push_error_snapshot(),
            PushErrorSnapshot {
                consecutive: 1,
                total: 1,
                notices_emitted: 1,
            }
        );
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert!(host.last_push_error().is_some());
        assert!(host.active_disconnect_reason().is_some());

        // Repeated failures #2..#9 are throttled (no 120 Hz UI queue flood); #10 escalates once.
        for id in 2..=9_u32 {
            invalid_frame.frame_id = id;
            assert!(!host.on_video_frame(&invalid_frame, false).presented);
        }
        assert_eq!(
            host.push_error_snapshot(),
            PushErrorSnapshot {
                consecutive: 9,
                total: 9,
                notices_emitted: 1,
            }
        );
        invalid_frame.frame_id = 10;
        assert!(!host.on_video_frame(&invalid_frame, false).presented);
        assert_eq!(
            host.push_error_snapshot(),
            PushErrorSnapshot {
                consecutive: 10,
                total: 10,
                notices_emitted: 2,
            }
        );
        assert_eq!(drops.load(Ordering::Relaxed), 10);

        // Stats snapshot propagates cumulative and consecutive push error counts into ViewerState.
        let mut st = ViewerState::scene_viewer_live();
        st.show_hud = true;
        let stats = SessionStats {
            status: SessionLinkStatus::Live,
            width: 1920,
            height: 1080,
            fps: 120.0,
            bitrate_mbps: 18.4,
            decode_ms: 2.20,
            gpu_ms: 0.34,
            zero_copy: true,
            used_nv12_renderer: true,
            frames_rendered: 4820,
            fec_recovered: 0,
            needs_keyframe: false,
            notice: None,
        };
        assert!(apply_stats_update_with_push_errors(
            &mut st,
            &ViewerScope::shared(),
            stats,
            None,
            host.push_error_snapshot(),
        ));
        assert_eq!(st.telemetry.push_frame_errors, 10);
        assert_eq!(st.telemetry.consecutive_push_frame_errors, 10);

        // Next valid frame succeeds, clears active error state, and resets consecutive errors.
        let (nv12_good, _) = generate_test_card_with_format(320, 240, 11, PixelFormat::Nv12);
        let valid_frame = VideoFrame {
            frame_id: 11,
            width: 320,
            height: 240,
            pixel_format: PixelFormat::Nv12,
            matrix: ColorMatrix::Bt709Full,
            is_keyframe: true,
            capture_ts_us: 0,
            decode_done_us: 0,
            backing: FrameBacking::CpuNv12(nv12_good),
        };
        assert!(host.on_video_frame(&valid_frame, false).presented);
        assert_eq!(
            host.push_error_snapshot(),
            PushErrorSnapshot {
                consecutive: 0,
                total: 10,
                notices_emitted: 2,
            }
        );
        assert_eq!(host.last_push_error(), None);
        assert_eq!(host.active_disconnect_reason(), None);

        // An immediate failure right after recovery stays within the 2 s notice throttle so
        // alternating Err/Ok cannot spam UI closures.
        invalid_frame.frame_id = 12;
        assert!(!host.on_video_frame(&invalid_frame, false).presented);
        assert_eq!(
            host.push_error_snapshot(),
            PushErrorSnapshot {
                consecutive: 1,
                total: 11,
                notices_emitted: 2,
            }
        );

        // Generation fencing on `push_error_notice_update` and `clear_matching_notice_update`
        // prevents stale warnings/clears from clobbering a newer viewer session.
        let active_scope = ViewerScope::viewer(Arc::clone(&current), 1);
        assert!(push_error_notice_update(
            active_scope.clone(),
            "Frame presentation error: bad frame".into(),
        )(&mut st));
        assert!(
            !push_error_notice_update(
                active_scope.clone(),
                "Frame presentation error: bad frame".into(),
            )(&mut st),
            "duplicate warning must not trigger redundant rebuild"
        );
        assert!(
            !clear_matching_notice_update(
                active_scope.clone(),
                "Frame presentation error: different error".into(),
            )(&mut st),
            "mismatched notice must not be cleared"
        );
        assert!(clear_matching_notice_update(
            active_scope.clone(),
            "Frame presentation error: bad frame".into(),
        )(&mut st));
        assert_eq!(st.notice, None);

        current.store(2, Ordering::Release);
        st.notice = Some("Replacement session".into());
        assert!(!push_error_notice_update(
            active_scope.clone(),
            "Frame presentation error: stale".into(),
        )(&mut st));
        assert!(!clear_matching_notice_update(
            active_scope,
            "Replacement session".into(),
        )(&mut st));
        assert_eq!(st.notice.as_deref(), Some("Replacement session"));
    }

    #[test]
    fn late_frame_from_replaced_viewer_is_dropped_without_touching_its_successor() {
        use plugged_in_media::{
            ColorMatrix, FrameBacking, PixelFormat, generate_test_card_with_format,
        };

        let app = rune::App::new(rune::AppSpec::new(
            "stale-surface-generation-test",
            (640.0, 480.0),
            ViewerState::default,
            crate::ui::view,
        ));
        let bridge = Arc::new(Mutex::new(RuneVideoBridge::without_wgpu()));
        let shared = RuneScreenShareHost::new(
            NativeSurface::new(),
            Arc::clone(&bridge),
            app.handle(),
            ViewerScope::shared(),
        );
        let frame = |frame_id: u32, width: u32, height: u32| {
            let (nv12, _) = generate_test_card_with_format(320, 240, frame_id, PixelFormat::Nv12);
            VideoFrame {
                frame_id,
                width,
                height,
                pixel_format: PixelFormat::Nv12,
                matrix: ColorMatrix::Bt709Full,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::CpuNv12(nv12),
            }
        };
        let good = |frame_id: u32| frame(frame_id, 320, 240);
        let latest = |host: &RuneScreenShareHost| host.surface.latest().map(|shown| shown.id);
        let bridge_state = || {
            let bridge = bridge.lock().unwrap_or_else(PoisonError::into_inner);
            (
                bridge.surface_generation(),
                bridge.renderer_generation(),
                bridge.gpu_adapter_label(),
            )
        };

        // The shared CLI harness host has no surface generation and pushes unchecked.
        assert!(shared.surface_gen.is_none());
        assert!(shared.on_video_frame(&good(1), false).presented);
        assert_eq!(bridge_state().0, 0);

        // Viewer A takes the bridge.
        let current = Arc::new(AtomicU64::new(1));
        let drops_a = Arc::new(AtomicU64::new(0));
        let viewer_a = shared.for_viewer(
            ViewerScope::viewer(Arc::clone(&current), 1),
            Arc::clone(&drops_a),
        );
        assert_eq!(viewer_a.surface_gen, Some(1));
        assert!(viewer_a.on_video_frame(&good(10), false).presented);
        assert_eq!(latest(&viewer_a), Some(10));

        // Viewer B replaces A and presents.
        current.store(2, Ordering::Release);
        let drops_b = Arc::new(AtomicU64::new(0));
        let viewer_b = shared.for_viewer(
            ViewerScope::viewer(Arc::clone(&current), 2),
            Arc::clone(&drops_b),
        );
        assert_eq!(viewer_b.surface_gen, Some(2));
        assert!(viewer_b.on_video_frame(&good(20), false).presented);
        let installed = bridge_state();
        assert_eq!(installed.0, 2);

        // Delayed frames from A arrive after B is installed: a good one, and one that would
        // be a real presentation error if the bridge looked at it.
        for late in [good(11), frame(12, 0, 0)] {
            let res = viewer_a.on_video_frame(&late, false);
            assert!(!res.presented);
            assert!(!res.zero_copy && !res.used_nv12_renderer);
        }

        // Nothing was painted, on either surface, and the bridge is as B left it.
        assert_eq!(latest(&viewer_a), Some(10));
        assert_eq!(latest(&viewer_b), Some(20));
        assert_eq!(bridge_state(), installed);
        // No error count, UI notice, disconnect reason or drop count, on either viewer.
        for host in [&viewer_a, &viewer_b] {
            assert_eq!(host.push_error_snapshot(), PushErrorSnapshot::default());
            assert_eq!(host.last_push_error(), None);
            assert_eq!(host.active_disconnect_reason(), None);
        }
        assert_eq!(drops_a.load(Ordering::Relaxed), 0);
        assert_eq!(drops_b.load(Ordering::Relaxed), 0);

        // B keeps presenting, and so does the shared harness host.
        assert!(viewer_b.on_video_frame(&good(21), false).presented);
        assert_eq!(latest(&viewer_b), Some(21));
        assert!(shared.on_video_frame(&good(2), false).presented);

        // A real failure on the current viewer is still reported.
        assert!(!viewer_b.on_video_frame(&frame(22, 0, 0), false).presented);
        assert_eq!(
            viewer_b.push_error_snapshot(),
            PushErrorSnapshot {
                consecutive: 1,
                total: 1,
                notices_emitted: 1,
            }
        );
        assert_eq!(drops_b.load(Ordering::Relaxed), 1);
        assert!(viewer_b.active_disconnect_reason().is_some());
        assert_eq!(viewer_a.push_error_snapshot(), PushErrorSnapshot::default());
    }

    #[test]
    fn disconnect_reason_filters_informational_notices_clears_recovered_errors_and_preserves_genuine_errors()
     {
        use plugged_in_media::{
            ColorMatrix, FrameBacking, PixelFormat, generate_test_card_with_format,
        };

        let app = rune::App::new(rune::AppSpec::new(
            "disconnect-reason-filter-test",
            (640.0, 480.0),
            ViewerState::default,
            crate::ui::view,
        ));
        let current = Arc::new(AtomicU64::new(1));
        let scope = ViewerScope::viewer(Arc::clone(&current), 1);
        let host = RuneScreenShareHost::new(
            NativeSurface::new(),
            Arc::new(Mutex::new(RuneVideoBridge::without_wgpu())),
            app.handle(),
            scope.clone(),
        );
        let addr: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        let healthy_stats = SessionStats {
            status: SessionLinkStatus::Live,
            width: 1920,
            height: 1080,
            fps: 120.0,
            bitrate_mbps: 18.0,
            decode_ms: 1.5,
            gpu_ms: 0.4,
            zero_copy: true,
            used_nv12_renderer: true,
            frames_rendered: 300,
            fec_recovered: 0,
            needs_keyframe: false,
            notice: None,
        };

        // (a) Informational network rebind notice -> healthy stats -> generic disconnect message.
        host.on_notice("Network path rebound cleanly (#1)".into());
        host.on_stats(healthy_stats.clone());
        assert_eq!(host.active_disconnect_reason(), None);
        let mut st = ViewerState::scene_viewer_live();
        disconnect_update(scope.clone(), addr, host.active_disconnect_reason(), None)(&mut st);
        let notice = st.notice.as_deref().expect("generic disconnect notice");
        assert!(notice.contains("disconnected"), "{notice}");
        assert!(
            !notice.contains("rebound") && !notice.contains("rebind"),
            "informational rebind notice must not masquerade as disconnect reason: {notice}"
        );

        // Transient decode error in stats clears when healthy stats (`notice: None`) resume.
        let mut degraded = healthy_stats.clone();
        degraded.status = SessionLinkStatus::Degraded;
        degraded.needs_keyframe = true;
        degraded.notice = Some("Video decode error: bitstream reset".into());
        host.on_stats(degraded);
        assert_eq!(
            host.active_disconnect_reason().as_deref(),
            Some("Video decode error: bitstream reset")
        );
        host.on_stats(healthy_stats);
        assert_eq!(host.active_disconnect_reason(), None);

        // (b) Push error -> successful frame -> disconnect has no stale push error.
        let (nv12_bad, _) = generate_test_card_with_format(320, 240, 1, PixelFormat::Nv12);
        let invalid_frame = VideoFrame {
            frame_id: 1,
            width: 0,
            height: 0,
            pixel_format: PixelFormat::Nv12,
            matrix: ColorMatrix::Bt709Full,
            is_keyframe: true,
            capture_ts_us: 0,
            decode_done_us: 0,
            backing: FrameBacking::CpuNv12(nv12_bad),
        };
        assert!(!host.on_video_frame(&invalid_frame, false).presented);
        assert!(host.active_disconnect_reason().is_some());

        let (nv12_good, _) = generate_test_card_with_format(320, 240, 2, PixelFormat::Nv12);
        let valid_frame = VideoFrame {
            frame_id: 2,
            width: 320,
            height: 240,
            pixel_format: PixelFormat::Nv12,
            matrix: ColorMatrix::Bt709Full,
            is_keyframe: true,
            capture_ts_us: 0,
            decode_done_us: 0,
            backing: FrameBacking::CpuNv12(nv12_good),
        };
        assert!(host.on_video_frame(&valid_frame, false).presented);
        assert_eq!(host.active_disconnect_reason(), None);
        let mut st_recovered = ViewerState::scene_viewer_live();
        disconnect_update(scope.clone(), addr, host.active_disconnect_reason(), None)(
            &mut st_recovered,
        );
        let recovered_notice = st_recovered
            .notice
            .as_deref()
            .expect("generic disconnect notice after recovery");
        assert!(
            !recovered_notice.contains("Frame presentation"),
            "recovered push error must not leak into disconnect reason: {recovered_notice}"
        );

        // (c) Genuine setup/session error -> disconnect preserves the error.
        host.on_notice("Pinned screen viewer setup failed: connection refused".into());
        assert_eq!(
            host.active_disconnect_reason().as_deref(),
            Some("Pinned screen viewer setup failed: connection refused")
        );
        let mut st_err = ViewerState::scene_viewer_live();
        disconnect_update(scope, addr, host.active_disconnect_reason(), None)(&mut st_err);
        let err_notice = st_err.notice.as_deref().expect("error disconnect notice");
        assert!(
            err_notice.contains("Pinned screen viewer setup failed: connection refused"),
            "{err_notice}"
        );
    }

    /// A production-shaped session: no harness, no `seat.sock` client, no signalling owner.
    fn standalone_session(name: &'static str) -> SessionHandle {
        let app = rune::App::new(rune::AppSpec::new(
            name,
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
        SessionHandle::new(
            host,
            None,
            None,
            handle,
            Arc::new(AtomicBool::new(false)),
            None,
        )
    }

    fn live_stats() -> SessionStats {
        SessionStats {
            status: SessionLinkStatus::Live,
            ..waiting_stats()
        }
    }

    fn lost_session_request() -> ReconnectRequest {
        ReconnectRequest {
            request_seq: 1,
            peer_label: Some("maybe".into()),
            peer_addr: "192.168.0.65:24940".parse().ok(),
            reason: Some("QUIC transport idle timeout".into()),
        }
    }

    #[test]
    fn disconnect_update_keeps_peer_addr_and_fallback_reason_and_clears_cursor_and_input() {
        use crate::state::{LOCAL_CURSOR_AUTHORITY_US, WireInput};
        use rune::PhysicalKeyCode;

        let listen: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        let peer: SocketAddr = "192.168.0.65:51820".parse().expect("addr");
        let mut st = ViewerState::scene_viewer_live();
        st.video_peer_addr = Some(peer);
        st.apply_local_pointer(0.70, 0.30, 1_000_000);
        assert_eq!(
            st.cursor.local_override_until_us,
            1_000_000 + LOCAL_CURSOR_AUTHORITY_US
        );
        assert!(st.forward_key(0x04, true));
        assert!(st.forward_button(true));
        st.consume_key(PhysicalKeyCode::KeyI);
        st.wire_log.clear();

        // The peer goes away with no error on record: the plain fact is the reason.
        disconnect_update(ViewerScope::shared(), listen, None, None)(&mut st);
        assert_eq!(st.status, ConnectionStatus::Disconnected);
        assert_eq!(
            st.reconnect.reason.as_deref(),
            Some("Screen peer disconnected (127.0.0.1:24940)")
        );
        assert_eq!(
            st.reconnect.last_peer_label.as_deref(),
            Some("maybe (192.168.0.65)"),
            "with no seat viewer summary the connected peer label is kept"
        );
        assert_eq!(st.reconnect.last_peer_addr, Some(peer));
        assert!(st.reconnect.can_manual_reconnect);

        // Held input is released on the host once, and forgotten here.
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert!(!st.remote_held.any());
        assert!(st.consumed_keys.is_empty());
        // The cursor overlay is gone, and no local override is left armed.
        assert!(!st.cursor.visible);
        assert!(st.cursor.glyph().is_none());
        assert_eq!(st.cursor.local_override_until_us, 0);
        assert!(!st.reconcile_idle_cursor(u64::MAX));
        // The stream state is cleared.
        assert!(!st.video_peer_connected);
        assert_eq!(st.video_peer_addr, None);

        // Nothing more reaches the host until a session is back.
        assert!(!st.forward_key(0x05, true));
        assert!(!st.forward_button(true));
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);

        // The harness keeps ticking after its peer left. A tick is not a connection: the
        // card stays and nothing reaches the host.
        let _ = stats_update(
            ViewerScope::shared(),
            live_stats(),
            None,
            PushErrorSnapshot::default(),
        )(&mut st);
        assert_eq!(st.status, ConnectionStatus::Disconnected);
        assert!(st.shows_disconnect_card());
        assert!(!st.forward_key(0x05, true));

        // A peer that connects again ends the card.
        assert!(peer_connected_update(ViewerScope::shared(), peer)(&mut st));
        assert_eq!(st.status, ConnectionStatus::Live);
        assert_eq!(st.reconnect.reason, None);
        assert!(!st.shows_disconnect_card());
        assert_eq!(st.video_peer_addr, Some(peer));
    }

    #[test]
    fn telemetry_never_revives_a_session_whose_recovery_gave_up() {
        let current = Arc::new(AtomicU64::new(3));
        let scope = ViewerScope::viewer(Arc::clone(&current), 3);
        let peer: SocketAddr = "192.168.0.65:51820".parse().expect("addr");
        let mut st = ViewerState::scene_viewer_live();
        assert!(recovery_status_update(
            scope.clone(),
            RecoveryStatus::Disconnected {
                reason: "no path to the host after 3 attempts".into(),
            }
        )(&mut st));
        assert_eq!(st.status, ConnectionStatus::Disconnected);
        assert!(!st.video_peer_connected);
        st.wire_log.clear();

        // The viewer has not ended yet, and its ticks trail in. No peer connected: none of
        // them brings the session back.
        for link in [
            SessionLinkStatus::Live,
            SessionLinkStatus::IdleSkipping,
            SessionLinkStatus::Degraded,
        ] {
            let stats = SessionStats {
                status: link,
                ..waiting_stats()
            };
            let _ = stats_update(scope.clone(), stats, None, PushErrorSnapshot::default())(&mut st);
            assert_eq!(st.status, ConnectionStatus::Disconnected, "{link:?}");
            assert!(st.shows_disconnect_card(), "{link:?}");
            assert!(!st.input_gate_open(), "{link:?}");
            assert!(!st.video_peer_connected, "{link:?}");
            assert!(st.reconnect.can_manual_reconnect, "{link:?}");
            assert_eq!(
                st.reconnect.reason.as_deref(),
                Some("no path to the host after 3 attempts"),
                "{link:?}"
            );
            assert!(!st.forward_key(0x04, true), "{link:?}");
            assert!(!st.forward_button(true), "{link:?}");
        }
        assert!(st.wire_log.is_empty(), "{:?}", st.wire_log);

        // A peer that connects is a connection: the card goes and input flows again.
        assert!(peer_connected_update(scope, peer)(&mut st));
        assert_eq!(st.status, ConnectionStatus::Live);
        assert!(st.video_peer_connected);
        assert!(!st.shows_disconnect_card());
        assert!(st.input_gate_open());
        assert!(st.forward_key(0x04, true));
    }

    #[test]
    fn late_disconnect_of_a_dismissed_or_stopped_session_brings_back_no_card_and_no_notice() {
        use crate::state::{SeatViewerSummary, WireInput};

        let listen: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        let peer: SocketAddr = "192.168.0.65:51820".parse().expect("addr");
        let current = Arc::new(AtomicU64::new(7));
        let scope = ViewerScope::viewer(Arc::clone(&current), 7);
        let gave_up = || RecoveryStatus::Disconnected {
            reason: "no path to the host after 3 attempts".into(),
        };
        // A viewer whose recovery gave up. It shows the card before it has ended.
        let lost = |scope: &ViewerScope| {
            let mut st = ViewerState::scene_viewer_live();
            st.seat_viewer = Some(SeatViewerSummary {
                session_id: "scr-dismissed".into(),
                host_label: "maybe".into(),
                interactive: true,
            });
            assert!(recovery_status_update(scope.clone(), gave_up())(&mut st));
            assert!(st.shows_disconnect_card());
            st.wire_log.clear();
            st
        };

        type StateAction = fn(&mut ViewerState);
        let put_aside: [(&str, StateAction); 3] = [
            ("Dismiss", ViewerState::dismiss_disconnect),
            ("Stop Session", ViewerState::stop_seat_session),
            ("Stop Screen Share", ViewerState::stop_seat_screen_session),
        ];
        for (what, put_aside) in put_aside {
            let mut st = lost(&scope);
            put_aside(&mut st);
            assert_eq!(st.status, ConnectionStatus::Waiting, "{what}");
            assert!(st.reconnect.is_dismissed(), "{what}");
            let notice_before = st.notice.clone();

            // The retiring viewer delivers its terminal disconnect, on the scope that still
            // matches.
            disconnect_update(
                scope.clone(),
                listen,
                Some("QUIC transport idle timeout".into()),
                Some(NativeSurface::new()),
            )(&mut st);
            assert_eq!(st.status, ConnectionStatus::Waiting, "{what}");
            assert!(!st.shows_disconnect_card(), "{what}");
            assert_eq!(st.notice, notice_before, "{what}: no disconnect notice");
            assert_eq!(st.reconnect.reason, None, "{what}");
            assert!(!st.reconnect.can_manual_reconnect, "{what}");
            // The viewer is cleaned up all the same.
            assert!(st.seat_viewer.is_none(), "{what}");
            assert!(!st.video_peer_connected, "{what}");
            assert_eq!(st.wire_log, [WireInput::ReleaseAll], "{what}");

            // Nothing else the old session still delivers brings it back either.
            assert!(
                !recovery_status_update(scope.clone(), gave_up())(&mut st),
                "{what}"
            );
            assert!(
                !recovery_status_update(
                    scope.clone(),
                    RecoveryStatus::Reconnecting {
                        attempt: 1,
                        max_attempts: 3,
                        next_retry_ms: None,
                        reason: Some("late".into()),
                    }
                )(&mut st),
                "{what}"
            );
            let _ = stats_update(
                scope.clone(),
                live_stats(),
                None,
                PushErrorSnapshot::default(),
            )(&mut st);
            assert_eq!(st.status, ConnectionStatus::Waiting, "{what}");
            assert!(!st.shows_disconnect_card(), "{what}");
            assert_eq!(st.notice, notice_before, "{what}");
        }

        // A brand-new viewer is reported as usual: its start ends the dismissal.
        let mut st = lost(&scope);
        st.dismiss_disconnect();
        current.store(8, Ordering::Release);
        let next = ViewerScope::viewer(Arc::clone(&current), 8);
        st.note_viewer_started();
        assert!(!st.reconnect.is_dismissed());
        assert!(peer_connected_update(next.clone(), peer)(&mut st));
        assert_eq!(st.status, ConnectionStatus::Live);
        disconnect_update(
            next,
            listen,
            Some("QUIC transport idle timeout".into()),
            None,
        )(&mut st);
        assert_eq!(st.status, ConnectionStatus::Disconnected);
        assert!(st.shows_disconnect_card());
        assert!(
            st.notice
                .as_deref()
                .is_some_and(|n| n.contains("QUIC transport idle timeout")),
            "{:?}",
            st.notice
        );

        // So is a harness peer that dials in again after a dismissal: connecting ends it.
        let mut st = ViewerState::scene_viewer_live();
        disconnect_update(ViewerScope::shared(), listen, None, None)(&mut st);
        st.dismiss_disconnect();
        assert!(st.reconnect.is_dismissed());
        assert!(peer_connected_update(ViewerScope::shared(), peer)(&mut st));
        assert!(!st.reconnect.is_dismissed());
        disconnect_update(ViewerScope::shared(), listen, None, None)(&mut st);
        assert_eq!(st.status, ConnectionStatus::Disconnected);
        assert!(st.shows_disconnect_card());
        assert!(st.notice.is_some());
    }

    #[test]
    fn fresh_connection_clears_the_disconnect_notice_and_keeps_any_other_notice() {
        let listen: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        let peer: SocketAddr = "192.168.0.65:51820".parse().expect("addr");
        let scope = ViewerScope::shared();

        // The peer goes away: the notice says so.
        let mut st = ViewerState::scene_viewer_live();
        disconnect_update(
            scope.clone(),
            listen,
            Some("QUIC transport idle timeout".into()),
            None,
        )(&mut st);
        let shown = st.notice.clone().expect("disconnect notice");
        assert!(shown.contains("disconnected"), "{shown}");
        // It connects again: the notice goes with the card.
        assert!(peer_connected_update(scope.clone(), peer)(&mut st));
        assert_eq!(st.status, ConnectionStatus::Live);
        assert_eq!(st.notice, None, "the stale disconnect notice is cleared");

        // Something else was said after the disconnect. That notice is not the disconnect
        // notice, so it stays.
        disconnect_update(scope.clone(), listen, None, None)(&mut st);
        assert!(st.notice.is_some());
        st.notice = Some("Flight-recorder bundle written to /tmp/bundle.json".into());
        assert!(peer_connected_update(scope.clone(), peer)(&mut st));
        assert_eq!(
            st.notice.as_deref(),
            Some("Flight-recorder bundle written to /tmp/bundle.json")
        );

        // A notice with no disconnect before it stays too.
        let mut st = ViewerState::scene_viewer_live();
        st.notice = Some("Host sharing stopped".into());
        assert!(peer_connected_update(scope.clone(), peer)(&mut st));
        assert_eq!(st.notice.as_deref(), Some("Host sharing stopped"));

        // A disconnect notice that was extended (a lease cleanup warning) is still the
        // disconnect notice.
        disconnect_update(scope.clone(), listen, None, None)(&mut st);
        let extended = format!(
            "{} (agent lease cleanup failed: timeout)",
            st.notice.as_deref().expect("disconnect notice")
        );
        st.show_disconnect_notice(extended);
        assert!(peer_connected_update(scope, peer)(&mut st));
        assert_eq!(st.notice, None);
    }

    #[test]
    fn entering_reconnecting_clears_the_cursor_so_a_fresh_remote_position_wins() {
        use crate::state::LOCAL_CURSOR_AUTHORITY_US;

        let scope = ViewerScope::shared();
        let remote = |seq: u32, norm_x: f32, norm_y: f32| CursorUpdate {
            visible: true,
            norm_x,
            norm_y,
            shape_id: 1,
            seq,
            ..CursorUpdate::default()
        };
        let mut st = ViewerState::scene_viewer_live();
        let t0 = 6_000_000;
        // The remote cursor rests bottom left. The local pointer predicts it top right.
        let _ = st.apply_remote_cursor(remote(900, 0.20, 0.80), t0 - 1_000_000);
        st.apply_local_pointer(0.80, 0.20, t0);
        assert_eq!(
            st.cursor.local_override_until_us,
            t0 + LOCAL_CURSOR_AUTHORITY_US
        );
        assert!(st.cursor.glyph().is_some());

        // The path is lost. Nothing of the cursor survives it.
        assert!(recovery_status_update(
            scope.clone(),
            RecoveryStatus::Reconnecting {
                attempt: 1,
                max_attempts: 3,
                next_retry_ms: None,
                reason: Some("network path changed".into()),
            }
        )(&mut st));
        assert_eq!(st.status, ConnectionStatus::Reconnecting);
        assert_eq!(st.cursor.local_override_until_us, 0);
        assert!(st.cursor.glyph().is_none());
        assert!(!st.cursor.visible && !st.cursor.remote_visible);
        assert_eq!(st.cursor.seq, 0);
        assert_eq!(st.cursor_offset.get(), st.cursor_overlay_origin());
        // The deadline the pointer armed finds nothing left to hand back.
        assert!(!st.reconcile_idle_cursor(t0 + LOCAL_CURSOR_AUTHORITY_US));
        assert!(st.cursor.glyph().is_none());

        // The session is back inside the 150 ms window, and the host says where its cursor
        // is now. Its sequence started again, below the old one.
        let _ = st.apply_remote_cursor(remote(3, 0.35, 0.65), t0 + 60_000);
        assert!(recovery_status_update(scope, RecoveryStatus::Live)(&mut st));
        assert_eq!(st.status, ConnectionStatus::Live);
        assert!(st.cursor.visible);
        assert!(st.cursor.glyph().is_some());
        assert!(
            (st.cursor.norm_x - 0.35).abs() < 1e-6,
            "{}",
            st.cursor.norm_x
        );
        assert!(
            (st.cursor.norm_y - 0.65).abs() < 1e-6,
            "{}",
            st.cursor.norm_y
        );
        assert_eq!(st.cursor.seq, 3);
        assert_eq!(st.cursor_offset.get(), st.cursor_overlay_origin());
    }

    #[test]
    fn recovery_status_update_pauses_input_reports_attempts_and_is_generation_fenced() {
        use crate::state::WireInput;

        let current = Arc::new(AtomicU64::new(4));
        let scope = ViewerScope::viewer(Arc::clone(&current), 4);
        let reconnecting = |attempt: u32, reason: &str| RecoveryStatus::Reconnecting {
            attempt,
            max_attempts: 3,
            next_retry_ms: Some(500),
            reason: Some(reason.to_owned()),
        };
        let mut st = ViewerState::scene_viewer_live();
        assert!(st.forward_key(0x04, true));
        assert!(st.forward_button(true));
        st.wire_log.clear();

        // Recovery starts: held keys are released, and input is paused.
        assert!(recovery_status_update(
            scope.clone(),
            reconnecting(1, "network path changed")
        )(&mut st));
        assert_eq!(st.status, ConnectionStatus::Reconnecting);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert!(!st.remote_held.any());
        assert_eq!((st.reconnect.attempt, st.reconnect.max_attempts), (1, 3));
        assert_eq!(st.reconnect.next_retry_ms, Some(500));
        assert_eq!(st.reconnect.reason.as_deref(), Some("network path changed"));
        assert!(!st.reconnect.in_flight && !st.reconnect.can_manual_reconnect);
        assert!(
            !st.shows_disconnect_card(),
            "the stream is still attached: the canvas stays, under the banner"
        );
        assert!(!st.forward_key(0x05, true));
        assert!(!st.forward_button(true));
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);

        // The same report again changes nothing. The next attempt redraws, releases nothing.
        assert!(!recovery_status_update(
            scope.clone(),
            reconnecting(1, "network path changed")
        )(&mut st));
        assert!(recovery_status_update(
            scope.clone(),
            reconnecting(2, "network path changed")
        )(&mut st));
        assert_eq!(st.reconnect.attempt, 2);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);

        // A stats tick in between does not end the recovery.
        let _ = stats_update(
            scope.clone(),
            live_stats(),
            None,
            PushErrorSnapshot::default(),
        )(&mut st);
        assert_eq!(st.status, ConnectionStatus::Reconnecting);

        // Recovered: live again, nothing about the recovery is left, input flows.
        assert!(recovery_status_update(scope.clone(), RecoveryStatus::Live)(
            &mut st
        ));
        assert_eq!(st.status, ConnectionStatus::Live);
        assert_eq!((st.reconnect.attempt, st.reconnect.max_attempts), (0, 0));
        assert_eq!(st.reconnect.reason, None);
        assert!(st.forward_key(0x05, true));
        assert!(!recovery_status_update(scope.clone(), RecoveryStatus::Live)(&mut st));

        // Recovery gives up: held keys are released and the card offers a manual reconnect.
        st.wire_log.clear();
        assert!(recovery_status_update(
            scope.clone(),
            RecoveryStatus::Disconnected {
                reason: "no path to the host after 3 attempts".into(),
            }
        )(&mut st));
        assert_eq!(st.status, ConnectionStatus::Disconnected);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert!(!st.cursor.visible);
        assert!(st.reconnect.can_manual_reconnect);
        assert_eq!(
            st.reconnect.reason.as_deref(),
            Some("no path to the host after 3 attempts")
        );
        // A lost session is not revived by a late report. Only a new session is live again.
        assert!(!recovery_status_update(
            scope.clone(),
            reconnecting(3, "late")
        )(&mut st));
        assert!(!recovery_status_update(scope.clone(), RecoveryStatus::Live)(&mut st));
        assert_eq!(st.status, ConnectionStatus::Disconnected);

        // The disconnect that follows has no reason of its own: the recovery's reason stays.
        let listen: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        disconnect_update(scope.clone(), listen, None, None)(&mut st);
        assert_eq!(
            st.reconnect.reason.as_deref(),
            Some("no path to the host after 3 attempts")
        );

        // Reports queued by a viewer that was replaced never reach its replacement.
        let stale_reconnecting = recovery_status_update(scope.clone(), reconnecting(1, "stale"));
        let stale_lost = recovery_status_update(
            scope,
            RecoveryStatus::Disconnected {
                reason: "stale".into(),
            },
        );
        current.store(5, Ordering::Release);
        let mut replacement = ViewerState::scene_viewer_live();
        assert!(replacement.forward_key(0x04, true));
        replacement.wire_log.clear();
        assert!(!stale_reconnecting(&mut replacement));
        assert!(!stale_lost(&mut replacement));
        assert_eq!(replacement.status, ConnectionStatus::Live);
        assert!(replacement.wire_log.is_empty());
        assert!(replacement.remote_held.key_down(0x04));
        assert_eq!(replacement.reconnect.reason, None);
    }

    #[test]
    fn manual_reconnect_runs_the_signalling_owner_and_reports_its_failure() {
        use crate::state::ReconnectHandler;

        let request = lost_session_request();

        // The registered owner is the one that reconnects. It is called once, with the lost
        // session's description and nothing that could be replayed.
        let asked = Arc::new(Mutex::new(Vec::<ReconnectRequest>::new()));
        let asked_by_owner = Arc::clone(&asked);
        let owner: ReconnectHandler =
            Arc::new(move |request: &ReconnectRequest| -> Result<(), String> {
                asked_by_owner
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(request.clone());
                Ok(())
            });
        let outcome = run_manual_reconnect(&ReconnectRoute::Owner(owner), &request, || {
            panic!("the owner route does not fall back to a seat refresh")
        });
        assert_eq!(outcome, ReconnectOutcome::Started);
        assert_eq!(
            asked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_slice(),
            std::slice::from_ref(&request)
        );

        // The owner got fresh authority and starts the viewer itself. The result only ends
        // the request: it never claims the stream is live.
        let session = standalone_session("manual-reconnect-started-test");
        let listen: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        let lost = |session: &SessionHandle| {
            let mut st = ViewerState {
                session: Some(session.clone()),
                ..ViewerState::scene_viewer_live()
            };
            disconnect_update(
                ViewerScope::shared(),
                listen,
                Some("QUIC transport idle timeout".into()),
                None,
            )(&mut st);
            st.request_manual_reconnect();
            assert_eq!(st.status, ConnectionStatus::Reconnecting);
            assert!(st.reconnect.in_flight);
            assert!(
                st.notice.is_none(),
                "the stale disconnect banner is cleared"
            );
            st
        };
        let mut st = lost(&session);
        let seq = st.reconnect.request_seq();
        assert!(manual_reconnect_result_update(seq, outcome)(&mut st));
        assert_eq!(st.status, ConnectionStatus::Waiting);
        assert!(!st.reconnect.in_flight);
        assert!(!st.video_peer_connected);

        // An owner that is refused says why, and the viewer goes back to Disconnected.
        let refused: ReconnectHandler = Arc::new(|_: &ReconnectRequest| -> Result<(), String> {
            Err("agent denied PrepareScreenViewer".into())
        });
        let outcome = run_manual_reconnect(&ReconnectRoute::Owner(refused), &request, || {
            panic!("the owner route does not fall back to a seat refresh")
        });
        assert_eq!(
            outcome,
            ReconnectOutcome::Refused("Reconnect failed: agent denied PrepareScreenViewer".into())
        );
        let mut st = lost(&session);
        let seq = st.reconnect.request_seq();
        assert!(manual_reconnect_result_update(seq, outcome.clone())(
            &mut st
        ));
        assert_eq!(st.status, ConnectionStatus::Disconnected);
        assert!(!st.reconnect.in_flight && st.reconnect.can_manual_reconnect);
        assert_eq!(
            st.reconnect.reason.as_deref(),
            Some("Reconnect failed: agent denied PrepareScreenViewer")
        );
        assert!(!st.video_peer_connected);
        // The result of a request that is no longer in flight changes nothing.
        assert!(!manual_reconnect_result_update(seq, outcome)(&mut st));

        // A blank error still explains itself.
        let silent: ReconnectHandler =
            Arc::new(|_: &ReconnectRequest| -> Result<(), String> { Err("  ".into()) });
        let ReconnectOutcome::Refused(reason) =
            run_manual_reconnect(&ReconnectRoute::Owner(silent), &request, || {})
        else {
            panic!("an owner error is a refusal");
        };
        assert!(reason.contains("fresh authorization"), "{reason}");
    }

    #[test]
    fn standalone_manual_reconnect_refreshes_the_seat_and_fabricates_no_authority() {
        use std::sync::atomic::AtomicUsize;

        let request = lost_session_request();
        let refreshed = AtomicUsize::new(0);
        let outcome = run_manual_reconnect(&ReconnectRoute::Standalone, &request, || {
            refreshed.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(refreshed.load(Ordering::SeqCst), 1, "RefreshSeat runs once");
        assert_eq!(
            outcome,
            ReconnectOutcome::Refused(STANDALONE_RECONNECT_REASON.to_owned())
        );
        assert_eq!(
            STANDALONE_RECONNECT_REASON,
            "Reconnect requires fresh authorization from the signaling coordinator"
        );

        // Through the session: with no signalling owner and no harness the click attaches
        // nothing. No viewer starts from anything this app kept.
        let session = standalone_session("manual-reconnect-standalone-test");
        assert!(matches!(
            session.reconnect_route(),
            ReconnectRoute::Standalone
        ));
        let listen: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        let mut st = ViewerState {
            session: Some(session.clone()),
            ..ViewerState::scene_viewer_live()
        };
        disconnect_update(
            ViewerScope::shared(),
            listen,
            Some("QUIC transport idle timeout".into()),
            None,
        )(&mut st);
        st.request_manual_reconnect();
        assert!(st.reconnect.in_flight);
        assert!(session.active_pinned_viewer().is_none());

        let seq = st.reconnect.request_seq();
        assert!(manual_reconnect_result_update(seq, outcome)(&mut st));
        assert_eq!(st.status, ConnectionStatus::Disconnected);
        assert_eq!(
            st.reconnect.reason.as_deref(),
            Some(STANDALONE_RECONNECT_REASON)
        );
        assert!(!st.reconnect.in_flight && st.reconnect.can_manual_reconnect);
        assert!(!st.video_peer_connected);
        assert!(st.seat_viewer.is_none());
        assert!(session.active_pinned_viewer().is_none());
        let _ = session.teardown();
    }

    #[test]
    fn harness_manual_reconnect_never_restarts_outgoing_sharing_to_another_peer() {
        use crate::state::DispatchNote;

        // The CLI harness shares this screen to peer B, and views peer A, which dialled in.
        let peer_a: SocketAddr = "192.168.0.65:51820".parse().expect("addr");
        let peer_b: SocketAddr = "10.0.0.9:24940".parse().expect("addr");
        let listen: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        let session = standalone_session("manual-reconnect-harness-test")
            .with_reconnect_route(ReconnectRoute::Harness);
        assert!(matches!(session.reconnect_route(), ReconnectRoute::Harness));
        let mut st = ViewerState {
            session: Some(session.clone()),
            listen_addr: Some(listen.to_string()),
            host_target: Some(peer_b.to_string()),
            host_streaming: true,
            host_status: Some(format!("Sharing to {peer_b}")),
            ..ViewerState::scene_viewer_live()
        };
        assert!(peer_connected_update(ViewerScope::shared(), peer_a)(
            &mut st
        ));

        // The dispatcher log sees a `StartHost` when there is one.
        session.send(SessionCommand::StartHost {
            target: peer_b,
            source: st.host_source,
        });
        assert_eq!(session.dispatch_notes(), [DispatchNote::StartHost(peer_b)]);

        // Peer A goes away, and the user asks to reconnect.
        disconnect_update(ViewerScope::shared(), listen, None, None)(&mut st);
        assert_eq!(st.reconnect.last_peer_addr, Some(peer_a));
        st.request_manual_reconnect();
        assert!(st.reconnect.in_flight);

        // Nothing was dialled for it: no `StartHost` for B, or for anyone.
        assert_eq!(
            session.dispatch_notes(),
            [DispatchNote::StartHost(peer_b)],
            "a reconnect of the incoming peer must not start outgoing sharing"
        );

        // The command names the lost session and nothing else. This destructuring names
        // every field: a host target added to it would stop it compiling.
        let command = SessionCommand::ManualReconnect {
            request: lost_session_request(),
        };
        let SessionCommand::ManualReconnect { request } = command else {
            panic!("a manual reconnect command");
        };

        // The harness route has nothing to dial, and says what the user has to do.
        let outcome = run_manual_reconnect(&ReconnectRoute::Harness, &request, || {
            panic!("the harness route does not refresh the seat")
        });
        assert_eq!(
            outcome,
            ReconnectOutcome::Refused(HARNESS_RECONNECT_REASON.to_owned())
        );
        assert!(
            HARNESS_RECONNECT_REASON.contains("only listens")
                && HARNESS_RECONNECT_REASON.contains("on the peer again"),
            "{HARNESS_RECONNECT_REASON}"
        );

        // The card says so, and still offers a reconnect. Nothing claims to be connecting.
        let seq = st.reconnect.request_seq();
        assert!(manual_reconnect_result_update(seq, outcome)(&mut st));
        assert_eq!(st.status, ConnectionStatus::Disconnected);
        assert!(st.shows_disconnect_card());
        assert_eq!(
            st.reconnect.reason.as_deref(),
            Some(HARNESS_RECONNECT_REASON)
        );
        assert!(!st.reconnect.in_flight && st.reconnect.can_manual_reconnect);
        assert!(!st.video_peer_connected);

        // Outgoing sharing to B is as it was.
        assert_eq!(st.host_target.as_deref(), Some("10.0.0.9:24940"));
        assert!(st.host_streaming);
        assert_eq!(session.dispatch_notes(), [DispatchNote::StartHost(peer_b)]);
        let _ = session.teardown();
    }

    #[test]
    fn idle_cursor_update_snaps_the_current_viewer_and_ignores_a_replaced_one() {
        use crate::state::LOCAL_CURSOR_AUTHORITY_US;

        let current = Arc::new(AtomicU64::new(1));
        let scope = ViewerScope::viewer(Arc::clone(&current), 1);
        let mut st = ViewerState::scene_viewer_live();
        let t0 = 4_000_000;
        st.apply_local_pointer(0.80, 0.20, t0);
        let echo = CursorUpdate {
            visible: true,
            norm_x: 0.25,
            norm_y: 0.75,
            shape_id: 1,
            seq: 913,
            ..CursorUpdate::default()
        };
        assert!(!st.apply_remote_cursor(echo, t0 + 30_000));
        let predicted = st.cursor_offset.get();

        // The deadline comes due for the current viewer: the remote cursor at (0.25, 0.75) is
        // far from the local pointer at (0.80, 0.20), so the overlay snaps and host takeover
        // engages (rebuilding once to mount the remote overlay).
        let due = idle_cursor_update(scope.clone());
        assert!(due(&mut st, t0 + LOCAL_CURSOR_AUTHORITY_US));
        assert!(st.host_takeover.is_takeover());
        assert_ne!(st.cursor_offset.get(), predicted);
        assert!((st.cursor.norm_x - 0.25).abs() < 1e-6);
        assert_eq!(st.cursor.local_override_until_us, 0);

        // A deadline queued by a viewer that has been replaced moves nothing.
        let t1 = t0 + 1_000_000;
        st.apply_local_pointer(0.10, 0.90, t1);
        let held = st.cursor_offset.get();
        let stale = idle_cursor_update(scope);
        current.store(2, Ordering::Release);
        assert!(!stale(&mut st, t1 + LOCAL_CURSOR_AUTHORITY_US));
        assert_eq!(st.cursor_offset.get(), held);
        assert_eq!(
            st.cursor.local_override_until_us,
            t1 + LOCAL_CURSOR_AUTHORITY_US
        );
    }

    #[test]
    fn idle_cursor_worker_stops_on_viewer_replacement_and_on_stop() {
        let session = standalone_session("idle-cursor-worker-test");
        let now = plugged_in_media::now_monotonic_us;

        // Replaced viewer: its next deadline finds the scope stale and ends the worker.
        let current = Arc::new(AtomicU64::new(1));
        let replaced = Arc::new(IdleCursorSchedule::default());
        spawn_idle_cursor_worker(
            Arc::clone(&replaced),
            ViewerScope::viewer(Arc::clone(&current), 1),
            session.app.clone(),
        );
        current.store(2, Ordering::Release);
        replaced.arm(now() + 1_000);
        assert!(
            replaced.wait_exited(WAIT),
            "a replaced viewer's cursor worker must exit"
        );
        assert!(replaced.is_stopped());

        // Stopped viewer (disconnect, retire, exit): the idle worker wakes and exits.
        let stopped = Arc::new(IdleCursorSchedule::default());
        spawn_idle_cursor_worker(
            Arc::clone(&stopped),
            ViewerScope::shared(),
            session.app.clone(),
        );
        assert!(!stopped.wait_exited(Duration::from_millis(50)));
        stopped.stop();
        assert!(
            stopped.wait_exited(WAIT),
            "a stopped cursor worker must exit"
        );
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
                    max_fps: Some(120),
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

        #[test]
        fn commit_and_attach_negotiates_pifs_capabilities() {
            use plugged_in_protocol::PifsCapabilities;
            for (offer_caps, answer_caps, expected) in [
                (
                    Some(PifsCapabilities::eager_and_lazy()),
                    Some(PifsCapabilities::eager_and_lazy()),
                    PifsCapabilities::eager_and_lazy(),
                ),
                (
                    Some(PifsCapabilities::eager_and_lazy()),
                    Some(PifsCapabilities {
                        eager: true,
                        lazy_mount: false,
                    }),
                    PifsCapabilities {
                        eager: true,
                        lazy_mount: false,
                    },
                ),
                (None, None, PifsCapabilities::none()),
            ] {
                let fake = fake_client();
                let sid = "pifs-cap-test".to_owned();
                let mut prepared = prepare_seat_screen_viewer(
                    &fake,
                    sid,
                    "maybe".into(),
                    "display".into(),
                    true,
                    ScreenDialDirection::ViewerDialsHost,
                    LOOPBACK,
                    true,
                )
                .expect("prepare");
                prepared.offer.pifs_capabilities = offer_caps;
                let mut answer = fake
                    .accept_screen_offer(prepared.offer.clone())
                    .expect("host answer");
                answer.pifs_capabilities = answer_caps;
                let sink = Arc::new(CountingSink::default());
                let (_grant, handle) = commit_and_attach_seat_screen_viewer(
                    &fake,
                    prepared,
                    answer,
                    Arc::clone(&sink) as Arc<dyn ScreenShareHost>,
                    Some(Arc::new(TelemetryHub::in_memory())),
                )
                .expect("commit and attach");
                assert_eq!(handle.pifs_capabilities(), Some(expected));
                handle.shutdown();
                drop(handle);
            }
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
                None,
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

        #[test]
        fn abrupt_peer_disconnect_clears_viewer_stops_hud_ticker_releases_lease_off_thread_without_self_join()
         {
            with_session(|base_session| {
                let log = ExitLog::default();
                let (asked, was_asked) = mpsc::channel::<()>();
                let (let_go, hold) = mpsc::channel::<()>();
                let blocking_client = ExitSeatClient {
                    log: Arc::clone(&log),
                    hold: Some((asked, Mutex::new(hold))),
                };
                let session = base_session
                    .with_lease_stopper(crate::state::seat_client_lease_stopper(blocking_client));
                let agent = fake_client();
                let sid = "scr-abrupt-disconnect";
                let (prepared, answer) = prepare_and_answer(&agent, sid);
                session
                    .commit_viewer_with(&agent, prepared, answer)
                    .expect("viewer starts");

                // Keep only weak/latch handles outside `session.pinned_viewer` so `pinned_viewer`
                // is the sole strong owner of `ActiveViewer` when `on_peer_disconnected` fires on
                // the `plugged-in-pinned-viewer` OS thread. Dropping `ActiveViewer` inline on that
                // thread would self-join and panic/deadlock.
                let (weak_active, wan_hud, idle_cursor) = {
                    let active = session.pinned_viewer.load_full().expect("installed");
                    assert!(!active.is_wan_hud_stopped());
                    let idle_cursor = Arc::clone(active.idle_cursor());
                    assert!(!idle_cursor.is_stopped());
                    let weak = Arc::downgrade(&active);
                    let hud = active.wan_hud_stop();
                    // Shut down the viewer thread directly without retiring through SessionHandle,
                    // simulating an abrupt remote disconnect while this generation is still active.
                    active.handle.shutdown();
                    (weak, hud, idle_cursor)
                };

                // Off-thread lease stop fires for exactly this session without blocking the viewer
                // thread or HUD teardown.
                was_asked
                    .recv_timeout(WAIT)
                    .expect("abrupt disconnect must dispatch stop_screen_session off-thread");
                assert!(
                    wan_hud.wait_exited(WAIT),
                    "10 Hz WAN HUD ticker must stop and exit on abrupt disconnect"
                );
                assert!(wan_hud.is_stopped());
                assert!(
                    idle_cursor.wait_exited(WAIT),
                    "idle cursor worker must stop and exit on abrupt disconnect"
                );

                // Wait for the off-thread retirement worker to finish joining and drop the last
                // `Arc<ActiveViewer>` while `blocking_client` is STILL blocked.
                let started = Instant::now();
                while weak_active.upgrade().is_some() {
                    assert!(
                        started.elapsed() < WAIT,
                        "ActiveViewer was leaked or self-joined on abrupt disconnect"
                    );
                    std::thread::yield_now();
                }
                assert!(
                    session.active_pinned_viewer().is_none(),
                    "pinned_viewer slot must be cleared on abrupt disconnect"
                );
                assert_eq!(
                    noted(&log),
                    vec![format!("stop_screen_session(Some({sid:?}))")],
                    "lease stop must target exactly the disconnected session"
                );

                // Unblock the off-thread lease stop worker so it finishes cleanly.
                let _ = let_go.send(());
            });
        }

        #[test]
        fn stale_peer_disconnect_leaves_replacement_viewer_ticker_and_lease_untouched() {
            with_session(|base_session| {
                let log = ExitLog::default();
                let recording_client = ExitSeatClient {
                    log: Arc::clone(&log),
                    hold: None,
                };
                let session = base_session
                    .with_lease_stopper(crate::state::seat_client_lease_stopper(recording_client));
                let agent = fake_client();

                // Install viewer 1.
                let (prep1, ans1) = prepare_and_answer(&agent, "scr-stale-1");
                session
                    .commit_viewer_with(&agent, prep1, ans1)
                    .expect("viewer 1 starts");
                let (v1_weak, v1_hud) = {
                    let active1 = session
                        .pinned_viewer
                        .load_full()
                        .expect("viewer 1 installed");
                    (Arc::downgrade(&active1), active1.wan_hud_stop())
                };

                // Replace with viewer 2; viewer 1's exiting thread fires `on_peer_disconnected`
                // with stale generation 1 after viewer 2 (generation 2) is installed.
                let (prep2, ans2) = prepare_and_answer(&agent, "scr-active-2");
                session
                    .commit_viewer_with(&agent, prep2, ans2)
                    .expect("viewer 2 starts");

                // Wait for viewer 1 (and its HUD ticker) to finish exiting completely.
                assert!(
                    v1_hud.wait_exited(WAIT),
                    "replaced viewer 1 HUD ticker must exit"
                );
                let started = Instant::now();
                while v1_weak.upgrade().is_some() {
                    assert!(
                        started.elapsed() < WAIT,
                        "replaced viewer 1 must retire cleanly"
                    );
                    std::thread::yield_now();
                }

                // Viewer 2, its 10 Hz HUD ticker, and its agent lease must remain untouched.
                let active2 = session
                    .pinned_viewer
                    .load_full()
                    .expect("replacement viewer 2 must remain installed");
                assert_eq!(active2.generation(), 2);
                let v2_hud = active2.wan_hud_stop();
                let v2_idle_cursor = Arc::clone(active2.idle_cursor());
                assert!(!active2.is_wan_hud_stopped());
                assert!(!v2_hud.is_exited());
                assert!(!v2_idle_cursor.is_stopped());
                assert!(
                    noted(&log).is_empty(),
                    "stale disconnect must never stop the agent lease: {:?}",
                    noted(&log)
                );
                drop(active2);

                // Clean exit teardown stops viewer 2 and its HUD ticker.
                let _ = session.teardown().expect("first teardown");
                assert!(v2_hud.wait_exited(WAIT));
                assert!(
                    v2_idle_cursor.wait_exited(WAIT),
                    "exit teardown must stop the idle cursor worker"
                );
            });
        }

        #[test]
        fn exit_waits_for_in_flight_disconnect_cleanup_and_reports_timeout_when_stuck() {
            // Subcase 1: disconnect paused right after slot removal, before spawning its worker;
            // exit must wait until cleanup spawns and settles before returning `Done`.
            with_session(|base_session| {
                let log = ExitLog::default();
                let (asked, was_asked) = mpsc::channel::<()>();
                let (let_go, hold) = mpsc::channel::<()>();
                let (paused_tx, paused_rx) = mpsc::channel::<()>();
                let (resume_tx, resume_rx) = mpsc::channel::<()>();
                let paused_tx = Mutex::new(paused_tx);
                let resume_rx = Mutex::new(resume_rx);
                let blocking_client = ExitSeatClient {
                    log: Arc::clone(&log),
                    hold: Some((asked, Mutex::new(hold))),
                };
                let session = base_session
                    .with_lease_stopper(crate::state::seat_client_lease_stopper(blocking_client))
                    .with_before_disconnect_spawn_hook(move || {
                        let _ = paused_tx
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .send(());
                        let _ = resume_rx
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .recv();
                    });
                let agent = fake_client();
                let sid = "scr-disconnect-exit-wait";
                let (prepared, answer) = prepare_and_answer(&agent, sid);
                session
                    .commit_viewer_with(&agent, prepared, answer)
                    .expect("viewer starts");

                {
                    let active = session.pinned_viewer.load_full().expect("installed");
                    active.handle.shutdown();
                }
                paused_rx
                    .recv_timeout(WAIT)
                    .expect("disconnect paused immediately after slot removal");
                assert!(session.active_pinned_viewer().is_none());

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
                assert!(
                    outcome.recv_timeout(Duration::from_millis(150)).is_err(),
                    "exit must wait for disconnect cleanup that has not spawned yet"
                );

                // Resume disconnect so the lease-stop worker spawns and blocks on `hold`.
                resume_tx.send(()).expect("resume disconnect");
                was_asked
                    .recv_timeout(WAIT)
                    .expect("disconnect lease-stop worker started");
                assert!(
                    outcome.recv_timeout(Duration::from_millis(150)).is_err(),
                    "exit must still wait while disconnect lease-stop worker is running"
                );

                // Unblock the stopper: exit now finishes cleanly as `Done`.
                let_go.send(()).expect("unblock stopper");
                let outcome = outcome
                    .recv_timeout(WAIT)
                    .expect("exit returns")
                    .expect("first teardown");
                assert_eq!(outcome.seat_stop, ExitStep::Done);
                assert!(outcome.complete());
                assert_eq!(
                    noted(&log),
                    vec![format!("stop_screen_session(Some({sid:?}))")]
                );
                exiting.join().expect("exit thread");
            });

            // Subcase 2: disconnect lease-stop remains blocked past the exit budget -> `TimedOut`.
            with_session(|base_session| {
                let log = ExitLog::default();
                let (asked, was_asked) = mpsc::channel::<()>();
                let (let_go, hold) = mpsc::channel::<()>();
                let blocking_client = ExitSeatClient {
                    log: Arc::clone(&log),
                    hold: Some((asked, Mutex::new(hold))),
                };
                let session = base_session
                    .with_lease_stopper(crate::state::seat_client_lease_stopper(blocking_client));
                let agent = fake_client();
                let sid = "scr-disconnect-exit-timeout";
                let (prepared, answer) = prepare_and_answer(&agent, sid);
                session
                    .commit_viewer_with(&agent, prepared, answer)
                    .expect("viewer starts");

                {
                    let active = session.pinned_viewer.load_full().expect("installed");
                    active.handle.shutdown();
                }
                was_asked
                    .recv_timeout(WAIT)
                    .expect("disconnect lease-stop worker entered stopper");

                let outcome = session
                    .teardown_with_budget_for_test(Duration::from_millis(200))
                    .expect("first teardown");
                assert_eq!(outcome.seat_stop, ExitStep::TimedOut);
                assert!(!outcome.complete());
                let _ = let_go.send(());
            });
        }

        #[test]
        fn exit_reports_failed_when_disconnect_cleanup_spawn_fails() {
            with_session(|base_session| {
                let log = ExitLog::default();
                let recording_client = ExitSeatClient {
                    log: Arc::clone(&log),
                    hold: None,
                };
                let (paused_tx, paused_rx) = mpsc::channel::<()>();
                let (resume_tx, resume_rx) = mpsc::channel::<()>();
                let paused_tx = Mutex::new(paused_tx);
                let resume_rx = Mutex::new(resume_rx);
                let session = base_session
                    .with_lease_stopper(crate::state::seat_client_lease_stopper(recording_client))
                    .with_fail_disconnect_spawn(true)
                    .with_before_disconnect_spawn_hook(move || {
                        let _ = paused_tx
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .send(());
                        let _ = resume_rx
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .recv();
                    });
                let agent = fake_client();
                let (prepared, answer) = prepare_and_answer(&agent, "scr-disconnect-spawn-fail");
                session
                    .commit_viewer_with(&agent, prepared, answer)
                    .expect("viewer starts");

                {
                    let active = session.pinned_viewer.load_full().expect("installed");
                    active.handle.shutdown();
                }
                paused_rx
                    .recv_timeout(WAIT)
                    .expect("disconnect paused before spawn");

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
                assert!(
                    outcome.recv_timeout(Duration::from_millis(150)).is_err(),
                    "exit must wait for pending disconnect cleanup before spawn result settles"
                );

                resume_tx.send(()).expect("resume disconnect");
                let outcome = outcome
                    .recv_timeout(WAIT)
                    .expect("exit returns")
                    .expect("first teardown");
                assert_eq!(outcome.seat_stop, ExitStep::Failed);
                assert!(
                    noted(&log).is_empty(),
                    "failed spawn must not invoke stopper: {:?}",
                    noted(&log)
                );
                exiting.join().expect("exit thread");
            });
        }

        #[test]
        fn disconnect_during_viewer_installation_stops_lease_once_and_exit_accounts_for_it() {
            with_session(|base_session| {
                let agent = fake_client();
                let sid = "scr-disconnect-during-install";
                let (asked_tx, asked_rx) = mpsc::channel::<()>();
                let (let_go_tx, hold_rx) = mpsc::channel::<()>();
                let asked_tx = Mutex::new(asked_tx);
                let hold_rx = Mutex::new(hold_rx);
                let stopper_agent = agent.clone();
                let stopper: crate::state::ScreenLeaseStopper = Arc::new(move |session_id| {
                    let _ = asked_tx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .send(());
                    let _ = hold_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .recv();
                    let msg = stopper_agent
                        .stop_screen_session(Some(session_id))
                        .map_err(|err| err.to_string())?;
                    Ok((msg, None))
                });
                let asked_rx = Mutex::new(asked_rx);
                let session = base_session
                    .with_lease_stopper(stopper)
                    .with_before_install_hook(move |handle| {
                        // Trigger a real abrupt disconnect on the viewer thread BEFORE
                        // `install_pinned_viewer` runs, and wait for its off-thread lease stop
                        // to claim the single stop.
                        handle.shutdown();
                        asked_rx
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .recv_timeout(WAIT)
                            .expect("early disconnect must dispatch lease stop before install");
                    });

                let (prepared, answer) = prepare_and_answer(&agent, sid);
                session
                    .commit_viewer_with(&agent, prepared, answer)
                    .expect_err("install must be refused after early disconnect");
                assert!(session.active_pinned_viewer().is_none());

                // Exit begins while the single disconnect lease stop is still blocked in flight.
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
                assert!(
                    outcome.recv_timeout(Duration::from_millis(150)).is_err(),
                    "exit must account for the in-flight early-disconnect lease stop"
                );

                let_go_tx.send(()).expect("release single lease stop");
                let outcome = outcome
                    .recv_timeout(WAIT)
                    .expect("exit returns")
                    .expect("first teardown");
                assert_eq!(outcome.seat_stop, ExitStep::Done);
                assert!(outcome.complete());
                exiting.join().expect("exit thread");
                assert_eq!(
                    lease_stops(&agent),
                    vec![Some(sid.to_owned())],
                    "disconnect during installation must stop the lease exactly once"
                );
            });
        }

        #[test]
        fn manual_screen_stop_completion_does_not_clobber_successor_viewer() {
            use crate::state::SeatViewerSummary;

            with_session(|session| {
                let agent = fake_client();
                let (prep_a, ans_a) = prepare_and_answer(&agent, "scr-manual-a");
                session
                    .commit_viewer_with(&agent, prep_a, ans_a)
                    .expect("viewer A starts");

                // Retire viewer A and capture its retired generation scope before viewer B starts.
                let retired_scope_a = session.retire_pinned_viewer();
                assert!(retired_scope_a.is_current());

                // Before any successor starts, A's manual-stop completion applies normally.
                let mut stale_desc_a = descriptor_v(SEAT_PROTOCOL_VERSION);
                stale_desc_a.host_name = "stale-host-a".into();
                let mut st_no_successor = ViewerState::default();
                assert!(manual_screen_stop_update(
                    retired_scope_a.clone(),
                    Some(stale_desc_a.clone()),
                    "Stopped screen session scr-manual-a".into(),
                )(&mut st_no_successor));
                assert_eq!(
                    st_no_successor.notice.as_deref(),
                    Some("Stopped screen session scr-manual-a")
                );
                assert_eq!(
                    st_no_successor
                        .seat_descriptor
                        .as_ref()
                        .map(|d| d.host_name.as_str()),
                    Some("stale-host-a")
                );

                // Now viewer B starts while viewer A's manual-stop `seat.sock` call is still out.
                let (prep_b, ans_b) = prepare_and_answer(&agent, "scr-manual-b");
                session
                    .commit_viewer_with(&agent, prep_b, ans_b)
                    .expect("viewer B starts");
                let active_b_gen = session
                    .pinned_viewer
                    .load_full()
                    .expect("viewer B installed")
                    .generation();
                assert!(!retired_scope_a.is_current());

                // Set up ViewerState representing active viewer B with a tracked surface.
                let b_wakes = Arc::new(AtomicUsize::new(0));
                let b_surface = NativeSurface::new();
                {
                    let b_wakes = Arc::clone(&b_wakes);
                    b_surface.set_waker(Arc::new(move || {
                        b_wakes.fetch_add(1, Ordering::SeqCst);
                    }));
                }
                let mut desc_b = descriptor_v(SEAT_PROTOCOL_VERSION);
                desc_b.host_name = "host-b".into();
                let mut st_b = ViewerState::scene_viewer_live();
                st_b.surface = b_surface;
                st_b.seat_descriptor = Some(desc_b);
                st_b.seat_viewer = Some(SeatViewerSummary {
                    session_id: "scr-manual-b".into(),
                    host_label: "host-b".into(),
                    interactive: true,
                });
                st_b.notice = Some(
                    "Authorized interactive screen session with host-b (VO + VI pinned).".into(),
                );

                // Deliver delayed SUCCESS response for A -> must not touch B's state.
                assert!(!manual_screen_stop_update(
                    retired_scope_a.clone(),
                    Some(stale_desc_a),
                    "Stopped screen session scr-manual-a".into(),
                )(&mut st_b));

                // Deliver delayed FAILURE response for A -> must not touch B's state.
                assert!(!manual_screen_stop_update(
                    retired_scope_a,
                    None,
                    "Could not stop screen-sharing session: agent timeout".into(),
                )(&mut st_b));

                assert_eq!(
                    st_b.notice.as_deref(),
                    Some("Authorized interactive screen session with host-b (VO + VI pinned).")
                );
                assert_eq!(
                    st_b.seat_descriptor.as_ref().map(|d| d.host_name.as_str()),
                    Some("host-b")
                );
                assert_eq!(
                    st_b.seat_viewer.as_ref().map(|v| v.session_id.as_str()),
                    Some("scr-manual-b")
                );
                assert_eq!(
                    b_wakes.load(Ordering::SeqCst),
                    0,
                    "stale stop must not clear viewer B's surface"
                );
                st_b.surface.clear();
                assert!(
                    b_wakes.load(Ordering::SeqCst) >= 1,
                    "viewer B's surface must still be bound in ViewerState"
                );
                assert_eq!(
                    session.pinned_viewer.load_full().map(|v| v.generation()),
                    Some(active_b_gen),
                    "viewer B must remain installed"
                );

                let _ = session.teardown().expect("first teardown");
            });
        }

        #[test]
        fn release_for_a_replaced_viewer_never_reaches_its_replacement() {
            use crate::state::{DispatchNote, WireInput};

            with_session(|session| {
                let agent = fake_client();
                let (prep1, ans1) = prepare_and_answer(&agent, "scr-release-1");
                session
                    .commit_viewer_with(&agent, prep1, ans1)
                    .expect("viewer 1 starts");
                let scope1 = session
                    .pinned_viewer
                    .load_full()
                    .expect("viewer 1 installed")
                    .scope();
                assert_eq!(scope1.generation(), Some(1));
                let mut st = ViewerState {
                    session: Some(session.clone()),
                    ..ViewerState::scene_viewer_live()
                };

                // A queued update of viewer 1 runs and finds its scope current...
                assert!(scope1.is_current());

                // ...and viewer 2 is installed before that update dispatches its release.
                let (prep2, ans2) = prepare_and_answer(&agent, "scr-release-2");
                session
                    .commit_viewer_with(&agent, prep2, ans2)
                    .expect("viewer 2 starts");
                let scope2 = session
                    .pinned_viewer
                    .load_full()
                    .expect("viewer 2 installed")
                    .scope();
                assert_eq!(scope2.generation(), Some(2));
                assert!(session.dispatch_notes().is_empty());

                // The release is addressed to viewer 1. Viewer 2 receives no `ReleaseAll`.
                st.release_all_for_scope(&scope1);
                assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
                assert!(
                    session.dispatch_notes().is_empty(),
                    "viewer 2 received a ReleaseAll meant for viewer 1: {:?}",
                    session.dispatch_notes()
                );
                assert!(!session.release_all_for_generation(scope1.generation()));
                // The shared harness scope reaches no pinned viewer either.
                assert!(!session.release_all_for_generation(None));
                assert!(session.dispatch_notes().is_empty());

                // Viewer 2's own updates release on viewer 2, and so does a focus loss.
                st.release_all_for_scope(&scope2);
                assert_eq!(session.dispatch_notes(), [DispatchNote::ReleasedViewer(2)]);
                st.on_keyboard_lost();
                assert_eq!(
                    session.dispatch_notes(),
                    [
                        DispatchNote::ReleasedViewer(2),
                        DispatchNote::ReleasedViewer(2)
                    ]
                );

                let _ = session.teardown().expect("first teardown");
            });
        }

        #[test]
        fn quality_preset_forwards_to_pinned_viewer_and_reapplies_on_reconnect() {
            use plugged_in_protocol::QualityPreset;

            with_session(|session| {
                let agent = fake_client();
                let (prep1, ans1) = prepare_and_answer(&agent, "scr-qp-1");
                session
                    .commit_viewer_with(&agent, prep1, ans1)
                    .expect("viewer 1 starts");
                let v1 = session
                    .pinned_viewer
                    .load_full()
                    .expect("viewer 1 installed");
                assert_eq!(v1.handle.quality_preset(), QualityPreset::Auto);

                session.send(SessionCommand::SetQualityPreset(QualityPreset::CrispText));
                assert_eq!(v1.handle.quality_preset(), QualityPreset::CrispText);

                // Genuine manual reconnect inherits the active session's chosen preset on both
                // the pinned engine and the UI state (even though `note_viewer_started` reset UI
                // state to Auto while starting the replacement viewer).
                let mut ui_state = ViewerState {
                    session: Some(session.clone()),
                    ..ViewerState::default()
                };
                ui_state.set_quality_preset(QualityPreset::CrispText);
                ui_state.note_viewer_started();
                assert_eq!(ui_state.quality_preset(), QualityPreset::Auto);

                let req = lost_session_request();
                let _window = session.open_reconnect_window(req.request_seq);
                let (prep2, ans2) = prepare_and_answer(&agent, "scr-qp-2");
                session
                    .commit_reconnect_viewer_with(&agent, &req, prep2, ans2)
                    .expect("reconnected viewer 2 starts");
                let v2 = session
                    .pinned_viewer
                    .load_full()
                    .expect("viewer 2 installed");
                assert_eq!(
                    v2.handle.quality_preset(),
                    QualityPreset::CrispText,
                    "reconnected viewer inherits the user's selected quality preset"
                );
                let reconnect_preset = QualityPreset::from_u8(
                    session
                        .quality_preset
                        .load(std::sync::atomic::Ordering::Acquire),
                );
                ui_state.apply_pinned_viewer_installed(
                    crate::state::SeatViewerSummary {
                        session_id: "scr-qp-2".into(),
                        host_label: "maybe".into(),
                        interactive: true,
                    },
                    reconnect_preset,
                );
                assert_eq!(
                    ui_state.quality_preset(),
                    QualityPreset::CrispText,
                    "UI restores displayed quality preset after reconnect"
                );

                // Next click advances CrispText -> LowLatencyMotion (not repeating CrispText).
                ui_state.cycle_quality_preset();
                assert_eq!(ui_state.quality_preset(), QualityPreset::LowLatencyMotion);
                assert_eq!(v2.handle.quality_preset(), QualityPreset::LowLatencyMotion);

                // Starting a fresh separate session resets both engine and UI preset back to Auto.
                ui_state.note_viewer_started();
                let (prep3, ans3) = prepare_and_answer(&agent, "scr-qp-3");
                session
                    .commit_viewer_with(&agent, prep3, ans3)
                    .expect("fresh viewer 3 starts");
                let v3 = session
                    .pinned_viewer
                    .load_full()
                    .expect("viewer 3 installed");
                assert_eq!(
                    v3.handle.quality_preset(),
                    QualityPreset::Auto,
                    "fresh separate session resets quality preset to Auto"
                );
                let fresh_preset = QualityPreset::from_u8(
                    session
                        .quality_preset
                        .load(std::sync::atomic::Ordering::Acquire),
                );
                assert_eq!(fresh_preset, QualityPreset::Auto);
                ui_state.apply_pinned_viewer_installed(
                    crate::state::SeatViewerSummary {
                        session_id: "scr-qp-3".into(),
                        host_label: "maybe".into(),
                        interactive: true,
                    },
                    fresh_preset,
                );
                assert_eq!(ui_state.quality_preset(), QualityPreset::Auto);

                let _ = session.teardown().expect("first teardown");
            });
        }

        #[test]
        fn dismissed_reconnect_owner_cannot_replace_the_viewer_that_overtook_it() {
            use crate::state::{OBSOLETE_RECONNECT_REASON, ReconnectHandler};

            with_session(|base_session| {
                let agent = fake_client();
                let session = base_session
                    .with_lease_stopper(crate::state::seat_client_lease_stopper(agent.clone()));

                // The signalling owner gets a fresh grant for the lost session at once, and
                // is then slow to present it.
                let (asked, was_asked) = mpsc::channel::<ReconnectRequest>();
                let (resume, resumed) = mpsc::channel::<()>();
                let (attached, attach_result) = mpsc::channel::<Result<(), String>>();
                let owner: ReconnectHandler = {
                    let session = session.clone();
                    let agent = agent.clone();
                    let asked = Mutex::new(asked);
                    let resumed = Mutex::new(resumed);
                    let attached = Mutex::new(attached);
                    let grants = AtomicUsize::new(0);
                    Arc::new(move |request: &ReconnectRequest| -> Result<(), String> {
                        let n = grants.fetch_add(1, Ordering::SeqCst) + 1;
                        let (prepared, answer) =
                            prepare_and_answer(&agent, &format!("scr-reconnect-{n}"));
                        let grant =
                            commit_seat_screen_viewer_grant(&agent, &prepared.session_id, answer)?;
                        let _ = asked
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .send(request.clone());
                        let _ = resumed
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .recv();
                        let result = session.attach_pinned_viewer_for_reconnect(
                            request,
                            grant,
                            prepared.transport,
                        );
                        let _ = attached
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .send(result.clone());
                        result
                    })
                };
                session.set_reconnect_handler(owner);

                // A session is lost and the user asks to reconnect. The owner holds grant 1.
                let mut st = ViewerState {
                    session: Some(session.clone()),
                    ..ViewerState::scene_viewer_live()
                };
                st.note_disconnected(
                    "QUIC transport idle timeout".into(),
                    Some("maybe".into()),
                    None,
                );
                st.request_manual_reconnect();
                assert!(st.reconnect.in_flight);
                let request = was_asked.recv_timeout(WAIT).expect("the owner is asked");
                assert_eq!(request.request_seq, st.reconnect.request_seq());

                // The user gives up on the request while the owner still works on it.
                st.dismiss_disconnect();
                assert!(!st.reconnect.in_flight);

                // Another viewer, B, is authorized and installed.
                let (prep_b, ans_b) = prepare_and_answer(&agent, "scr-viewer-b");
                session
                    .commit_viewer_with(&agent, prep_b, ans_b)
                    .expect("viewer B starts");
                let (b_generation, b_hud) = {
                    let viewer_b = session
                        .pinned_viewer
                        .load_full()
                        .expect("viewer B installed");
                    (viewer_b.generation(), viewer_b.wan_hud_stop())
                };
                assert!(lease_stops(&agent).is_empty());

                // The owner goes on and presents its obsolete grant. It is refused.
                resume.send(()).expect("resume the owner");
                let refused = attach_result
                    .recv_timeout(WAIT)
                    .expect("the owner presents its grant")
                    .expect_err("an obsolete reconnect attaches nothing");
                assert_eq!(refused, OBSOLETE_RECONNECT_REASON);

                // Viewer B is still installed and still running.
                {
                    let viewer_b = session
                        .pinned_viewer
                        .load_full()
                        .expect("viewer B remains installed");
                    assert_eq!(viewer_b.generation(), b_generation);
                    assert!(!viewer_b.is_wan_hud_stopped());
                    assert!(!viewer_b.has_stopped());
                }
                assert!(!b_hud.is_exited());
                // The lease of the obsolete grant was given back, and only that one.
                assert_eq!(
                    lease_stops(&agent),
                    [Some("scr-reconnect-1".to_owned())],
                    "the obsolete grant is relinquished and viewer B keeps its lease"
                );

                // A request that is still the one in flight does attach its viewer.
                st.note_disconnected("viewer B went away".into(), Some("maybe".into()), None);
                st.request_manual_reconnect();
                was_asked
                    .recv_timeout(WAIT)
                    .expect("the owner is asked again");
                resume.send(()).expect("resume the owner");
                attach_result
                    .recv_timeout(WAIT)
                    .expect("the owner presents its grant")
                    .expect("the request in flight attaches its viewer");
                let reconnected = session
                    .pinned_viewer
                    .load_full()
                    .expect("the reconnected viewer is installed")
                    .generation();
                assert!(reconnected > b_generation);

                // The handler holds a clone of the session: let go of it.
                session.set_reconnect_handler(Arc::new(
                    |_: &ReconnectRequest| -> Result<(), String> { Err("test is over".into()) },
                ));
                let _ = session.teardown().expect("first teardown");
            });
        }

        #[test]
        fn disconnect_humanizes_encoder_exit_and_hides_ephemeral_client_port() {
            assert_eq!(
                humanize_disconnect_reason("Host encoder thread exited"),
                "The remote screen share stopped unexpectedly."
            );
            assert_eq!(
                humanize_disconnect_reason("Socket failed (os error 104)"),
                "Socket failed"
            );

            let listen: SocketAddr = "127.0.0.1:24940".parse().expect("listen");
            let ephemeral: SocketAddr = "127.0.0.1:37006".parse().expect("ephemeral");
            let mut st = ViewerState::scene_viewer_live();
            st.video_peer_connected = true;
            st.video_peer_addr = Some(ephemeral);
            st.telemetry.peer_label = ephemeral.to_string();
            st.seat_viewer = None;
            st.listen_addr = Some(listen.to_string());

            disconnect_update(
                ViewerScope::shared(),
                listen,
                Some("Host encoder thread exited".into()),
                None,
            )(&mut st);

            assert_eq!(
                st.reconnect.last_peer_label.as_deref(),
                Some("127.0.0.1:24940")
            );
            assert_eq!(st.reconnect.last_peer_addr, Some(ephemeral));
            assert_eq!(
                st.reconnect.reason.as_deref(),
                Some("The remote screen share stopped unexpectedly.")
            );
        }
    }
}
