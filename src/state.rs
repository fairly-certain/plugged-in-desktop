//! Application state for the full daily-driver `plugged-in-desktop` Rune shell:
//! - Live Video Viewer with hardware cursor overlay & input-over-video forwarding
//! - Multi-Monitor Topology Canvas with seam selector & Virtual Display toggle
//! - Pure `seat.sock` client for the single-owner `plugged-in-agent` (never spawns competing
//!   in-process `CGEventTap` / `uinput` controllers)
//! - Progressive macOS TCC (`Plugged-In Agent.app`, macOS 27 `Device Control and Data Access`)
//!   & Linux Wayland Portal Permissions Onboarding
//! - Deterministic `--snap` headless scenes for every major view.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use arc_swap::{ArcSwapOption, Guard};
use plugged_in_desktop_surface::RuneVideoBridge;
use plugged_in_protocol::{
    ActiveSeatSession, CursorOwner, CursorShape, DisplayRect, DisplayTopology, Edge, FormFactor,
    InputEvent, PermissionEntry, PermissionKind, PermissionReport, PermissionStatus,
    SEAT_PROTOCOL_VERSION, ScreenDialDirection, ScreenPermission, ScreenShareAnswer,
    SeatDescriptor, SeatReadiness, SeatRole, ViewerSessionGrant, cursor_overlay_top_left_px,
};
use plugged_in_protocol::{CarrierTier, NetworkPath, StressDirective, StressPreset};
use plugged_in_seat_client::{UnixSeatClient, default_seat_socket_path};
pub(crate) use plugged_in_session::HostSourceMode;
use plugged_in_session::{
    CursorUpdate, PinnedViewerHandle, PinnedViewerTransport, ScreenShareHandle, ScreenShareHost,
    TelemetryHub, WaterfallSnapshot,
};
use rune::{AppHandle, ColorScheme, Live, NativeSurface, TextEdit};

use crate::link_hud::{FlightBundleSnapshot, LinkRoute, WaterfallHud};
use crate::receiver::{PreparedSeatScreenViewer, RuneScreenShareHost};
use plugged_in_desktop_surface::geometry::fit_rect;

/// Top-level workspace tab in `plugged-in-desktop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShellTab {
    Viewer,
    Topology,
    Peers,
    Onboarding,
}

impl ShellTab {
    pub(crate) const ALL: &[Self] = &[Self::Viewer, Self::Topology, Self::Peers, Self::Onboarding];

    #[must_use]
    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::Viewer => "tab-viewer",
            Self::Topology => "tab-topology",
            Self::Peers => "tab-peers",
            Self::Onboarding => "tab-onboarding",
        }
    }

    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Viewer => "Viewer",
            Self::Topology => "Topology",
            Self::Peers => "Peers & Link",
            Self::Onboarding => "Permissions",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionStatus {
    Waiting,
    Live,
    IdleSkipping,
    Degraded,
}

impl ConnectionStatus {
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Waiting => "WAITING FOR PEER",
            Self::Live => "LIVE HARDWARE STREAM",
            Self::IdleSkipping => "IDLE 0.00 MBPS",
            Self::Degraded => "FEC RECOVERY ACTIVE",
        }
    }
}

/// Duration (microseconds) that active local pointer movement holds position authority over
/// incoming remote `PICR` echoes so stale network round-trip cursor updates never tug-of-war
/// against the local cursor.
pub(crate) const LOCAL_CURSOR_AUTHORITY_US: u64 = 150_000;

/// Quantization grid for normalized cursor coordinates (`1 / 4096` ≈ `< 0.5 px` at 2K, `< 1 px`
/// at 4K) used to suppress redundant Rune UI relayouts on sub-pixel noise.
const CURSOR_QUANT_STEPS: f32 = 4096.0;

/// Hardware cursor overlay state updated by 120 Hz `PICR` datagrams and immediate
/// local pointer prediction, with clean single-writer authority arbitration.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CursorOverlayState {
    pub(crate) visible: bool,
    pub(crate) norm_x: f32,
    pub(crate) norm_y: f32,
    pub(crate) shape_id: u32,
    pub(crate) shape: CursorShape,
    pub(crate) hotspot_x: f32,
    pub(crate) hotspot_y: f32,
    pub(crate) scale: f32,
    pub(crate) owner: CursorOwner,
    pub(crate) seq: u32,
    /// Monotonic timestamp (us) until which local pointer movement owns cursor position.
    pub(crate) local_override_until_us: u64,
    /// Latest remote `PICR` cursor snapshot preserved while local authority is active.
    pub(crate) remote_visible: bool,
    pub(crate) remote_norm_x: f32,
    pub(crate) remote_norm_y: f32,
}

impl Default for CursorOverlayState {
    fn default() -> Self {
        Self {
            visible: false,
            norm_x: 0.5,
            norm_y: 0.5,
            shape_id: 1,
            shape: CursorShape::Arrow,
            hotspot_x: 0.0,
            hotspot_y: 0.0,
            scale: 1.0,
            owner: CursorOwner::PicrOverlay,
            seq: 0,
            local_override_until_us: 0,
            remote_visible: false,
            remote_norm_x: 0.5,
            remote_norm_y: 0.5,
        }
    }
}

impl CursorOverlayState {
    /// Hotspot (logical px) of the overlay glyph for `shape` when the remote sends none.
    #[must_use]
    pub(crate) fn fallback_hotspot(shape: CursorShape) -> (f32, f32) {
        match shape {
            CursorShape::IBeam => (2.0, 9.0),
            CursorShape::ResizeLeftRight => (9.0, 3.0),
            CursorShape::ResizeUpDown => (3.0, 9.0),
            CursorShape::Crosshair => (8.0, 8.0),
            CursorShape::PointingHand | CursorShape::OpenHand | CursorShape::ClosedHand => {
                (5.0, 2.0)
            }
            _ => (7.0, 7.0),
        }
    }

    /// The effective mounted glyph drawn by the view (`None` when hidden or suppressed).
    /// Position is not part of this key: it reaches the overlay through
    /// `ViewerState::cursor_offset`, so only visibility/owner/shape transitions while visible
    /// re-run the view.
    #[must_use]
    pub(crate) fn glyph(&self) -> Option<CursorShape> {
        (self.visible && self.owner.picr_renders_overlay() && self.shape != CursorShape::Hidden)
            .then_some(self.shape)
    }

    #[inline]
    #[must_use]
    pub(crate) fn quantize_norm(v: f32) -> i32 {
        (v.clamp(0.0, 1.0) * CURSOR_QUANT_STEPS).round() as i32
    }

    /// Record local pointer movement inside the viewer canvas. Grants local pointer temporary
    /// position authority (`LOCAL_CURSOR_AUTHORITY_US`) so stale incoming `PICR` echoes cannot
    /// overwrite the cursor backwards. Returns `true` if quantized display state changed.
    pub(crate) fn apply_local_pointer(&mut self, norm_x: f32, norm_y: f32, now_us: u64) -> bool {
        if !self.owner.picr_renders_overlay() {
            return false;
        }
        self.local_override_until_us = now_us.saturating_add(LOCAL_CURSOR_AUTHORITY_US);
        let changed = !self.visible
            || Self::quantize_norm(self.norm_x) != Self::quantize_norm(norm_x)
            || Self::quantize_norm(self.norm_y) != Self::quantize_norm(norm_y);
        self.visible = true;
        self.norm_x = norm_x;
        self.norm_y = norm_y;
        changed
    }

    /// Apply a remote `PICR` cursor update. Rejects out-of-order sequences, respects active local
    /// pointer authority for position (while still applying shape/hotspot/scale/owner changes
    /// immediately), enforces single-owner suppression when `EmbeddedInVideo`, and returns
    /// `true` ONLY when visible cursor state changed (quantized position, visibility or glyph).
    /// The app path is [`ViewerState::apply_remote_cursor`], which moves the overlay through a
    /// `Live` binding and rebuilds the view only for glyph changes.
    pub(crate) fn apply_remote(&mut self, cursor: CursorUpdate, now_us: u64) -> bool {
        if cursor.seq != 0 && self.seq != 0 && cursor.seq.wrapping_sub(self.seq) > (u32::MAX / 2) {
            return false;
        }

        let effective_visible = cursor.visible
            && cursor.owner.picr_renders_overlay()
            && cursor.shape != CursorShape::Hidden;

        self.seq = cursor.seq;
        self.remote_visible = effective_visible;
        self.remote_norm_x = cursor.norm_x;
        self.remote_norm_y = cursor.norm_y;

        let next_scale = if cursor.scale.is_finite() && cursor.scale > 0.0 {
            cursor.scale
        } else {
            1.0
        };
        let meta_changed = self.shape_id != cursor.shape_id
            || self.shape != cursor.shape
            || (self.hotspot_x - cursor.hotspot_x).abs() > 0.05
            || (self.hotspot_y - cursor.hotspot_y).abs() > 0.05
            || (self.scale - next_scale).abs() > 0.003
            || self.owner != cursor.owner;
        self.shape_id = cursor.shape_id;
        self.shape = cursor.shape;
        self.hotspot_x = cursor.hotspot_x;
        self.hotspot_y = cursor.hotspot_y;
        self.scale = next_scale;
        self.owner = cursor.owner;

        if !cursor.owner.picr_renders_overlay() {
            let was_vis = self.visible;
            self.visible = false;
            self.local_override_until_us = 0;
            return was_vis || meta_changed;
        }

        if now_us < self.local_override_until_us {
            return meta_changed;
        }

        let vis_changed = self.visible != effective_visible;
        let pos_changed = Self::quantize_norm(self.norm_x) != Self::quantize_norm(cursor.norm_x)
            || Self::quantize_norm(self.norm_y) != Self::quantize_norm(cursor.norm_y);
        self.visible = effective_visible;
        self.norm_x = cursor.norm_x;
        self.norm_y = cursor.norm_y;
        vis_changed || pos_changed || meta_changed
    }

    /// Reset cursor overlay cleanly when the remote peer disconnects.
    pub(crate) fn clear_on_disconnect(&mut self) {
        self.visible = false;
        self.remote_visible = false;
        self.local_override_until_us = 0;
        self.owner = CursorOwner::PicrOverlay;
        self.seq = 0;
    }
}

/// Idle peer label in production seat mode (no direct listener is bound).
pub(crate) const SEAT_MODE_PEER_LABEL: &str = "awaiting authorized seat viewer (seat.sock)";

#[derive(Debug, Clone)]
pub(crate) struct StreamTelemetry {
    pub(crate) peer_label: String,
    pub(crate) transport_label: String,
    pub(crate) route: LinkRoute,
    pub(crate) codec_label: String,
    pub(crate) gpu_label: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) has_stats: bool,
    pub(crate) fps: f64,
    pub(crate) bitrate_mbps: f64,
    pub(crate) abr_target_kbps: u32,
    pub(crate) rtt_ms: f64,
    pub(crate) decode_ms: f64,
    pub(crate) gpu_ms: f64,
    pub(crate) zero_copy: bool,
    pub(crate) used_nv12_renderer: bool,
    pub(crate) frames_rendered: u64,
    pub(crate) fec_recovered: u64,
    pub(crate) fec_group_size: usize,
    pub(crate) needs_keyframe: bool,
}

impl Default for StreamTelemetry {
    fn default() -> Self {
        Self {
            peer_label: SEAT_MODE_PEER_LABEL.into(),
            transport_label: "Unavailable".into(),
            route: LinkRoute::default(),
            codec_label: "HEVC HW".into(),
            gpu_label: "Rune NativeSurface + plugged-in-wgpu".into(),
            width: 1920,
            height: 1080,
            has_stats: false,
            fps: 0.0,
            bitrate_mbps: 0.0,
            abr_target_kbps: 20_000,
            rtt_ms: 0.0,
            decode_ms: 0.0,
            gpu_ms: 0.0,
            zero_copy: false,
            used_nv12_renderer: false,
            frames_rendered: 0,
            fec_recovered: 0,
            fec_group_size: 0,
            needs_keyframe: false,
        }
    }
}

/// Multi-monitor topology layout and Sidecar virtual display state.
#[derive(Debug, Clone)]
pub(crate) struct TopologyState {
    pub(crate) local_name: String,
    pub(crate) remote_name: String,
    pub(crate) local_topology: DisplayTopology,
    pub(crate) remote_topology: DisplayTopology,
    pub(crate) seam_edge: Edge,
    pub(crate) virtual_display_active: bool,
    pub(crate) virtual_display_supported: bool,
    pub(crate) remote_offset_px: [f32; 2],
}

impl Default for TopologyState {
    fn default() -> Self {
        Self {
            local_name: "Local Seat".into(),
            remote_name: "Remote Peer".into(),
            local_topology: DisplayTopology {
                generation: 1,
                displays: vec![DisplayRect {
                    x: 0,
                    y: 0,
                    width: 1728,
                    height: 1117,
                    scale_milli: 2000,
                }],
            },
            remote_topology: DisplayTopology {
                generation: 1,
                displays: vec![DisplayRect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                }],
            },
            seam_edge: Edge::Right,
            virtual_display_active: false,
            virtual_display_supported: cfg!(any(target_os = "macos", target_os = "linux")),
            remote_offset_px: [0.0, 0.0],
        }
    }
}

/// Deterministic fixture [`PermissionReport`] for headless scenes & tests (no OS probes).
#[must_use]
pub(crate) fn fixture_permission_report(
    accessibility: PermissionStatus,
    screen_recording: PermissionStatus,
    full_disk: PermissionStatus,
) -> PermissionReport {
    PermissionReport {
        os_label: "macOS 27.0.1 (Privacy & Security)".into(),
        app_bundle_path: Some("/Applications/Plugged-In Agent.app".into()),
        responsible_app: "Plugged-In Agent.app".into(),
        entries: vec![
            PermissionEntry::new(
                PermissionKind::Accessibility,
                accessibility,
                if accessibility.is_granted() {
                    "Granted via Privacy & Security -> Device Control and Data Access (Plugged-In Agent.app ready)."
                } else {
                    "Toggle Plugged-In Agent.app ON in System Settings -> Privacy & Security -> Device Control and Data Access (takes effect immediately)."
                },
            )
            .with_title("Device Control and Data Access (Accessibility)"),
            PermissionEntry::new(
                PermissionKind::ScreenRecording,
                screen_recording,
                if screen_recording.is_granted() {
                    "Granted via Privacy & Security -> Screen & System Audio Recording (ScreenCaptureKit ready)."
                } else {
                    "Enable Plugged-In Agent.app in Privacy & Security -> Screen & System Audio Recording, then click Relaunch App."
                },
            ),
            PermissionEntry::new(
                PermissionKind::FullDiskAccess,
                full_disk,
                if full_disk.is_granted() {
                    "Granted via Privacy & Security -> Full Disk Access."
                } else {
                    "Optional now — prepared for VM disk images & backups. Click Reveal Agent in Finder and drag Plugged-In Agent.app into Privacy & Security -> Full Disk Access."
                },
            ),
        ],
    }
}

/// Deterministic fixture [`SeatDescriptor`] for headless scenes & UI tests.
#[must_use]
pub(crate) fn fixture_seat_descriptor(
    permissions: PermissionReport,
    active_session: Option<ActiveSeatSession>,
) -> SeatDescriptor {
    let readiness = if permissions.is_missing(PermissionKind::Accessibility) {
        SeatReadiness::NeedsConsent
    } else {
        SeatReadiness::Ready
    };
    SeatDescriptor {
        protocol_version: SEAT_PROTOCOL_VERSION,
        os: "macos".into(),
        host_name: "MacBook-Pro".into(),
        form_factor: FormFactor::Desktop,
        roles: vec![
            SeatRole::InputSource,
            SeatRole::InputSink,
            SeatRole::ScreenSource,
            SeatRole::ScreenSink,
        ],
        readiness,
        permissions,
        topology: TopologyState::default().local_topology,
        owner_pid: 4128,
        owner_generation: 3,
        active_session,
        recent_logs: vec![
            "plugged-in-agent listening on seat.sock (gen=3)".into(),
            "mutually-pinned KVM session linked with maybe (Right edge)".into(),
        ],
        ..SeatDescriptor::default()
    }
}

/// Commands dispatched from Rune UI callbacks to the session + `seat.sock` adapter.
#[derive(Debug)]
pub(crate) enum SessionCommand {
    ForwardInput(InputEvent),
    /// Ungated redundant `ReleaseAll` burst (used on `FocusLost`, forwarding-off, disconnect, quit).
    ReleaseAllNow,
    ForceKeyframe,
    StartHost {
        target: SocketAddr,
        source: HostSourceMode,
    },
    StopHost,
    /// Route interactive KVM focus to remote (`true`) or local (`false`) via `plugged-in-agent`.
    RequestSeatFocus(bool),
    /// Stop the active KVM session owned by `plugged-in-agent` via `seat.sock`.
    StopSeatSession(Option<String>),
    StopSeatScreenSession(Option<String>),
    /// Immediately refresh live `SeatDescriptor` and permission report from `seat.sock`.
    RefreshSeat,
    SetVirtualDisplay(bool),
    /// Freeze and dump the always-on ~1 MiB `rtrb` flight recorder into a JSONL trace file.
    DumpFlightRecorder {
        path: PathBuf,
        reason: String,
    },
    /// Send an authorized `STRS` stress directive to the host over the pinned `VO` leg
    /// (applied host-side only with the `diagnostics_stress` / owner permission).
    Stress(StressDirective),
    /// Write the `SCHEMA.md` flight-recorder bundle (10 Hz waterfall + stress + viewer trace).
    ExportFlightBundle {
        path: PathBuf,
        snapshot: Box<FlightBundleSnapshot>,
        telemetry: Arc<TelemetryHub>,
    },
    /// Present an authorized `ViewerSessionGrant` dual-channel (`VO` + `VI`) pinned viewer on
    /// caller-bound endpoints (replacing any previous pinned viewer).
    #[allow(
        dead_code,
        reason = "sent by the seat viewer start flow (no UI trigger yet)"
    )]
    AttachViewerGrant {
        grant: Box<ViewerSessionGrant>,
        transport: Box<PinnedViewerTransport>,
    },
    /// Release held inputs, shut down the pinned viewer and the optional harness session.
    Shutdown,
    RequestPermission(PermissionKind),
    RevealAgentInFinder,
    RelaunchApp,
}

struct SeatPollGuard {
    shutdown: Arc<AtomicBool>,
}

impl Drop for SeatPollGuard {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

/// A rebind can finish before retirement while its Rune update is still queued.
struct ViewerNotice {
    current: Arc<AtomicU64>,
    generation: u64,
    message: String,
}

impl ViewerNotice {
    fn apply(self, state: &mut ViewerState) -> bool {
        if self.current.load(Ordering::Acquire) != self.generation
            || state.notice.as_ref() == Some(&self.message)
        {
            return false;
        }
        state.notice = Some(self.message);
        true
    }
}

/// Retired pinned viewers can still drain callbacks on their decode threads. Give each
/// viewer its own counter and ignore late lifecycle events from earlier generations.
struct ScopedViewer {
    sink: Arc<dyn ScreenShareHost>,
    post_notice: Box<dyn Fn(ViewerNotice) + Send + Sync>,
    current: Arc<AtomicU64>,
    generation: u64,
    drops: Arc<AtomicU64>,
}

impl ScopedViewer {
    fn active(&self) -> bool {
        self.current.load(Ordering::Acquire) == self.generation
    }
}

impl ScreenShareHost for ScopedViewer {
    fn on_video_frame(
        &self,
        frame: &plugged_in_media::VideoFrame,
        warmup: bool,
    ) -> plugged_in_session::FramePresentation {
        if self.active() {
            self.sink.on_video_frame(frame, warmup)
        } else {
            Default::default()
        }
    }

    fn presented_frame_count(&self) -> Option<u64> {
        self.sink.presented_frame_count()
    }

    fn on_drop_event(&self, _: &'static str, _: u64, _: Option<u32>, _: &str) {
        self.drops.fetch_add(1, Ordering::Relaxed);
    }

    fn on_transport_discovered(
        &self,
        kind: plugged_in_session::SessionTransportKind,
        label: String,
    ) {
        if self.active() {
            self.sink.on_transport_discovered(kind, label);
        }
    }

    fn on_peer_connected(&self, addr: SocketAddr) {
        if self.active() {
            self.sink.on_peer_connected(addr);
        }
    }

    fn on_peer_disconnected(&self, addr: SocketAddr) {
        if self.active() {
            self.sink.on_peer_disconnected(addr);
        }
    }

    fn on_stats(&self, stats: plugged_in_session::SessionStats) {
        if self.active() {
            self.sink.on_stats(stats);
        }
    }

    fn on_cursor(&self, cursor: CursorUpdate) {
        if self.active() {
            self.sink.on_cursor(cursor);
        }
    }

    fn on_rtt_ms(&self, rtt_ms: f64) {
        if self.active() {
            self.sink.on_rtt_ms(rtt_ms);
        }
    }

    fn on_notice(&self, message: String) {
        if self.active() {
            (self.post_notice)(ViewerNotice {
                current: Arc::clone(&self.current),
                generation: self.generation,
                message,
            });
        }
    }
}

pub(crate) struct ActiveViewer {
    pub(crate) handle: Arc<PinnedViewerHandle>,
    sink: Arc<RuneScreenShareHost>,
}

struct StartingViewer {
    host: Arc<ScopedViewer>,
    sink: Arc<RuneScreenShareHost>,
    telemetry: Arc<TelemetryHub>,
}

/// Cloneable UI-to-session + `seat.sock` command handle (`Debug + Clone`).
#[derive(Clone)]
pub(crate) struct SessionHandle {
    /// Shared zero-copy presentation sink (`RuneVideoBridge` -> `NativeSurface`).
    pub(crate) host: Arc<RuneScreenShareHost>,
    /// Explicit opt-in CLI harness (`--listen` / `--host` / bench flags); `None` in production
    /// seat mode, which binds no unauthenticated UDP listener.
    pub(crate) harness_session: Option<Arc<ScreenShareHandle>>,
    /// Active agent-authorized dual-channel (`VO` + `VI`) pinned viewer, read lock-free on every
    /// input event and 10 Hz WAN HUD tick without cloning `PinnedViewerHandle`.
    pub(crate) pinned_viewer: Arc<ArcSwapOption<ActiveViewer>>,
    /// Serialises rare viewer install/retire transitions against `viewer_generation` (never locked
    /// on the input or telemetry hot paths).
    viewer_lifecycle: Arc<Mutex<()>>,
    viewer_generation: Arc<AtomicU64>,
    pub(crate) seat_client: Option<UnixSeatClient>,
    pub(crate) app: AppHandle<ViewerState>,
    _poll_guard: Arc<SeatPollGuard>,
}

impl fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHandle")
            .field("has_harness_session", &self.harness_session.is_some())
            .field("has_pinned_viewer", &self.active_pinned_viewer().is_some())
            .field("has_seat_client", &self.seat_client.is_some())
            .finish_non_exhaustive()
    }
}

fn lock_or_recover<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SessionHandle {
    #[must_use]
    pub(crate) fn new(
        host: Arc<RuneScreenShareHost>,
        harness_session: Option<Arc<ScreenShareHandle>>,
        seat_client: Option<UnixSeatClient>,
        app: AppHandle<ViewerState>,
        poll_shutdown: Arc<AtomicBool>,
    ) -> Self {
        Self {
            host,
            harness_session,
            pinned_viewer: Arc::new(ArcSwapOption::empty()),
            viewer_lifecycle: Arc::new(Mutex::new(())),
            viewer_generation: Arc::default(),
            seat_client,
            app,
            _poll_guard: Arc::new(SeatPollGuard {
                shutdown: poll_shutdown,
            }),
        }
    }

    pub(crate) fn send(&self, cmd: SessionCommand) {
        crate::receiver::dispatch_command(self, cmd);
    }

    /// `true` when the explicit CLI harness session is running.
    #[must_use]
    pub(crate) fn has_harness_session(&self) -> bool {
        self.harness_session.is_some()
    }

    /// Lock-free read guard to the active pinned viewer, if any (zero `Mutex` lock, zero handle
    /// clone on every input event).
    #[must_use]
    pub(crate) fn active_pinned_viewer(&self) -> Guard<Option<Arc<ActiveViewer>>> {
        self.pinned_viewer.load()
    }

    /// Bind viewer `VO` + `VI` endpoints and send `PrepareScreenViewer` over `seat.sock`.
    #[allow(
        dead_code,
        reason = "seat viewer start flow entry point (no UI trigger yet)"
    )]
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the PrepareScreenViewer wire fields one-to-one"
    )]
    pub(crate) fn prepare_seat_screen_viewer(
        &self,
        session_id: String,
        peer_label: String,
        source_mode: String,
        allow_input: bool,
        direction: ScreenDialDirection,
        bind_ip: IpAddr,
        loopback_only: bool,
    ) -> Result<PreparedSeatScreenViewer, String> {
        let client = self
            .seat_client
            .as_ref()
            .ok_or_else(|| "seat.sock path unavailable on this platform".to_owned())?;
        crate::receiver::prepare_seat_screen_viewer(
            client,
            session_id,
            peer_label,
            source_mode,
            allow_input,
            direction,
            bind_ip,
            loopback_only,
        )
    }

    /// `CommitScreenViewer` with the host's answer and present the granted pinned viewer.
    #[allow(
        dead_code,
        reason = "seat viewer start flow entry point (no UI trigger yet)"
    )]
    pub(crate) fn commit_seat_screen_viewer(
        &self,
        prepared: PreparedSeatScreenViewer,
        answer: ScreenShareAnswer,
    ) -> Result<ViewerSessionGrant, String> {
        let client = self
            .seat_client
            .as_ref()
            .ok_or_else(|| "seat.sock path unavailable on this platform".to_owned())?;
        let viewer = self.begin_viewer();
        let (grant, handle) = crate::receiver::commit_and_attach_seat_screen_viewer(
            client,
            prepared,
            answer,
            viewer.host.clone(),
            Some(viewer.telemetry.clone()),
        )?;
        self.install_pinned_viewer(&grant, handle, viewer)?;
        Ok(grant)
    }

    /// Present an agent- or `swd`-issued [`ViewerSessionGrant`] on caller-bound endpoints,
    /// replacing (and shutting down) any previous pinned viewer.
    ///
    /// `transport` must have been bound inside a runtime that outlives this session.
    pub(crate) fn attach_pinned_viewer(
        &self,
        grant: ViewerSessionGrant,
        transport: PinnedViewerTransport,
    ) -> Result<(), String> {
        let viewer = self.begin_viewer();
        let handle = crate::receiver::spawn_seat_pinned_viewer(
            &grant,
            transport,
            viewer.host.clone(),
            Some(viewer.telemetry.clone()),
        )?;
        self.install_pinned_viewer(&grant, handle, viewer)
    }

    // Queue the reset before spawn so an early connected/stats callback survives installation.
    fn begin_viewer(&self) -> StartingViewer {
        let generation = self.detach_viewer();
        let sink = self.host.for_viewer();
        let surface = sink.surface.clone();
        let telemetry = Arc::new(TelemetryHub::in_memory());
        let trace = Arc::clone(&telemetry);
        let drops = Arc::new(AtomicU64::new(0));
        let app = self.app.clone();
        let host = ScopedViewer {
            sink: sink.clone(),
            post_notice: Box::new(move |notice| {
                app.update_if(move |st, _| notice.apply(st));
            }),
            current: Arc::clone(&self.viewer_generation),
            generation,
            drops: Arc::clone(&drops),
        };
        let current = self.viewer_generation.clone();
        self.app.update(move |st, _| {
            if current.load(Ordering::Acquire) != generation {
                return;
            }
            st.reset_viewer();
            st.surface = surface;
            st.viewer_telemetry = Some(trace);
            st.viewer_drops = Some(drops);
        });
        StartingViewer {
            host: Arc::new(host),
            sink,
            telemetry,
        }
    }

    fn install_pinned_viewer(
        &self,
        grant: &ViewerSessionGrant,
        handle: PinnedViewerHandle,
        viewer: StartingViewer,
    ) -> Result<(), String> {
        let guard = lock_or_recover(&self.viewer_lifecycle);
        let handle = Arc::new(handle);
        if !viewer.host.active() {
            drop(guard);
            viewer.sink.stop();
            self.retire_handle(handle);
            return Err("Viewer stopped during startup".into());
        }
        let weak = Arc::downgrade(&handle);
        viewer.sink.bind(move |id, at| {
            if let Some(handle) = weak.upgrade() {
                handle.frame_presented(id, at);
            }
        });
        self.pinned_viewer.store(Some(Arc::new(ActiveViewer {
            handle,
            sink: viewer.sink,
        })));
        drop(guard);
        let generation = viewer.host.generation;
        let current = self.viewer_generation.clone();
        let interactive = grant.permissions == ScreenPermission::Interactive;
        let summary = SeatViewerSummary {
            session_id: grant.session_id.clone(),
            host_label: grant.host_label.clone(),
            interactive,
        };
        self.app.update(move |st, _tx| {
            if current.load(Ordering::Acquire) != generation {
                return;
            }
            st.input_forwarding = interactive;
            if !st.video_peer_connected {
                st.telemetry.peer_label = format!(
                    "connecting to {} (authorized seat viewer)",
                    summary.host_label
                );
            }
            st.notice = Some(if interactive {
                format!(
                    "Authorized interactive screen session with {} (VO + VI pinned).",
                    summary.host_label
                )
            } else {
                format!(
                    "Authorized view-only screen session with {}: the host disabled remote input.",
                    summary.host_label
                )
            });
            st.seat_viewer = Some(summary);
        });
        Ok(())
    }

    /// Shut down the active pinned viewer (releasing held keys) and join it off the UI thread.
    pub(crate) fn retire_pinned_viewer(&self) {
        let generation = self.detach_viewer();
        let surface = self.host.surface.clone();
        let current = self.viewer_generation.clone();
        self.app.update(move |st, _tx| {
            if current.load(Ordering::Acquire) == generation {
                st.surface = surface;
                st.reset_viewer();
            }
        });
    }

    fn detach_viewer(&self) -> u64 {
        let (generation, previous) = self.take_viewer();
        if let Some(prev) = previous {
            self.retire_handle(prev);
        }
        generation
    }

    fn take_viewer(&self) -> (u64, Option<Arc<PinnedViewerHandle>>) {
        let _guard = lock_or_recover(&self.viewer_lifecycle);
        let generation = self
            .viewer_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let previous = self.pinned_viewer.swap(None).map(|viewer| {
            viewer.sink.stop();
            Arc::clone(&viewer.handle)
        });
        (generation, previous)
    }

    fn retire_handle(&self, handle: Arc<PinnedViewerHandle>) {
        handle.shutdown();
        let _ = std::thread::Builder::new()
            .name("plugged-in-viewer-retire".into())
            .spawn(move || {
                drop(handle);
            });
    }

    /// Shut down the active pinned viewer and join it on the calling thread (app quit).
    pub(crate) fn shutdown_pinned_viewer_blocking(&self) {
        let (_, previous) = self.take_viewer();
        if let Some(prev) = previous {
            prev.shutdown();
            drop(prev);
        }
    }

    pub(crate) fn dump_flight_recorder(&self, path: PathBuf, reason: impl Into<String>) {
        self.send(SessionCommand::DumpFlightRecorder {
            path,
            reason: reason.into(),
        });
    }

    pub(crate) fn shutdown(&self) {
        self.send(SessionCommand::Shutdown);
    }
}

/// Active agent-authorized seat viewer, as shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SeatViewerSummary {
    pub(crate) session_id: String,
    pub(crate) host_label: String,
    pub(crate) interactive: bool,
}

#[derive(Debug)]
pub(crate) struct ViewerState {
    pub(crate) tab: ShellTab,
    pub(crate) surface: NativeSurface,
    pub(crate) status: ConnectionStatus,
    pub(crate) telemetry: StreamTelemetry,
    pub(crate) viewer_drops: Option<Arc<AtomicU64>>,
    pub(crate) viewer_telemetry: Option<Arc<TelemetryHub>>,
    pub(crate) cursor: CursorOverlayState,
    /// Top-left of the hardware cursor glyph inside `viewer-capture`, in points. Bound with
    /// `El::live_offset`, so a 120 Hz `PICR` move redraws the overlay without re-running the view.
    /// Every write to `cursor`, `viewport_size` or the stream size calls
    /// [`Self::sync_cursor_offset`].
    pub(crate) cursor_offset: Live<[f32; 2]>,
    pub(crate) viewport_size: [f32; 2],
    pub(crate) show_hud: bool,
    /// Toggleable 10 Hz waterfall diagnostics / stress HUD (ADR-006).
    pub(crate) waterfall: WaterfallHud,
    pub(crate) input_forwarding: bool,
    /// HUD/UI display snapshot of forwarded input events, synced from `input_events_sent_live`
    /// on the 250 ms `on_stats` tick so pointer/drag/wheel events stay `Tx::live_only()`.
    pub(crate) input_events_sent: u64,
    pub(crate) input_events_sent_live: AtomicU64,
    pub(crate) input_seq: u64,
    pub(crate) host_source: HostSourceMode,
    pub(crate) host_target: Option<String>,
    pub(crate) peer_addr_input: TextEdit,
    pub(crate) host_streaming: bool,
    pub(crate) host_status: Option<String>,
    pub(crate) video_peer_connected: bool,
    pub(crate) video_host_injected: u64,
    pub(crate) seat_agent_connected: bool,
    pub(crate) seat_agent_error: Option<String>,
    pub(crate) seat_socket_path: String,
    pub(crate) seat_descriptor: Option<SeatDescriptor>,
    pub(crate) topology: TopologyState,
    pub(crate) permissions: PermissionReport,
    pub(crate) appearance: ColorScheme,
    /// Explicit CLI harness listen address; `None` in production seat mode (no direct listener).
    pub(crate) listen_addr: Option<String>,
    /// Active agent-authorized seat viewer session, if any.
    pub(crate) seat_viewer: Option<SeatViewerSummary>,
    pub(crate) flight_out_path: Option<PathBuf>,
    pub(crate) notice: Option<String>,
    pub(crate) session: Option<SessionHandle>,
}

impl Default for ViewerState {
    fn default() -> Self {
        let permissions = fixture_permission_report(
            PermissionStatus::Granted,
            PermissionStatus::Granted,
            PermissionStatus::Missing,
        );
        let descriptor = fixture_seat_descriptor(permissions.clone(), None);
        let seat_socket_path = default_seat_socket_path().map_or_else(
            || "~/Library/Application Support/plugged-in/run/seat.sock".into(),
            |p| p.display().to_string(),
        );
        let state = Self {
            tab: ShellTab::Viewer,
            surface: NativeSurface::new(),
            status: ConnectionStatus::Waiting,
            telemetry: StreamTelemetry::default(),
            viewer_drops: None,
            viewer_telemetry: None,
            cursor: CursorOverlayState::default(),
            cursor_offset: Live::new([0.0, 0.0]),
            viewport_size: [1280.0, 720.0],
            show_hud: true,
            waterfall: WaterfallHud::default(),
            input_forwarding: true,
            input_events_sent: 0,
            input_events_sent_live: AtomicU64::new(0),
            input_seq: 0,
            host_source: HostSourceMode::Display,
            host_target: None,
            peer_addr_input: TextEdit::new("192.168.0.65:24940"),
            host_streaming: false,
            host_status: None,
            video_peer_connected: false,
            video_host_injected: 0,
            seat_agent_connected: true,
            seat_agent_error: None,
            seat_socket_path,
            seat_descriptor: Some(descriptor),
            topology: TopologyState::default(),
            permissions,
            appearance: ColorScheme::Dark,
            listen_addr: None,
            seat_viewer: None,
            flight_out_path: None,
            notice: None,
            session: None,
        };
        state.sync_cursor_offset();
        state
    }
}

impl ViewerState {
    pub(crate) fn reset_viewer(&mut self) {
        self.status = ConnectionStatus::Waiting;
        self.video_peer_connected = false;
        self.cursor.clear_on_disconnect();
        self.seat_viewer = None;
        self.viewer_drops = None;
        self.viewer_telemetry = None;
        self.telemetry = StreamTelemetry {
            gpu_label: std::mem::take(&mut self.telemetry.gpu_label),
            ..StreamTelemetry::default()
        };
        let visible = self.waterfall.visible;
        self.waterfall = WaterfallHud::default();
        self.waterfall.visible = visible;
    }

    pub(crate) fn drop_events(&self) -> Option<u64> {
        self.viewer_drops
            .as_ref()
            .map(|count| count.load(Ordering::Relaxed))
    }

    /// Top-left (points, inside `viewer-capture`) of the hardware cursor glyph: the cursor's
    /// stream position mapped into the letterboxed video rect, less its hotspot.
    #[must_use]
    pub(crate) fn cursor_overlay_origin(&self) -> [f32; 2] {
        let [vw, vh] = self.viewport_size;
        let r = fit_rect(vw, vh, self.telemetry.width, self.telemetry.height);
        let (canvas_x, canvas_y, canvas_w, canvas_h) = if r.w > 1.0 && r.h > 1.0 {
            (r.x, r.y, r.w, r.h)
        } else {
            (0.0, 0.0, vw, vh)
        };
        let c = &self.cursor;
        let (hx, hy) = if c.hotspot_x.abs() > 0.01 || c.hotspot_y.abs() > 0.01 {
            (c.hotspot_x, c.hotspot_y)
        } else {
            CursorOverlayState::fallback_hotspot(c.shape)
        };
        let (rel_x, rel_y) = cursor_overlay_top_left_px(
            c.norm_x,
            c.norm_y,
            hx,
            hy,
            c.scale,
            self.telemetry.width as f32,
            self.telemetry.height as f32,
            canvas_w,
            canvas_h,
        );
        [(canvas_x + rel_x).max(0.0), (canvas_y + rel_y).max(0.0)]
    }

    /// Publish [`Self::cursor_overlay_origin`] to the overlay's `Live` binding. Returns whether
    /// the glyph moved. Never wakes the window when the position is unchanged.
    pub(crate) fn sync_cursor_offset(&self) -> bool {
        self.cursor_offset.set(self.cursor_overlay_origin())
    }

    /// Apply a remote `PICR` cursor update and move the overlay through its `Live` binding.
    /// Returns `true` only when the view must re-run: the effective mounted glyph appeared,
    /// disappeared, or changed visible shape. Sub-pixel jitter within the same quantised cell is
    /// suppressed so it never wakes the renderer.
    pub(crate) fn apply_remote_cursor(&mut self, cursor: CursorUpdate, now_us: u64) -> bool {
        let before = self.cursor.glyph();
        if self.cursor.apply_remote(cursor, now_us) {
            self.sync_cursor_offset();
        }
        self.cursor.glyph() != before
    }

    /// Record the viewer canvas size from layout and keep the cursor glyph on its stream point.
    pub(crate) fn set_viewport_size(&mut self, size: [f32; 2]) {
        self.viewport_size = size;
        self.sync_cursor_offset();
    }

    #[must_use]
    pub(crate) fn live(
        surface: NativeSurface,
        listen_addr: Option<String>,
        host_target: Option<String>,
        host_source: HostSourceMode,
        flight_out_path: Option<PathBuf>,
        session: SessionHandle,
    ) -> Self {
        let mut s = Self {
            surface,
            listen_addr: listen_addr.clone(),
            host_target: host_target.clone(),
            peer_addr_input: TextEdit::new(host_target.as_deref().unwrap_or("192.168.0.65:24940")),
            host_source,
            host_streaming: host_target.is_some(),
            seat_agent_connected: false,
            seat_agent_error: Some("Connecting to plugged-in-agent via seat.sock...".into()),
            seat_descriptor: None,
            permissions: plugged_in_platform::probe_permissions(),
            flight_out_path,
            session: Some(session),
            ..Self::default()
        };
        s.telemetry.peer_label = listen_addr.map_or_else(
            || SEAT_MODE_PEER_LABEL.to_owned(),
            |addr| format!("listening on {addr}"),
        );
        s
    }

    #[must_use]
    pub(crate) fn active_seat_session(&self) -> Option<&ActiveSeatSession> {
        self.seat_descriptor
            .as_ref()
            .and_then(|d| d.active_session.as_ref())
    }

    #[must_use]
    pub(crate) fn focus_is_remote(&self) -> bool {
        self.active_seat_session().is_some_and(|s| s.focus_remote)
    }

    /// Validate `peer_addr_input` (`<ip:port>`, non-zero port) and start live outgoing sharing
    /// through the explicit CLI harness session.
    pub(crate) fn start_sharing_from_input(&mut self) {
        let raw = self.peer_addr_input.text.trim().to_owned();
        match raw.parse::<SocketAddr>() {
            Ok(addr) if addr.port() != 0 => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|sess| !sess.has_harness_session())
                {
                    self.host_streaming = false;
                    self.notice = Some(
                        "Direct host sharing needs the explicit CLI harness (--listen / --host). Production seat mode shares screens only through plugged-in-agent."
                            .into(),
                    );
                    return;
                }
                let local_perms = plugged_in_platform::probe_permissions();
                if cfg!(target_os = "macos")
                    && self.session.is_some()
                    && self.host_source != HostSourceMode::Synthetic
                    && local_perms.is_missing(PermissionKind::ScreenRecording)
                {
                    let msg = format!(
                        "Screen Recording permission required for {} — opening System Settings; enable it and click Relaunch App.",
                        local_perms.responsible_app
                    );
                    self.host_streaming = false;
                    self.host_status = Some(msg.clone());
                    self.notice = Some(msg);
                    let _ = plugged_in_platform::request_and_open_settings(
                        PermissionKind::ScreenRecording,
                    );
                    return;
                }
                self.host_target = Some(addr.to_string());
                self.host_streaming = true;
                self.host_status = Some(format!(
                    "Connecting to {addr} ({})...",
                    self.host_source.label()
                ));
                self.notice = self.host_status.clone();
                if let Some(sess) = &self.session {
                    sess.send(SessionCommand::StartHost {
                        target: addr,
                        source: self.host_source,
                    });
                }
            }
            Ok(_) => {
                self.notice = Some("Peer port must be non-zero".into());
            }
            Err(_) => {
                self.notice = Some(format!(
                    "Invalid peer address {raw:?} (expected <ip>:<port>, e.g. 192.168.0.65:24940)"
                ));
            }
        }
    }

    /// Stop active outgoing host sharing cleanly.
    pub(crate) fn stop_sharing(&mut self) {
        self.host_streaming = false;
        self.host_status = Some("Host sharing stopped".into());
        self.notice = Some("Host sharing stopped".into());
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::StopHost);
        }
    }

    /// Toggle KVM focus routing via `plugged-in-agent` (`seat.sock`).
    pub(crate) fn toggle_seat_focus(&mut self) {
        let next_remote = !self.focus_is_remote();
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::RequestSeatFocus(next_remote));
        } else if let Some(active) = self
            .seat_descriptor
            .as_mut()
            .and_then(|d| d.active_session.as_mut())
        {
            active.focus_remote = next_remote;
            self.notice = Some(if next_remote {
                "Focus routed to remote peer (fixture mode)".into()
            } else {
                "Focus returned to local seat (fixture mode)".into()
            });
        }
    }

    /// Stop the active KVM session owned by `plugged-in-agent` via `seat.sock`.
    pub(crate) fn stop_seat_session(&mut self) {
        let session_id = self.active_seat_session().map(|s| s.session_id.clone());
        if let Some(sess) = &self.session {
            self.notice = Some("Stopping active KVM session via plugged-in-agent...".into());
            sess.send(SessionCommand::StopSeatSession(session_id));
        } else if let Some(desc) = self.seat_descriptor.as_mut() {
            desc.active_session = None;
            self.notice = Some("KVM session stopped cleanly (fixture mode)".into());
        }
    }

    /// Stop the active screen-sharing session hosted by `plugged-in-agent` via `seat.sock`.
    pub(crate) fn stop_seat_screen_session(&mut self) {
        let session_id = self
            .seat_descriptor
            .as_ref()
            .and_then(|d| d.active_screen_session.as_ref())
            .map(|s| s.session_id.clone());
        if let Some(sess) = &self.session {
            self.notice =
                Some("Stopping hosted screen-sharing session via plugged-in-agent...".into());
            sess.send(SessionCommand::StopSeatScreenSession(session_id));
        } else if let Some(desc) = self.seat_descriptor.as_mut() {
            desc.active_screen_session = None;
            self.notice = Some("Screen sharing stopped cleanly (fixture mode)".into());
        }
    }

    /// Refresh live `SeatDescriptor` and OS permission statuses from `seat.sock`.
    pub(crate) fn refresh_seat(&mut self) {
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::RefreshSeat);
        } else {
            self.notice = Some("Refreshed seat status & permissions (fixture mode)".into());
        }
    }

    /// Request OS permission & open the corresponding System Settings pane via `plugged-in-agent`
    /// (or simulate grant in headless scenes).
    pub(crate) fn request_permission(&mut self, kind: PermissionKind) {
        let perm_name = self.permissions.display_title(kind).to_owned();
        if let Some(sess) = &self.session {
            self.notice = Some(format!(
                "Opening {perm_name} settings for {}...",
                self.permissions.responsible_app
            ));
            sess.send(SessionCommand::RequestPermission(kind));
        } else {
            for entry in &mut self.permissions.entries {
                if entry.kind == kind {
                    entry.status = PermissionStatus::Granted;
                    entry.detail = format!("Granted ({perm_name})");
                }
            }
            if let Some(desc) = self.seat_descriptor.as_mut() {
                desc.permissions = self.permissions.clone();
                if !desc.permissions.is_missing(PermissionKind::Accessibility) {
                    desc.readiness = SeatReadiness::Ready;
                }
            }
            self.notice = Some(format!("{perm_name} granted (fixture mode)"));
        }
    }

    /// Reveal `Plugged-In Agent.app` (via `seat.sock`) or the local `.app` bundle in Finder.
    pub(crate) fn reveal_agent_in_finder(&mut self) {
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::RevealAgentInFinder);
        } else {
            self.notice =
                Some("Revealed /Applications/Plugged-In Agent.app in Finder (fixture mode)".into());
        }
    }

    /// Relaunch the running `.app` bundle so macOS picks up newly toggled Screen Recording / Full Disk Access.
    pub(crate) fn relaunch_app(&mut self) {
        if let Some(sess) = &self.session {
            self.notice = Some("Relaunching Plugged-In.app...".into());
            sess.send(SessionCommand::RelaunchApp);
        } else {
            self.notice = Some("Relaunching Plugged-In.app (fixture mode)".into());
        }
    }

    pub(crate) fn next_input_seq(&mut self) -> u64 {
        self.input_seq = self.input_seq.wrapping_add(1);
        self.input_seq
    }

    /// Live count of forwarded input events (updated atomically without dirtying view state).
    #[must_use]
    pub(crate) fn live_input_events_sent(&self) -> u64 {
        self.input_events_sent_live.load(Ordering::Relaxed)
    }

    /// Synchronize the atomic live input counter into the HUD display snapshot (`on_stats` 250 ms
    /// tick or explicit HUD/tab toggle). Returns `true` if the displayed count changed.
    pub(crate) fn sync_input_events_sent(&mut self) -> bool {
        let live = self.live_input_events_sent();
        if self.input_events_sent != live {
            self.input_events_sent = live;
            true
        } else {
            false
        }
    }

    /// Forward an input event when `input_forwarding` is enabled (only incrementing `input_seq`
    /// for events actually dispatched). Updates the atomic live counter without mutating the
    /// HUD display snapshot so pointer/drag/wheel handlers remain `Tx::live_only()`.
    pub(crate) fn send_input_kind(
        &mut self,
        kind: plugged_in_protocol::InputKind,
        code: u16,
        val_a: i32,
        val_b: i32,
    ) {
        if !self.input_forwarding {
            return;
        }
        let seq = self.next_input_seq();
        let ts = plugged_in_media::now_monotonic_us();
        let ev = InputEvent::new(seq, ts, kind, code, val_a, val_b);
        self.input_events_sent_live.fetch_add(1, Ordering::Relaxed);
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::ForwardInput(ev));
        }
    }

    /// Safety invariant: ungated redundant `ReleaseAll` burst so `FocusLost`, disabling
    /// forwarding, disconnect, or shutdown can NEVER strand remote held keys/modifiers.
    pub(crate) fn send_release_all_ungated(&mut self) {
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::ReleaseAllNow);
        }
    }

    /// Toggle input forwarding; turning forwarding OFF always fires an ungated `ReleaseAll`.
    pub(crate) fn set_input_forwarding(&mut self, enabled: bool) {
        let was_enabled = self.input_forwarding;
        self.input_forwarding = enabled;
        if was_enabled && !enabled {
            self.send_release_all_ungated();
        }
    }

    /// Resolve the flight-recorder dump target (`--flight-out` if configured, otherwise a
    /// timestamped `/tmp/plugged-in-flight-<epoch_secs>.jsonl` file) and trigger an immediate
    /// ring dump.
    pub(crate) fn dump_flight_recorder(&mut self, reason: &str) -> PathBuf {
        let path = self.flight_out_path.clone().unwrap_or_else(|| {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            PathBuf::from(format!("/tmp/plugged-in-flight-{ts}.jsonl"))
        });
        if let Some(sess) = &self.session {
            self.notice = Some(format!(
                "Dumping flight recorder to {} ({reason})...",
                path.display()
            ));
            sess.send(SessionCommand::DumpFlightRecorder {
                path: path.clone(),
                reason: reason.to_owned(),
            });
        } else {
            self.notice = Some(format!(
                "Flight recorder dump requested -> {} ({reason}, fixture mode)",
                path.display()
            ));
        }
        path
    }

    #[must_use]
    pub(crate) fn scene_viewer_live() -> Self {
        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();
        let _ = bridge.push_test_card(&surface, 1280, 720, 42);
        let permissions = fixture_permission_report(
            PermissionStatus::Granted,
            PermissionStatus::Granted,
            PermissionStatus::Missing,
        );
        let active_session = ActiveSeatSession {
            session_id: "sess-live-01".into(),
            peer_daemon_id: Some("maybe".into()),
            peer_label: "maybe (Ubuntu GNOME Wayland)".into(),
            role: "sender".into(),
            edge: Edge::Right,
            local_addr: "192.168.0.12:51842".into(),
            peer_addr: Some("192.168.0.65:49210".into()),
            connected: true,
            focus_remote: true,
            events_forwarded: 12_480,
            events_injected: 3_110,
            clipboard_offers: 4,
            wakeup_send_p50_us: 180,
            wakeup_send_p99_us: 390,
            return_dead_p50_us: 620,
        };
        let seat_descriptor = fixture_seat_descriptor(permissions.clone(), Some(active_session));
        let s = Self {
            tab: ShellTab::Viewer,
            surface,
            status: ConnectionStatus::Live,
            telemetry: StreamTelemetry {
                peer_label: "maybe (192.168.0.65)".into(),
                transport_label: "Wi-Fi 6 Direct LAN (QUIC Media)".into(),
                route: LinkRoute::live(CarrierTier::DirectLan, NetworkPath::DirectLan),
                codec_label: "HEVC 4:2:0 HW".into(),
                gpu_label: "Zero-Copy IOSurface / DMA-BUF + Nv12Renderer".into(),
                width: 1920,
                height: 1080,
                has_stats: true,
                fps: 120.0,
                bitrate_mbps: 18.4,
                abr_target_kbps: 20_000,
                rtt_ms: 4.1,
                decode_ms: 2.20,
                gpu_ms: 0.34,
                zero_copy: true,
                used_nv12_renderer: true,
                frames_rendered: 4820,
                fec_recovered: 0,
                fec_group_size: 8,
                needs_keyframe: false,
            },
            cursor: CursorOverlayState {
                visible: true,
                norm_x: 0.62,
                norm_y: 0.44,
                shape_id: 1,
                seq: 912,
                ..CursorOverlayState::default()
            },
            video_peer_connected: true,
            seat_agent_connected: true,
            seat_agent_error: None,
            seat_descriptor: Some(seat_descriptor),
            permissions,
            show_hud: true,
            input_forwarding: true,
            input_events_sent: 1_240,
            input_events_sent_live: AtomicU64::new(1_240),
            appearance: ColorScheme::Dark,
            listen_addr: None,
            ..Self::default()
        };
        s.sync_cursor_offset();
        s
    }

    #[must_use]
    pub(crate) fn scene_viewer_idle() -> Self {
        let mut s = Self::scene_viewer_live();
        s.status = ConnectionStatus::IdleSkipping;
        s.telemetry.fps = 0.0;
        s.telemetry.bitrate_mbps = 0.0;
        s
    }

    #[must_use]
    pub(crate) fn scene_viewer_degraded() -> Self {
        let mut s = Self::scene_viewer_live();
        s.status = ConnectionStatus::Degraded;
        s.telemetry.route =
            LinkRoute::live(CarrierTier::TailscaleDirect, NetworkPath::TailscaleDirect);
        s.telemetry.transport_label = "Tailscale Direct P2P (FEC 12.5%)".into();
        s.telemetry.fps = 60.0;
        s.telemetry.bitrate_mbps = 9.2;
        s.telemetry.abr_target_kbps = 9_500;
        s.telemetry.rtt_ms = 24.5;
        s.telemetry.fec_recovered = 14;
        s
    }

    /// `Iroh Relay` session in default-on `CappedRecovery` with the waterfall HUD open and a
    /// `netem_loss_2pct` stress run armed (ADR-006).
    #[must_use]
    pub(crate) fn scene_viewer_relayed() -> Self {
        let mut s = Self::scene_viewer_live();
        s.telemetry.route = LinkRoute::live(
            CarrierTier::IrohRelay {
                capped_recovery: false,
            },
            NetworkPath::Unavailable,
        );
        s.telemetry.transport_label = "Iroh Relay (sovereign, SPKI-pinned)".into();
        s.telemetry.fps = 30.0;
        s.telemetry.bitrate_mbps = 1.42;
        s.telemetry.abr_target_kbps = 1_500;
        s.telemetry.rtt_ms = 48.0;
        s.waterfall.visible = true;
        let _ = s.waterfall.start_stress(StressPreset::NetemLoss2Pct, 0);
        for i in 0..40_u32 {
            let idle = i % 10 >= 7;
            let _ = s.waterfall.record(WaterfallSnapshot {
                ts_us: u64::from(i) * 100_000,
                wire_rtt_us: 44_000 + (i % 6) * 1000,
                decode_us: 2_400,
                bitrate_kbps: if idle { 0 } else { 1_100 + (i % 4) * 100 },
                fps: if idle { 0.0 } else { 30.0 },
                carrier_tier: s.telemetry.route.tier,
                relayed_low_bandwidth: true,
                ..WaterfallSnapshot::default()
            });
        }
        s
    }

    /// Record one 10 Hz waterfall bin from the current telemetry and route (the recorder keeps
    /// at most one sample per 100 ms). `ts_us` is `plugged_in_media::now_monotonic_us`.
    pub(crate) fn record_waterfall_sample(&mut self, ts_us: u64) -> bool {
        let t = &self.telemetry;
        if !t.has_stats {
            return false;
        }
        let scaled = |value: f64| {
            if value.is_finite() {
                (value * 1000.0).round() as u32
            } else {
                0
            }
        };
        let sample = WaterfallSnapshot {
            ts_us,
            wire_rtt_us: scaled(t.rtt_ms),
            decode_us: scaled(t.decode_ms),
            bitrate_kbps: scaled(t.bitrate_mbps),
            fps: t.fps as f32,
            dropped_frames: self.drop_events().unwrap_or_default(),
            carrier_tier: t.route.tier,
            relayed_low_bandwidth: t.route.relayed_low_bandwidth,
            ..WaterfallSnapshot::default()
        };
        self.waterfall.record(sample)
    }

    /// 10 Hz viewer tick: apply the live pinned viewer's `(carrier_tier, network_path)` (when
    /// a pinned viewer is attached) and record a waterfall bin while media is flowing.
    /// Returns `true` only when something visible changed, so Rune skips idle relayouts.
    pub(crate) fn on_wan_tick(
        &mut self,
        link: Option<(CarrierTier, NetworkPath)>,
        now_us: u64,
    ) -> bool {
        let mut changed = false;
        if let Some((tier, path)) = link {
            let route = LinkRoute::live(tier, path);
            if route != self.telemetry.route {
                self.telemetry.route = route;
                changed = true;
            }
        }
        if self.status == ConnectionStatus::Waiting {
            return changed;
        }
        let recorded = self.record_waterfall_sample(now_us);
        changed || (recorded && self.waterfall.visible)
    }

    /// Start a stress preset: armed locally (HUD stage) and sent to the host as `STRS`.
    pub(crate) fn start_stress(&mut self, preset: StressPreset) {
        let directive = self
            .waterfall
            .start_stress(preset, plugged_in_media::now_monotonic_us());
        self.notice = Some(format!(
            "Stress preset {} armed (host applies it only with diagnostics_stress).",
            preset.as_str()
        ));
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::Stress(directive));
        }
    }

    /// Stop any stress run locally and on the host.
    pub(crate) fn stop_stress(&mut self) {
        let directive = self.waterfall.stop_stress();
        self.notice = Some("Stress run stopped.".into());
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::Stress(directive));
        }
    }

    /// Export the flight-recorder bundle (`--flight-out` with a `.bundle.json` extension if
    /// configured, otherwise `/tmp/plugged-in-flight-bundle-<epoch_secs>.json`).
    pub(crate) fn export_flight_bundle(&mut self) -> PathBuf {
        let path = self.flight_out_path.as_ref().map_or_else(
            || {
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                PathBuf::from(format!("/tmp/plugged-in-flight-bundle-{ts}.json"))
            },
            |p| p.with_extension("bundle.json"),
        );
        let session_id = self.seat_viewer.as_ref().map(|v| v.session_id.clone());
        let mut snapshot = self
            .waterfall
            .bundle_snapshot(&self.telemetry.route, session_id);
        snapshot.drop_events = self.drop_events();
        if self.telemetry.has_stats {
            let gpu = self.telemetry.gpu_ms;
            snapshot.last_gpu_ms = (gpu.is_finite() && gpu > 0.0).then_some(gpu);
            snapshot.recovery = Some((self.telemetry.fec_recovered, self.telemetry.needs_keyframe));
        }
        let bins = snapshot.waterfall.len();
        if let Some(sess) = &self.session {
            self.notice = Some(format!(
                "Exporting flight-recorder bundle ({bins} waterfall bins) to {}...",
                path.display()
            ));
            sess.send(SessionCommand::ExportFlightBundle {
                path: path.clone(),
                snapshot: Box::new(snapshot),
                telemetry: self
                    .viewer_telemetry
                    .clone()
                    .unwrap_or_else(|| Arc::new(TelemetryHub::in_memory())),
            });
        } else {
            self.notice = Some(format!(
                "Flight-recorder bundle export requested -> {} ({bins} bins, fixture mode)",
                path.display()
            ));
        }
        path
    }

    #[must_use]
    pub(crate) fn scene_topology() -> Self {
        let mut s = Self::scene_viewer_live();
        s.tab = ShellTab::Topology;
        s.topology.local_name = "MacBook Pro (M3 Pro)".into();
        s.topology.remote_name = "maybe (Ubuntu GNOME Wayland)".into();
        s.topology.virtual_display_active = true;
        s
    }

    #[must_use]
    pub(crate) fn scene_peers() -> Self {
        let mut s = Self::scene_viewer_live();
        s.tab = ShellTab::Peers;
        s.host_streaming = true;
        s.host_target = Some("192.168.0.65:24940".into());
        s
    }

    #[must_use]
    pub(crate) fn scene_onboarding() -> Self {
        let mut s = Self::scene_viewer_live();
        s.tab = ShellTab::Onboarding;
        let perms = fixture_permission_report(
            PermissionStatus::Granted,
            PermissionStatus::Missing,
            PermissionStatus::Missing,
        );
        s.permissions = perms.clone();
        if let Some(desc) = s.seat_descriptor.as_mut() {
            desc.permissions = perms;
        }
        s
    }

    #[must_use]
    pub(crate) fn scene_connect() -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_pointer_authority_blocks_stale_picr_tug_of_war() {
        let mut cursor = CursorOverlayState::default();
        let t0 = 1_000_000;

        // Local pointer moves to (0.75, 0.25) -> takes temporary position authority.
        assert!(cursor.apply_local_pointer(0.75, 0.25, t0));
        assert!(cursor.visible);
        assert!((cursor.norm_x - 0.75).abs() < 1e-6);
        assert!((cursor.norm_y - 0.25).abs() < 1e-6);

        // Stale remote PICR arrives 10 ms later at old position (0.40, 0.40) with same shape ->
        // must NOT overwrite local cursor position AND must return false (no Rune relayout).
        let stale_remote = CursorUpdate {
            visible: true,
            norm_x: 0.40,
            norm_y: 0.40,
            shape_id: 1,
            seq: 10,
            ..CursorUpdate::default()
        };
        assert!(!cursor.apply_remote(stale_remote, t0 + 10_000));
        assert!((cursor.norm_x - 0.75).abs() < 1e-6);
        assert!((cursor.norm_y - 0.25).abs() < 1e-6);

        // Remote shape change during local override updates shape_id immediately without moving cursor.
        let shape_change = CursorUpdate {
            visible: true,
            norm_x: 0.42,
            norm_y: 0.42,
            shape_id: 2,
            shape: CursorShape::IBeam,
            hotspot_x: 4.0,
            hotspot_y: 9.0,
            scale: 2.0,
            seq: 11,
            ..CursorUpdate::default()
        };
        assert!(cursor.apply_remote(shape_change, t0 + 20_000));
        assert_eq!(cursor.shape_id, 2);
        assert_eq!(cursor.shape, CursorShape::IBeam);
        assert!((cursor.scale - 2.0).abs() < 1e-6);
        assert!((cursor.norm_x - 0.75).abs() < 1e-6);

        // Once local authority expires (>= 150 ms), remote PICR regains position authority.
        let after_expiry = CursorUpdate {
            visible: true,
            norm_x: 0.80,
            norm_y: 0.30,
            shape_id: 2,
            shape: CursorShape::IBeam,
            hotspot_x: 4.0,
            hotspot_y: 9.0,
            scale: 2.0,
            seq: 12,
            ..CursorUpdate::default()
        };
        assert!(cursor.apply_remote(after_expiry, t0 + LOCAL_CURSOR_AUTHORITY_US + 1));
        assert!((cursor.norm_x - 0.80).abs() < 1e-6);
        assert!((cursor.norm_y - 0.30).abs() < 1e-6);
    }

    #[test]
    fn remote_picr_skips_redundant_relayouts_and_out_of_order_packets() {
        let mut cursor = CursorOverlayState::default();
        let first = CursorUpdate {
            visible: true,
            norm_x: 0.50,
            norm_y: 0.50,
            shape_id: 1,
            seq: 20,
            ..CursorUpdate::default()
        };
        assert!(cursor.apply_remote(first, 1_000));

        // Sub-pixel noise below 1/4096 quantization step returns false -> no relayout.
        let subpixel = CursorUpdate {
            visible: true,
            norm_x: 0.500_01,
            norm_y: 0.499_99,
            shape_id: 1,
            seq: 21,
            ..CursorUpdate::default()
        };
        assert!(!cursor.apply_remote(subpixel, 2_000));

        // Out-of-order older seq is ignored completely.
        let out_of_order = CursorUpdate {
            visible: true,
            norm_x: 0.10,
            norm_y: 0.10,
            shape_id: 3,
            seq: 19,
            ..CursorUpdate::default()
        };
        assert!(!cursor.apply_remote(out_of_order, 3_000));
        assert_eq!(cursor.shape_id, 1);
        assert!((cursor.norm_x - 0.50).abs() < 1e-3);

        // EmbeddedInVideo single-owner rule hides local PICR overlay & blocks local prediction.
        let embedded = CursorUpdate::embedded_in_video(22);
        assert!(cursor.apply_remote(embedded, 4_000));
        assert!(!cursor.visible);
        assert_eq!(cursor.owner, CursorOwner::EmbeddedInVideo);
        assert!(!cursor.apply_local_pointer(0.30, 0.30, 4_500));
    }

    #[test]
    fn remote_cursor_moves_publish_live_offset_and_rebuild_only_on_glyph_change() {
        let mut s = ViewerState::scene_viewer_live();
        let start = s.cursor_offset.get();
        let moved = CursorUpdate {
            visible: true,
            norm_x: 0.25,
            norm_y: 0.75,
            shape_id: 1,
            seq: 913,
            ..CursorUpdate::default()
        };
        assert!(
            !s.apply_remote_cursor(moved, 1_000),
            "a move alone must not re-run the view"
        );
        assert_ne!(s.cursor_offset.get(), start);
        assert_eq!(s.cursor_offset.get(), s.cursor_overlay_origin());

        let ibeam = CursorUpdate {
            shape: CursorShape::IBeam,
            shape_id: 2,
            seq: 914,
            ..moved
        };
        assert!(s.apply_remote_cursor(ibeam, 2_000), "a new shape rebuilds");
        // The IBeam's fallback hotspot moves the glyph's top-left as well.
        assert_eq!(s.cursor_offset.get(), s.cursor_overlay_origin());

        let hidden = CursorUpdate {
            visible: false,
            seq: 915,
            ..ibeam
        };
        assert!(s.apply_remote_cursor(hidden, 3_000), "hiding rebuilds");
        let hidden_shape_change = CursorUpdate {
            visible: false,
            shape: CursorShape::Crosshair,
            shape_id: 3,
            seq: 916,
            ..hidden
        };
        assert!(
            !s.apply_remote_cursor(hidden_shape_change, 3_500),
            "changing shape while hidden must not rebuild the view"
        );
        let stale = CursorUpdate { seq: 900, ..moved };
        assert!(!s.apply_remote_cursor(stale, 4_000), "stale seq is ignored");
    }

    #[test]
    fn remote_cursor_subpixel_jitter_does_not_publish_live_offset() {
        let mut s = ViewerState::scene_viewer_live();
        let base = CursorUpdate {
            visible: true,
            norm_x: 0.500_00,
            norm_y: 0.500_00,
            shape_id: 1,
            seq: 950,
            ..CursorUpdate::default()
        };
        assert!(!s.apply_remote_cursor(base, 1_000));
        let anchored = s.cursor_offset.get();
        // Sub-pixel jitter well inside one quantised cell (1 / 4096 ~= 0.000244).
        let jitter = CursorUpdate {
            norm_x: 0.500_01,
            norm_y: 0.500_01,
            seq: 951,
            ..base
        };
        assert!(!s.apply_remote_cursor(jitter, 2_000));
        assert_eq!(
            s.cursor_offset.get(),
            anchored,
            "sub-pixel jitter within one quantised cell must not publish a new Live offset"
        );
    }

    #[test]
    fn viewport_and_stream_size_changes_keep_cursor_offset_in_sync() {
        let mut s = ViewerState::scene_viewer_live();
        let before = s.cursor_offset.get();
        s.set_viewport_size([2000.0, 900.0]);
        assert_ne!(s.cursor_offset.get(), before);
        assert_eq!(s.cursor_offset.get(), s.cursor_overlay_origin());

        s.telemetry.width = 1280;
        s.telemetry.height = 1024;
        assert!(s.sync_cursor_offset());
        assert!(
            !s.sync_cursor_offset(),
            "unchanged position publishes nothing"
        );
        assert_eq!(s.cursor_offset.get(), s.cursor_overlay_origin());
    }

    type NamedScene = (&'static str, fn() -> ViewerState);

    #[test]
    fn every_scene_starts_with_its_cursor_offset_published() {
        let scenes: [NamedScene; 9] = [
            ("default", ViewerState::default),
            ("viewer-live", ViewerState::scene_viewer_live),
            ("viewer-idle", ViewerState::scene_viewer_idle),
            ("viewer-degraded", ViewerState::scene_viewer_degraded),
            ("viewer-relayed", ViewerState::scene_viewer_relayed),
            ("topology", ViewerState::scene_topology),
            ("peers", ViewerState::scene_peers),
            ("onboarding", ViewerState::scene_onboarding),
            ("connect", ViewerState::scene_connect),
        ];
        for (name, build) in scenes {
            let s = build();
            assert_eq!(
                s.cursor_offset.get(),
                s.cursor_overlay_origin(),
                "scene {name}"
            );
        }
    }

    #[test]
    fn dump_flight_recorder_uses_configured_path_or_timestamped_tmp() {
        let mut st = ViewerState::default();
        let default_path = st.dump_flight_recorder("manual_hotkey");
        let default_str = default_path.to_string_lossy();
        assert!(default_str.starts_with("/tmp/plugged-in-flight-"));
        assert!(default_str.ends_with(".jsonl"));
        assert!(
            st.notice
                .as_deref()
                .is_some_and(|n| n.contains("manual_hotkey"))
        );

        let custom = PathBuf::from("/tmp/custom-flight-test.jsonl");
        st.flight_out_path = Some(custom.clone());
        assert_eq!(st.dump_flight_recorder("hotkey"), custom);
    }

    struct ViewerTestSink;

    impl ScreenShareHost for ViewerTestSink {
        fn on_video_frame(
            &self,
            _: &plugged_in_media::VideoFrame,
            _: bool,
        ) -> plugged_in_session::FramePresentation {
            unreachable!("viewer events should not touch presentation")
        }
        fn on_peer_disconnected(&self, _: SocketAddr) {
            panic!("retired viewer disconnected the replacement")
        }
    }

    #[test]
    fn viewer_rebind_notices_ignore_duplicates_and_retired_callbacks() {
        let (tx, rx) = std::sync::mpsc::channel();
        let viewer = ScopedViewer {
            sink: Arc::new(ViewerTestSink),
            post_notice: Box::new(move |notice| tx.send(notice).expect("queue notice")),
            current: Arc::default(),
            generation: 0,
            drops: Arc::default(),
        };
        let mut st = ViewerState::default();
        viewer.on_notice("network rebind #1".into());
        viewer.on_notice("network rebind #1".into());
        assert!(rx.try_recv().expect("first").apply(&mut st));
        assert!(!rx.try_recv().expect("duplicate").apply(&mut st));
        viewer.on_notice("network rebind #2".into());
        viewer.current.fetch_add(1, Ordering::AcqRel);
        st.notice = Some("replacement".into());
        assert!(
            !rx.try_recv()
                .expect("queued before retirement")
                .apply(&mut st)
        );
        viewer.on_notice("network rebind #3".into());
        assert!(rx.try_recv().is_err());
        assert_eq!(st.notice.as_deref(), Some("replacement"));
    }

    #[test]
    fn viewer_bins_use_session_drops_and_never_infer_vsync_from_gpu_or_rtt() {
        let mut st = ViewerState::scene_viewer_live();
        let viewer = ScopedViewer {
            sink: Arc::new(ViewerTestSink),
            post_notice: Box::new(|_| panic!("unexpected notice")),
            current: Arc::default(),
            generation: 0,
            drops: Arc::default(),
        };
        st.viewer_drops = Some(Arc::clone(&viewer.drops));
        viewer.on_drop_event("wire_whole_frame_lost", 0, Some(1), "");
        viewer.on_drop_event("viewer_decode_err", 0, Some(2), "");
        assert!(!st.on_wan_tick(None, 100_000));
        for id in 3..=5 {
            viewer.on_drop_event("viewer_keyframe_wait_suppressed", 0, Some(id), "");
        }
        assert!(!st.on_wan_tick(None, 110_000));
        assert!(!st.on_wan_tick(None, 200_000));
        let bins = st.waterfall.samples();
        assert_eq!(bins.len(), 2);
        assert_eq!(bins[0].dropped_frames, 2);
        assert_eq!(bins[1].dropped_frames, 5);
        assert_eq!(bins[1].decode_us, 2200);
        assert_eq!(bins[1].wire_rtt_us, 4100);
        assert_eq!(bins[1].present_to_vsync_us, 0);
        assert_eq!(bins[1].total_to_vsync_us, 0);
        viewer.current.store(1, Ordering::Release);
        viewer.on_peer_disconnected(SocketAddr::from(([127, 0, 0, 1], 0)));
    }

    #[test]
    fn reset_keeps_hud_preference_and_clears_session_measurements() {
        let mut st = ViewerState::scene_viewer_relayed();
        st.viewer_drops = Some(Arc::new(AtomicU64::new(12)));
        st.telemetry.needs_keyframe = true;
        st.reset_viewer();
        assert!(st.waterfall.visible);
        assert_eq!(st.waterfall.recorded_len(), 0);
        assert!(!st.waterfall.stress_snapshot().armed);
        assert_eq!(st.drop_events(), None);
        assert!(!st.telemetry.needs_keyframe);
        assert_eq!(st.telemetry.route, LinkRoute::default());
        st.status = ConnectionStatus::Live;
        assert!(!st.on_wan_tick(None, 100_000));
        assert_eq!(st.waterfall.recorded_len(), 0);
    }

    #[test]
    fn wan_tick_applies_live_carrier_tier_and_records_at_10hz() {
        let mut st = ViewerState::scene_viewer_live();
        // Live pinned viewer reports an `iroh` HTTPS relay: route flips to capped recovery.
        let relay = Some((
            CarrierTier::IrohRelay {
                capped_recovery: false,
            },
            NetworkPath::Unavailable,
        ));
        assert!(st.on_wan_tick(relay.clone(), 1_000_000));
        assert!(st.telemetry.route.capped_recovery());
        assert_eq!(
            st.telemetry.route.tier,
            CarrierTier::IrohRelay {
                capped_recovery: true
            }
        );
        assert_eq!(st.waterfall.recorded_len(), 1);
        // Same route inside the same 100 ms bin with the HUD hidden: no relayout.
        assert!(!st.on_wan_tick(relay.clone(), 1_050_000));
        assert_eq!(st.waterfall.recorded_len(), 1);
        // Next bin with the HUD visible: recorded and redrawn.
        st.waterfall.visible = true;
        assert!(st.on_wan_tick(relay, 1_100_000));
        assert_eq!(st.waterfall.recorded_len(), 2);
        assert!(
            st.waterfall
                .samples()
                .iter()
                .all(|s| s.relayed_low_bandwidth)
        );

        // Back on a direct path the pill disappears.
        assert!(st.on_wan_tick(
            Some((CarrierTier::IrohDirect, NetworkPath::Unavailable)),
            1_200_000
        ));
        assert!(!st.telemetry.route.capped_recovery());

        // No media while waiting: route still tracked, no waterfall bins.
        st.status = ConnectionStatus::Waiting;
        let before = st.waterfall.recorded_len();
        let _ = st.on_wan_tick(None, 9_000_000);
        assert_eq!(st.waterfall.recorded_len(), before);
    }

    #[test]
    fn stress_and_bundle_export_work_in_fixture_mode() {
        let mut st = ViewerState::scene_viewer_live();
        st.start_stress(StressPreset::PathRoam);
        assert_eq!(
            st.waterfall.stress_stage(),
            plugged_in_session::StressStage::PathRoam
        );
        st.stop_stress();
        assert_eq!(
            st.waterfall.stress_stage(),
            plugged_in_session::StressStage::Idle
        );

        let path = st.export_flight_bundle();
        let path_str = path.to_string_lossy();
        assert!(path_str.starts_with("/tmp/plugged-in-flight-bundle-"));
        assert!(path_str.ends_with(".json"));
        st.flight_out_path = Some(PathBuf::from("/tmp/viewer.flight.jsonl"));
        assert_eq!(
            st.export_flight_bundle(),
            PathBuf::from("/tmp/viewer.flight.bundle.json")
        );
    }

    #[test]
    fn send_input_kind_updates_atomic_counter_and_defers_hud_snapshot_until_sync() {
        let mut st = ViewerState::scene_viewer_live();
        assert_eq!(st.input_events_sent, 1_240);
        assert_eq!(st.live_input_events_sent(), 1_240);

        st.send_input_kind(plugged_in_protocol::InputKind::MouseAbs, 0, 100, 200);
        st.send_input_kind(plugged_in_protocol::InputKind::MouseButton, 0, 1, 0);
        st.send_input_kind(plugged_in_protocol::InputKind::ScrollDiscrete, 0, 0, 120);

        // HUD snapshot stays unchanged during per-event input so Tx::live_only() holds.
        assert_eq!(st.input_events_sent, 1_240);
        assert_eq!(st.live_input_events_sent(), 1_243);
        assert_eq!(st.input_seq, 3);

        // Syncing on the 250 ms stats tick updates the HUD display snapshot once.
        assert!(st.sync_input_events_sent());
        assert_eq!(st.input_events_sent, 1_243);
        assert!(!st.sync_input_events_sent());

        // Disabled forwarding does not increment either counter.
        st.set_input_forwarding(false);
        st.send_input_kind(plugged_in_protocol::InputKind::MouseAbs, 0, 300, 400);
        assert_eq!(st.live_input_events_sent(), 1_243);
        assert_eq!(st.input_seq, 3);
    }
}
