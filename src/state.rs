//! Application state for the full daily-driver `plugged-in-desktop` Rune shell:
//! - Live Video Viewer with hardware cursor overlay & input-over-video forwarding
//! - Multi-Monitor Topology Canvas with seam selector & Virtual Display toggle
//! - Pure `seat.sock` client for the single-owner `plugged-in-agent` (never spawns competing
//!   in-process `CGEventTap` / `uinput` controllers)
//! - Progressive macOS TCC (`Plugged-In Agent.app`, macOS 27 `Device Control and Data Access`)
//!   & Linux Wayland Portal Permissions Onboarding
//! - Deterministic `--snap` headless scenes for every major view.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::{ArcSwapOption, Guard};
use plugged_in_desktop_surface::RuneVideoBridge;
use plugged_in_desktop_surface::capture::{
    AutoLockAction, AutoPointerLockDetector, CURSOR_SHAPE_IBEAM, CaptureState, CaptureTier,
    HIDDEN_LOCK_DEBOUNCE_US, PointerLockReason, VISIBLE_UNLOCK_DEBOUNCE_US,
};
use plugged_in_desktop_surface::cursor::{
    HostTakeoverDetector, ViewerCursorDecision, ViewerCursorInputs, resolve_viewer_cursor,
};
use plugged_in_protocol::{
    ActiveSeatSession, CursorOwner, CursorShape, DisplayRect, DisplayTopology, DropOrigin,
    DropTargetHint, Edge, FormFactor, InputEvent, InputKind, KeyTranslator, KeyboardProfile,
    PermissionEntry, PermissionKind, PermissionReport, PermissionStatus, SEAT_PROTOCOL_VERSION,
    ScreenDialDirection, ScreenPermission, ScreenShareAnswer, SeatDescriptor, SeatReadiness,
    SeatRole, ViewerSessionGrant, cursor_overlay_top_left_px, hid,
};
use plugged_in_protocol::{CarrierTier, NetworkPath, QualityPreset, StressDirective, StressPreset};
use plugged_in_seat_client::{SeatClient, UnixSeatClient, default_seat_socket_path};
pub(crate) use plugged_in_session::HostSourceMode;
use plugged_in_session::{
    CursorUpdate, HostPifsManagerConfig, IncomingPifsEvent, LazyOfferClosure,
    PIFS_DEFAULT_MAX_QUOTA_BYTES, PifsReceiverManager, PifsTransferProgress, PinnedViewerHandle,
    PinnedViewerTransport, ScreenShareHandle, ScreenShareHost, TelemetryHub, ViewerFileDropOutcome,
    WaterfallSnapshot,
};
use rune::{
    AppHandle, ColorScheme, Live, Mods, NativeSurface, PhysicalKeyCode, PointerButtonEvent,
    PointerMode, TextEdit, Tx,
};

#[cfg(target_os = "macos")]
use crate::capture::MacTapController;
use crate::capture::{
    CAPTURE_HUD_TTL_US, HUD_INPUT_RELEASED, RelativeMouseAccumulator, RtTapBridge,
    WAKE_KEY_AUTO_LOCK, WAKE_KEY_CAPTURE_HUD, pointer_button_to_wire,
};
use crate::io_fabric_worker::IoFabricWorkerHandle;
use crate::link_hud::{FlightBundleSnapshot, LinkRoute, WaterfallHud};
use crate::receiver::{
    EXIT_TEARDOWN_BUDGET, ExitStep, ExitTeardown, PreparedSeatScreenViewer, RuneScreenShareHost,
    ViewerExit, ViewerScope, run_exit_teardown,
};
use plugged_in_desktop_io_fabric::{
    FocusSync, FocusSyncTarget, IoFabricAction, IoFabricPanelState, ScreenShareAudioCoordinator,
};
use plugged_in_desktop_surface::geometry::{fit_rect, local_to_stream_norm};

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
    /// The session is being re-established: an automatic recovery attempt, or a manual
    /// reconnect the signalling owner is working on. Details are in [`ReconnectUiState`].
    /// Nothing is forwarded to the host while it lasts.
    Reconnecting,
    /// The peer went away and nothing is trying to bring it back. The viewer shows why and
    /// offers a manual reconnect. Nothing is forwarded to the host.
    Disconnected,
}

impl ConnectionStatus {
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Waiting => "Waiting for peer",
            Self::Live => "Live",
            Self::IdleSkipping => "Idle · screen unchanged",
            Self::Degraded => "Recovering lost packets",
            Self::Reconnecting => "Reconnecting",
            Self::Disconnected => "Disconnected",
        }
    }

    /// `true` while no key, button, pointer move or scroll may reach the host: the session is
    /// gone (`Disconnected`) or not usable yet (`Reconnecting`).
    #[must_use]
    pub(crate) const fn blocks_input(self) -> bool {
        matches!(self, Self::Reconnecting | Self::Disconnected)
    }

    /// `true` while a stream is attached and the viewer canvas shows it.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn has_stream(self) -> bool {
        matches!(self, Self::Live | Self::IdleSkipping | Self::Degraded)
    }
}

/// Reason shown when a manual reconnect is asked for with no signalling owner registered.
/// This app never re-uses an old `ViewerSessionGrant` or binding token to reconnect.
pub(crate) const STANDALONE_RECONNECT_REASON: &str =
    "Reconnect requires fresh authorization from the signaling coordinator";

/// Reason shown when a manual reconnect is asked for in the CLI harness. Its viewer listens
/// for the peer and dials nothing, so the peer has to come back by itself. The `--host`
/// target is outgoing sharing to some other machine and is never redialled for this.
pub(crate) const HARNESS_RECONNECT_REASON: &str = "The CLI harness viewer only listens for its peer and dials nothing. Start screen sharing on the peer again to reconnect.";

/// Reason given to a signalling owner that presents a viewer for a reconnect request which
/// is no longer the one in flight.
pub(crate) const OBSOLETE_RECONNECT_REASON: &str = "Reconnect request is no longer active: it was dismissed, stopped, or overtaken by another screen session";

/// What the signalling owner is told when the user asks to reconnect a lost screen session.
///
/// It names the session that was lost and nothing else. It carries no `ViewerSessionGrant`,
/// no `session_binding_token` and no key material: the owner has to run a new
/// `PrepareScreenViewer` -> signalling -> `CommitScreenViewer` round and present the new grant
/// through [`SessionHandle::attach_pinned_viewer_for_reconnect`] or
/// [`SessionHandle::commit_seat_screen_viewer_for_reconnect`], before its handler returns.
/// Those two refuse a request that was dismissed, stopped or overtaken in the meantime, and
/// leave the installed viewer alone.
#[allow(
    dead_code,
    reason = "read by the signalling owner (none lives in this binary yet)"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReconnectRequest {
    /// Which click this is. A result is applied only while its request is still the one in
    /// flight (see [`ViewerState::finish_manual_reconnect`]).
    pub(crate) request_seq: u64,
    pub(crate) peer_label: Option<String>,
    pub(crate) peer_addr: Option<SocketAddr>,
    /// Why the previous session ended, as it was shown to the user.
    pub(crate) reason: Option<String>,
}

/// The signalling owner's reconnect entry point. `Ok(())` means it obtained fresh
/// authorisation and attached the new viewer for this request (see [`ReconnectRequest`]).
/// `Err` carries the reason shown to the user. A viewer presented for the request after the
/// handler has returned is refused.
pub(crate) type ReconnectHandler =
    Arc<dyn Fn(&ReconnectRequest) -> Result<(), String> + Send + Sync>;

/// Where a manual reconnect goes (see [`SessionHandle::reconnect_route`]).
#[derive(Clone)]
pub(crate) enum ReconnectRoute {
    /// A signalling owner is registered: it gets a fresh `ViewerSessionGrant`.
    Owner(ReconnectHandler),
    /// The explicit CLI harness session. Its viewer listens for the peer and has nothing to
    /// dial, so the user is told that the peer has to reconnect. Outgoing `--host` sharing is
    /// left alone.
    Harness,
    /// Production seat mode with no signalling owner registered. Nothing here may create
    /// authority, so the seat status is refreshed and the user is told what is missing.
    Standalone,
}

/// How one manual reconnect ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReconnectOutcome {
    /// Fresh authorisation was obtained and the new viewer was attached. The new session
    /// reports its own progress from here on.
    Started,
    /// Nothing was started. The reason is shown on the disconnect card.
    Refused(String),
}

/// What the viewer shows about a lost session and the attempts to bring it back.
///
/// Display state only. It never holds a `ViewerSessionGrant`, a `session_binding_token` or
/// anything else that could be replayed to the host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ReconnectUiState {
    /// Attempt that is running or ran last. Counts from one.
    pub(crate) attempt: u32,
    /// Attempts the automatic recovery will make. Zero when no limit is known (manual).
    pub(crate) max_attempts: u32,
    /// Delay until the next automatic attempt, when one is scheduled.
    pub(crate) next_retry_ms: Option<u64>,
    /// Why the session ended, or why the last reconnect did not start.
    pub(crate) reason: Option<String>,
    pub(crate) last_peer_label: Option<String>,
    pub(crate) last_peer_addr: Option<SocketAddr>,
    /// A manual reconnect was sent and its result has not come back.
    pub(crate) in_flight: bool,
    /// The Reconnect button may be offered.
    pub(crate) can_manual_reconnect: bool,
    /// Number of the manual request in flight, or of the last one. It only grows, so a late
    /// result of an earlier or dismissed request is recognised and dropped.
    request_seq: u64,
    /// The user dismissed the lost session, or stopped it, and no new session has begun.
    /// See [`Self::is_dismissed`].
    dismissed: bool,
    /// The notice that said the peer went away, exactly as it was put in
    /// [`ViewerState::notice`]. A fresh connection clears the notice only while it still is
    /// this one.
    disconnect_notice: Option<String>,
}

impl ReconnectUiState {
    /// Number of the manual request in flight, or of the last one (test observation only).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn request_seq(&self) -> u64 {
        self.request_seq
    }

    /// The user dismissed the lost session, or stopped it, and no new session has begun
    /// since. Until a peer connects or a new viewer starts, nothing that the old session
    /// still delivers (its terminal disconnect, a late recovery report, a trailing stats
    /// tick) brings back its card, its notice or its stream.
    #[must_use]
    pub(crate) fn is_dismissed(&self) -> bool {
        self.dismissed
    }

    /// Whether `notice` duplicates the disconnect notice already represented by the card.
    #[must_use]
    pub(crate) fn is_disconnect_notice(&self, notice: &str) -> bool {
        self.disconnect_notice.as_deref() == Some(notice) || self.reason.as_deref() == Some(notice)
    }

    /// Forget everything shown. `request_seq` moves on, so the result of a request that is
    /// still in flight changes nothing when it comes back.
    fn clear(&mut self) {
        *self = Self {
            request_seq: self.request_seq.wrapping_add(1),
            ..Self::default()
        };
    }

    /// A viewer start reset the stream state. A manual reconnect that is in flight keeps
    /// waiting for its result. The details of the session that ended are dropped.
    fn on_viewer_reset(&mut self) {
        self.attempt = 0;
        self.max_attempts = 0;
        self.next_retry_ms = None;
        self.reason = None;
        self.can_manual_reconnect = false;
        if !self.in_flight {
            self.last_peer_label = None;
            self.last_peer_addr = None;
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
        let changed = !self.visible
            || Self::quantize_norm(self.norm_x) != Self::quantize_norm(norm_x)
            || Self::quantize_norm(self.norm_y) != Self::quantize_norm(norm_y);
        if changed {
            self.local_override_until_us = now_us.saturating_add(LOCAL_CURSOR_AUTHORITY_US);
        }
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

    /// The local pointer stopped and its position authority ran out: hand the cursor back to
    /// the last remote `PICR` snapshot, which [`Self::apply_remote`] kept while it could not
    /// apply it. Without this a pointer that stops moving leaves the overlay where the local
    /// prediction put it until the next `PICR` packet, which never comes while the host
    /// cursor rests.
    ///
    /// Does nothing while the authority window is open or when none is armed. Returns `true`
    /// only when the visible cursor changed (quantized position or visibility).
    pub(crate) fn reconcile_local_override(&mut self, now_us: u64) -> bool {
        if self.local_override_until_us == 0 || now_us < self.local_override_until_us {
            return false;
        }
        self.local_override_until_us = 0;
        if !self.owner.picr_renders_overlay() {
            return std::mem::replace(&mut self.visible, false);
        }
        let changed = self.visible != self.remote_visible
            || Self::quantize_norm(self.norm_x) != Self::quantize_norm(self.remote_norm_x)
            || Self::quantize_norm(self.norm_y) != Self::quantize_norm(self.remote_norm_y);
        self.visible = self.remote_visible;
        self.norm_x = self.remote_norm_x;
        self.norm_y = self.remote_norm_y;
        changed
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
    pub(crate) present_ms: f64,
    pub(crate) zero_copy: bool,
    pub(crate) used_nv12_renderer: bool,
    pub(crate) frames_rendered: u64,
    pub(crate) gpu_confirmed_frames: u64,
    pub(crate) recovery_epoch: u64,
    pub(crate) recovery_confirmed_frames: u64,
    pub(crate) fec_recovered: u64,
    pub(crate) fec_group_size: usize,
    pub(crate) needs_keyframe: bool,
    pub(crate) push_frame_errors: u64,
    pub(crate) consecutive_push_frame_errors: u64,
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
            present_ms: 0.0,
            zero_copy: false,
            used_nv12_renderer: false,
            frames_rendered: 0,
            gpu_confirmed_frames: 0,
            recovery_epoch: 0,
            recovery_confirmed_frames: 0,
            fec_recovered: 0,
            fec_group_size: 0,
            needs_keyframe: false,
            push_frame_errors: 0,
            consecutive_push_frame_errors: 0,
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

impl TopologyState {
    /// Live initial topology before `plugged-in-agent` or a peer reports display geometry.
    #[must_use]
    pub(crate) fn live() -> Self {
        Self {
            local_name: "Local seat".into(),
            remote_name: "No remote peer".into(),
            local_topology: DisplayTopology {
                generation: 0,
                displays: Vec::new(),
            },
            remote_topology: DisplayTopology {
                generation: 0,
                displays: Vec::new(),
            },
            seam_edge: Edge::Right,
            virtual_display_active: false,
            virtual_display_supported: cfg!(any(target_os = "macos", target_os = "linux")),
            remote_offset_px: [0.0, 0.0],
        }
    }
}

/// Probe local OS permissions and refine Linux X11/headless Accessibility reporting so
/// environments without `/dev/uinput` write access or a Wayland session never falsely
/// report Accessibility as `Allowed`.
#[must_use]
pub(crate) fn probe_local_permissions() -> PermissionReport {
    let report = plugged_in_platform::probe_permissions();
    #[cfg(target_os = "linux")]
    {
        let has_uinput = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .is_ok();
        let has_wayland = std::env::var("XDG_SESSION_TYPE")
            .is_ok_and(|v| v.eq_ignore_ascii_case("wayland"))
            && std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| !v.trim().is_empty());
        refine_linux_accessibility_status(report, has_uinput, has_wayland)
    }
    #[cfg(not(target_os = "linux"))]
    {
        report
    }
}

#[cfg_attr(
    not(any(test, target_os = "linux")),
    allow(dead_code, reason = "Linux-only helper exercised in tests")
)]
#[must_use]
pub(crate) fn refine_linux_accessibility_status(
    mut report: PermissionReport,
    has_uinput_access: bool,
    has_wayland_session: bool,
) -> PermissionReport {
    if !has_uinput_access && !has_wayland_session {
        for entry in &mut report.entries {
            if entry.kind == PermissionKind::Accessibility
                && entry.status == PermissionStatus::Granted
            {
                entry.status = PermissionStatus::Missing;
                entry.detail = "No /dev/uinput write access or active Wayland RemoteDesktop portal session detected on this X11/headless session.".into();
            }
        }
    }
    report
}

/// Strip raw Rust OS error suffixes like ` (os error 2)` from user-facing messages.
#[must_use]
pub(crate) fn clean_error_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(idx) = trimmed.rfind(" (os error ")
        && trimmed.ends_with(')')
        && trimmed[idx + 11..trimmed.len() - 1]
            .chars()
            .all(|c| c.is_ascii_digit())
    {
        return trimmed[..idx].trim().to_owned();
    }
    trimmed.to_owned()
}

/// Pending placeholder permission report shown briefly on live cold start until the
/// background `plugged-in-perms-init` probe or `seat.sock` reports authoritative status.
#[must_use]
pub(crate) fn pending_permission_report() -> PermissionReport {
    PermissionReport {
        os_label: std::env::consts::OS.into(),
        app_bundle_path: None,
        responsible_app: "Plugged-In".into(),
        entries: Vec::new(),
    }
}

/// Deterministic fixture [`PermissionReport`] for headless scenes & tests (no OS probes).
#[must_use]
pub(crate) fn fixture_permission_report(
    accessibility: PermissionStatus,
    screen_recording: PermissionStatus,
    full_disk: PermissionStatus,
) -> PermissionReport {
    let screen_missing_detail = if cfg!(target_os = "macos") {
        "Enable Plugged-In Agent.app in Privacy & Security -> Screen & System Audio Recording, then click Relaunch app."
    } else {
        "Enable screen capture permission for Plugged-In Agent in your desktop environment settings."
    };
    let fda_missing_detail = if cfg!(target_os = "macos") {
        "Optional now — prepared for VM disk images & backups. Click Reveal Agent in Finder and drag Plugged-In Agent.app into Privacy & Security -> Full Disk Access."
    } else {
        "Optional now — prepared for VM disk images & backups."
    };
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
                    screen_missing_detail
                },
            ),
            PermissionEntry::new(
                PermissionKind::FullDiskAccess,
                full_disk,
                if full_disk.is_granted() {
                    "Granted via Privacy & Security -> Full Disk Access."
                } else {
                    fda_missing_detail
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

/// Default client-side keyboard translation profile for this viewer platform:
/// macOS viewers default to `MacToLinux`; Linux/other viewers default to 1:1 `Physical`.
#[must_use]
pub(crate) const fn default_keyboard_profile() -> KeyboardProfile {
    if cfg!(target_os = "macos") {
        KeyboardProfile::MacToLinux
    } else {
        KeyboardProfile::Physical
    }
}

/// Wire discriminant for [`CursorShape`] clamped into `u8` for `plugged-in-desktop-surface`.
#[inline]
const fn cursor_shape_code(shape: CursorShape) -> u8 {
    let raw = shape.as_u16();
    if raw <= u8::MAX as u16 {
        raw as u8
    } else {
        u8::MAX
    }
}

/// `true` for the eight USB HID modifier usages (left/right Ctrl, Shift, Alt, GUI).
const fn is_modifier_hid(code: u16) -> bool {
    code >= hid::KEY_LEFT_CTRL as u16 && code <= hid::KEY_RIGHT_GUI as u16
}

/// Bit of one modifier usage in [`RemoteHeld::confirmed`]: bit 0 is Left Ctrl, bit 7 Right
/// GUI. `code` must be a modifier usage.
const fn modifier_bit(code: u16) -> u8 {
    1 << (code - hid::KEY_LEFT_CTRL as u16)
}

/// Family of one modifier usage, as a [`modifier_families`] bit. The left and right key of a
/// pair share it. `code` must be a modifier usage.
const fn modifier_family(code: u16) -> u8 {
    1 << ((code - hid::KEY_LEFT_CTRL as u16) % 4)
}

/// The modifier families a `Modifiers` snapshot reports down, one bit each in HID order:
/// Ctrl, Shift, Alt, GUI. GUI is `logo` (Command on macOS, Super elsewhere). `cmd` is not a
/// key of its own: it repeats `logo` on macOS and `ctrl` elsewhere.
const fn modifier_families(mods: Mods) -> u8 {
    (mods.ctrl as u8)
        | ((mods.shift as u8) << 1)
        | ((mods.alt as u8) << 2)
        | ((mods.logo as u8) << 3)
}

/// Keys and buttons this viewer has pressed on the remote host and not released yet.
///
/// Every forwarded `KeyDown` and button press is recorded here. A release goes out only for
/// something the host really holds, so a `ReleaseAll` is never followed by a stray `KeyUp` and
/// a key the host never saw go down is never released.
#[derive(Debug, Default)]
pub(crate) struct RemoteHeld {
    /// HID usages that are down on the host.
    keys: Vec<u16>,
    /// Modifiers that are still down on this keyboard but that a local shortcut released on the
    /// host. They go down again in front of the next forwarded key, and are dropped silently
    /// when the key comes up here.
    parked: Vec<u16>,
    /// The primary mouse button is down on the host.
    button: bool,
    /// Modifier families down in the last `Modifiers` snapshot (see [`modifier_families`]).
    families_down: u8,
    /// Modifier usages (see [`modifier_bit`]) known to belong to their HID family on this
    /// keyboard: their press raised that family in a snapshot, or the family was already
    /// down. Only these are reconciled against a snapshot.
    confirmed: u8,
    /// The modifier that went down last, until the snapshot that follows its press.
    last_modifier: Option<u16>,
}

impl RemoteHeld {
    /// The host holds at least one key or button.
    #[must_use]
    pub(crate) fn any(&self) -> bool {
        self.button || !self.keys.is_empty()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn key_down(&self, code: u16) -> bool {
        self.keys.contains(&code)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn button_down(&self) -> bool {
        self.button
    }

    /// Nothing is held any more and nothing is known about this keyboard (focus loss, tab
    /// switch, disconnect).
    fn clear(&mut self) {
        self.keys.clear();
        self.parked.clear();
        self.button = false;
        self.families_down = 0;
        self.confirmed = 0;
        self.last_modifier = None;
    }

    /// A key went down on the host for the first time. A modifier waits for the snapshot
    /// that follows its press. Until then it counts as one of its family only when that
    /// family is already down, which is the other key of the pair.
    fn note_key_down(&mut self, code: u16) {
        if !is_modifier_hid(code) {
            return;
        }
        self.last_modifier = Some(code);
        self.confirmed &= !modifier_bit(code);
        if self.families_down & modifier_family(code) != 0 {
            self.confirmed |= modifier_bit(code);
        }
    }

    /// The host released everything, but this window keeps the keyboard: remember the
    /// modifiers that are still physically down.
    fn park_modifiers(&mut self) {
        self.button = false;
        for code in self.keys.drain(..) {
            if is_modifier_hid(code) && !self.parked.contains(&code) {
                self.parked.push(code);
            }
        }
    }
}

/// What the viewer put on the input wire, in order (test observation only).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireInput {
    Event {
        kind: InputKind,
        code: u16,
        val_a: i32,
        val_b: i32,
    },
    ReleaseAll,
}

#[cfg(test)]
impl WireInput {
    pub(crate) const fn key_down(code: u16) -> Self {
        Self::Event {
            kind: InputKind::KeyDown,
            code,
            val_a: 1,
            val_b: 0,
        }
    }

    pub(crate) const fn key_up(code: u16) -> Self {
        Self::Event {
            kind: InputKind::KeyUp,
            code,
            val_a: 0,
            val_b: 0,
        }
    }

    pub(crate) const fn button(pressed: bool) -> Self {
        Self::Event {
            kind: InputKind::MouseButton,
            code: 0,
            val_a: pressed as i32,
            val_b: 0,
        }
    }

    pub(crate) const fn is_pointer_position(&self) -> bool {
        matches!(
            self,
            Self::Event {
                kind: InputKind::MouseAbs,
                ..
            }
        )
    }
}

/// Commands dispatched from Rune UI callbacks to the session + `seat.sock` adapter.
#[derive(Debug)]
pub(crate) enum SessionCommand {
    ForwardInput(InputEvent),
    /// Ungated redundant `ReleaseAll` burst (used on `FocusLost`, forwarding-off, quit).
    ReleaseAllNow,
    /// Ungated `ReleaseAll` burst for one viewer only: the pinned viewer of this generation
    /// while it is the one installed, or the CLI harness session for `None`. Sent by queued
    /// updates of a viewer (stats, recovery, disconnect), which may run after that viewer
    /// was replaced. It never reaches the replacement.
    ReleaseAllFor(Option<u64>),
    ForceKeyframe,
    SetQualityPreset(QualityPreset),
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
    /// The user asked to reconnect a lost screen session. Routed to the registered signalling
    /// owner, which gets a fresh `ViewerSessionGrant`. With none, the user is told what is
    /// missing: the CLI harness says that its peer has to reconnect, and production seat mode
    /// refreshes the seat status and says that fresh authorisation is needed. No old grant or
    /// binding token is ever sent again, and no outgoing `--host` sharing is started.
    ManualReconnect {
        request: ReconnectRequest,
    },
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
    /// Run the bounded exit teardown ([`SessionHandle::teardown`]): release held inputs, stop
    /// the viewer's `seat.sock` lease, shut down the pinned viewer and the harness session.
    Shutdown,
    RequestPermission(PermissionKind),
    RevealAgentInFinder,
    RelaunchApp,
}

#[must_use]
struct SeatPollGuard {
    shutdown: Arc<AtomicBool>,
    poll_stop: Arc<WanHudStop>,
}

impl SeatPollGuard {
    /// Stop the `seat.sock` poller and the WAN HUD ticker immediately.
    fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.poll_stop.stop();
    }

    fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    fn set_diagnostics_active(&self, active: bool) {
        self.poll_stop.set_diagnostics_active(active);
    }
}

impl Drop for SeatPollGuard {
    fn drop(&mut self) {
        self.stop();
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

#[derive(Default)]
struct WanHudState {
    stopped: bool,
    diagnostics_active: bool,
    wake_gen: u64,
}

/// Stop and rate-gate latch for a WAN HUD ticker or `seat.sock` poller thread.
#[derive(Default)]
pub(crate) struct WanHudStop {
    state: Mutex<WanHudState>,
    changed: Condvar,
    #[cfg(test)]
    exited: Mutex<bool>,
    #[cfg(test)]
    exited_changed: Condvar,
}

impl WanHudStop {
    pub(crate) fn stop(&self) {
        let mut st = lock_or_recover(&self.state);
        if !st.stopped {
            st.stopped = true;
            st.wake_gen = st.wake_gen.wrapping_add(1);
            drop(st);
            self.changed.notify_all();
        }
    }

    #[must_use]
    pub(crate) fn is_stopped(&self) -> bool {
        lock_or_recover(&self.state).stopped
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_diagnostics_active(&self) -> bool {
        lock_or_recover(&self.state).diagnostics_active
    }

    /// Update whether HUD/waterfall diagnostics need 10 Hz sampling; wakes immediately on change.
    pub(crate) fn set_diagnostics_active(&self, active: bool) {
        let mut st = lock_or_recover(&self.state);
        if st.diagnostics_active != active {
            st.diagnostics_active = active;
            st.wake_gen = st.wake_gen.wrapping_add(1);
            drop(st);
            self.changed.notify_all();
        }
    }

    /// Block up to `timeout` waiting for stop; returns `true` if stopped.
    #[must_use]
    pub(crate) fn wait_timeout(&self, timeout: Duration) -> bool {
        let st = lock_or_recover(&self.state);
        if st.stopped {
            return true;
        }
        let (guard, _) = self
            .changed
            .wait_timeout_while(st, timeout, |s| !s.stopped)
            .unwrap_or_else(PoisonError::into_inner);
        guard.stopped
    }

    /// Block up to `active_timeout` (when diagnostics are active) or `idle_timeout` (when hidden),
    /// choosing the timeout and snapshotting `wake_gen` under one mutex acquisition so a toggle
    /// can never slip between reading the mode and entering `Condvar::wait_timeout_while`.
    /// Returns `(stopped, woke_for_diagnostics_change, diagnostics_active)`.
    #[must_use]
    pub(crate) fn wait_timeout_or_wake(
        &self,
        active_timeout: Duration,
        idle_timeout: Duration,
    ) -> (bool, bool, bool) {
        let st = lock_or_recover(&self.state);
        if st.stopped {
            return (true, false, st.diagnostics_active);
        }
        let timeout = if st.diagnostics_active {
            active_timeout
        } else {
            idle_timeout
        };
        let wake_gen = st.wake_gen;
        let (guard, _) = self
            .changed
            .wait_timeout_while(st, timeout, |s| !s.stopped && s.wake_gen == wake_gen)
            .unwrap_or_else(PoisonError::into_inner);
        let woke = !guard.stopped && guard.wake_gen != wake_gen;
        (guard.stopped, woke, guard.diagnostics_active)
    }

    pub(crate) fn mark_exited(&self) {
        #[cfg(test)]
        {
            *lock_or_recover(&self.exited) = true;
            self.exited_changed.notify_all();
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn wait_exited(&self, timeout: Duration) -> bool {
        let exited = lock_or_recover(&self.exited);
        if *exited {
            return true;
        }
        let (guard, _) = self
            .exited_changed
            .wait_timeout_while(exited, timeout, |done| !*done)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_exited(&self) -> bool {
        *lock_or_recover(&self.exited)
    }
}

/// Ensures an [`ActiveViewer`]'s 10 Hz WAN HUD ticker stops on drop even if not stopped earlier.
#[must_use]
struct WanHudGuard(Arc<WanHudStop>);

impl Drop for WanHudGuard {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// What the idle cursor worker does next (see [`IdleCursorSchedule::step`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdleCursorStep {
    /// No deadline is armed: wait until one is.
    Idle,
    /// A deadline is armed and not due: sleep this long, then look again.
    Sleep(Duration),
    /// The deadline was due and is now claimed: reconcile the cursor.
    Fire,
}

/// One coalesced deadline for a viewer's idle cursor reconciliation, and the stop latch of
/// the worker that waits for it.
///
/// Each local pointer move pushes the deadline to the end of its
/// [`LOCAL_CURSOR_AUTHORITY_US`] window with one atomic swap. The worker sleeps until the
/// deadline, reads it again, and only reconciles a deadline that is still the one it read.
/// With no deadline armed it waits on the condvar and does not poll.
#[derive(Default)]
pub(crate) struct IdleCursorSchedule {
    /// Monotonic time (us) the pending reconciliation is due. Zero when none is pending.
    deadline_us: AtomicU64,
    stopped: Mutex<bool>,
    changed: Condvar,
    #[cfg(test)]
    exited: Mutex<bool>,
    #[cfg(test)]
    exited_changed: Condvar,
}

impl IdleCursorSchedule {
    /// Arm the deadline, or move an armed one. Lock-free while a deadline is already armed,
    /// which is every pointer move but the first after a rest.
    pub(crate) fn arm(&self, deadline_us: u64) {
        // Zero means "none pending".
        let deadline_us = deadline_us.max(1);
        let previous = self.deadline_us.swap(deadline_us, Ordering::AcqRel);
        if previous == 0 || deadline_us < previous {
            // The worker waits with no timeout, or one that is now too long. Take the lock so
            // the wake cannot fall between its look at the deadline and its wait.
            let _stopped = lock_or_recover(&self.stopped);
            self.changed.notify_all();
        }
    }

    /// The armed deadline (us), or zero.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn deadline_us(&self) -> u64 {
        self.deadline_us.load(Ordering::Acquire)
    }

    /// Take `deadline_us` if it is still the armed one. A pointer move that pushed the
    /// deadline in the meantime makes this fail, and the pushed deadline stays armed.
    fn claim(&self, deadline_us: u64) -> bool {
        self.deadline_us
            .compare_exchange(deadline_us, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Decide what the worker does at `now_us`.
    ///
    /// A due deadline is claimed with a compare-and-swap. When that loses to a pointer move
    /// the deadline is read again, so the move is answered with a sleep to its new deadline
    /// and never with `Idle`: the wake for it is not lost.
    #[must_use]
    pub(crate) fn step(&self, now_us: u64) -> IdleCursorStep {
        loop {
            let deadline_us = self.deadline_us.load(Ordering::Acquire);
            if deadline_us == 0 {
                return IdleCursorStep::Idle;
            }
            if now_us < deadline_us {
                return IdleCursorStep::Sleep(Duration::from_micros(deadline_us - now_us));
            }
            if self.claim(deadline_us) {
                return IdleCursorStep::Fire;
            }
        }
    }

    /// Worker loop: call `fire` once for each deadline that comes due, until [`Self::stop`].
    /// `fire` runs with no lock held.
    pub(crate) fn run(&self, now_us: impl Fn() -> u64, mut fire: impl FnMut()) {
        let mut stopped = lock_or_recover(&self.stopped);
        while !*stopped {
            match self.step(now_us()) {
                IdleCursorStep::Idle => {
                    stopped = self
                        .changed
                        .wait(stopped)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                IdleCursorStep::Sleep(wait) => {
                    stopped = self
                        .changed
                        .wait_timeout(stopped, wait)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
                IdleCursorStep::Fire => {
                    drop(stopped);
                    fire();
                    stopped = lock_or_recover(&self.stopped);
                }
            }
        }
    }

    /// End the worker at once, whatever it waits for. A deadline that was armed is dropped.
    pub(crate) fn stop(&self) {
        let mut stopped = lock_or_recover(&self.stopped);
        if !*stopped {
            *stopped = true;
            self.deadline_us.store(0, Ordering::Release);
            self.changed.notify_all();
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_stopped(&self) -> bool {
        *lock_or_recover(&self.stopped)
    }

    pub(crate) fn mark_exited(&self) {
        #[cfg(test)]
        {
            *lock_or_recover(&self.exited) = true;
            self.exited_changed.notify_all();
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn wait_exited(&self, timeout: Duration) -> bool {
        let exited = lock_or_recover(&self.exited);
        if *exited {
            return true;
        }
        let (guard, _) = self
            .exited_changed
            .wait_timeout_while(exited, timeout, |done| !*done)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }
}

/// Stops an idle cursor worker when its owner (an [`ActiveViewer`], or the last clone of the
/// harness [`SessionHandle`]) is dropped, even if it was not stopped earlier.
#[must_use]
pub(crate) struct IdleCursorGuard(Arc<IdleCursorSchedule>);

impl IdleCursorGuard {
    pub(crate) fn new(schedule: Arc<IdleCursorSchedule>) -> Self {
        Self(schedule)
    }
}

impl Drop for IdleCursorGuard {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Off-thread lease-release callback (`stop_screen_session(Some(sid))` + optional status refresh).
pub(crate) type ScreenLeaseStopper =
    Arc<dyn Fn(String) -> Result<(String, Option<SeatDescriptor>), String> + Send + Sync>;

type DisconnectCallback = Box<dyn Fn(SocketAddr, Option<String>) + Send + Sync>;

#[cfg(test)]
type TestHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
type BeforeInstallHook = Arc<dyn Fn(&PinnedViewerHandle) + Send + Sync>;

/// Build a [`ScreenLeaseStopper`] backed by any [`SeatClient`].
pub(crate) fn seat_client_lease_stopper<C: SeatClient + 'static>(client: C) -> ScreenLeaseStopper {
    Arc::new(move |session_id: String| {
        let msg = client
            .stop_screen_session(Some(session_id))
            .map_err(|err| err.to_string())?;
        let refreshed = client.status().ok();
        Ok((msg, refreshed))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisconnectCleanupOutcome {
    Pending,
    Done,
    Failed,
}

/// Per-disconnect completion signal registered under `viewer_lifecycle` when a disconnect removes
/// a viewer (or claims a lease stop) and settled when its off-thread lease-stop worker finishes,
/// fails, panics, or fails to spawn.
struct DisconnectCleanupHandle {
    outcome: Mutex<DisconnectCleanupOutcome>,
    changed: Condvar,
}

impl Default for DisconnectCleanupHandle {
    fn default() -> Self {
        Self {
            outcome: Mutex::new(DisconnectCleanupOutcome::Pending),
            changed: Condvar::new(),
        }
    }
}

impl DisconnectCleanupHandle {
    fn settle(&self, outcome: DisconnectCleanupOutcome) {
        let mut slot = lock_or_recover(&self.outcome);
        if *slot == DisconnectCleanupOutcome::Pending {
            *slot = outcome;
            self.changed.notify_all();
        }
    }

    fn wait_until(&self, deadline: Instant) -> ExitStep {
        let mut slot = lock_or_recover(&self.outcome);
        while *slot == DisconnectCleanupOutcome::Pending {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return ExitStep::TimedOut;
            }
            slot = self
                .changed
                .wait_timeout(slot, remaining)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        match *slot {
            DisconnectCleanupOutcome::Done => ExitStep::Done,
            DisconnectCleanupOutcome::Failed => ExitStep::Failed,
            DisconnectCleanupOutcome::Pending => ExitStep::TimedOut,
        }
    }
}

/// RAII guard owning one [`DisconnectCleanupHandle`].
///
/// Registered under `viewer_lifecycle` and transferred into the off-thread lease-stop worker.
/// Calling [`Self::finish`] settles the handle explicitly; dropping without finishing (failed
/// thread spawn or worker panic) settles it as [`DisconnectCleanupOutcome::Failed`] and removes
/// it from `viewer_lifecycle`.
#[must_use]
struct DisconnectCleanupGuard {
    lifecycle: Arc<Mutex<ViewerLifecycle>>,
    handle: Arc<DisconnectCleanupHandle>,
    settled: bool,
}

impl DisconnectCleanupGuard {
    fn finish(mut self, ok: bool) {
        let outcome = if ok {
            DisconnectCleanupOutcome::Done
        } else {
            DisconnectCleanupOutcome::Failed
        };
        self.settle_and_remove(outcome);
    }

    fn settle_and_remove(&mut self, outcome: DisconnectCleanupOutcome) {
        if self.settled {
            return;
        }
        self.settled = true;
        self.handle.settle(outcome);
        let mut state = lock_or_recover(&self.lifecycle);
        state
            .pending_disconnects
            .retain(|entry| !Arc::ptr_eq(entry, &self.handle));
    }
}

impl Drop for DisconnectCleanupGuard {
    fn drop(&mut self) {
        self.settle_and_remove(DisconnectCleanupOutcome::Failed);
    }
}

fn merge_exit_step(a: ExitStep, b: ExitStep) -> ExitStep {
    match (a, b) {
        (ExitStep::TimedOut, _) | (_, ExitStep::TimedOut) => ExitStep::TimedOut,
        (ExitStep::Failed, _) | (_, ExitStep::Failed) => ExitStep::Failed,
        (ExitStep::Done, _) | (_, ExitStep::Done) => ExitStep::Done,
        (ExitStep::Skipped, ExitStep::Skipped) => ExitStep::Skipped,
    }
}

fn wait_for_disconnects(pending: &[Arc<DisconnectCleanupHandle>], deadline: Instant) -> ExitStep {
    let mut combined = ExitStep::Skipped;
    for handle in pending {
        combined = merge_exit_step(combined, handle.wait_until(deadline));
    }
    combined
}

/// Weakly-bound disconnect handler for a pinned viewer.
///
/// Holds only a [`Weak`] reference to `pinned_viewer` so dropping a [`ScopedViewer`] on the
/// `plugged-in-pinned-viewer` OS thread can NEVER own the final `Arc<ActiveViewer>` and
/// self-join.
struct DisconnectContext {
    pinned_viewer: Weak<ArcSwapOption<ActiveViewer>>,
    pinned_viewer_handle: Weak<ArcSwapOption<PinnedViewerHandle>>,
    viewer_lifecycle: Arc<Mutex<ViewerLifecycle>>,
    viewer_generation: Arc<AtomicU64>,
    fallback_surface: NativeSurface,
    lease_stopper: Option<ScreenLeaseStopper>,
    lease_stop_claimed: Arc<AtomicBool>,
    app: AppHandle<ViewerState>,
    #[cfg(test)]
    before_spawn_hook: Option<TestHook>,
    #[cfg(test)]
    fail_spawn: Arc<AtomicBool>,
}

fn append_disconnect_lease_warning(
    app: &AppHandle<ViewerState>,
    current: Arc<AtomicU64>,
    disconnected_generation: u64,
    addr: SocketAddr,
    suffix: String,
) {
    app.update_if(move |st, _tx| {
        if current.load(Ordering::Acquire) != disconnected_generation {
            return false;
        }
        // The warning extends the disconnect notice. It stays the disconnect notice, so the
        // next connection still clears it.
        let extends_disconnect_notice = st.notice.is_some()
            && st.notice.as_deref() == st.reconnect.disconnect_notice.as_deref();
        match st.notice.take() {
            Some(existing) if existing.contains(&suffix) => {
                st.notice = Some(existing);
                false
            }
            Some(mut existing) => {
                existing.push_str(&suffix);
                if extends_disconnect_notice {
                    st.show_disconnect_notice(existing);
                } else {
                    st.notice = Some(existing);
                }
                true
            }
            None => {
                st.show_disconnect_notice(format!("Screen peer disconnected ({addr}){suffix}"));
                true
            }
        }
    });
}

impl DisconnectContext {
    #[expect(
        clippy::disallowed_methods,
        reason = "home(state::DisconnectContext::spawn_lease_stop_worker): `plugged-in-disconnect-seat-stop` worker whose join handle the disconnect cleanup owns"
    )]
    fn spawn_lease_stop_worker(
        &self,
        f: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        #[cfg(test)]
        if self.fail_spawn.load(Ordering::Acquire) {
            return Err(std::io::Error::other(
                "injected disconnect lease-stop spawn failure",
            ));
        }
        std::thread::Builder::new()
            .name("plugged-in-disconnect-seat-stop".into())
            .spawn(f)
    }

    fn on_peer_disconnected(
        &self,
        generation: u64,
        session_id: &str,
        sink: &RuneScreenShareHost,
        addr: SocketAddr,
        reason: Option<String>,
    ) {
        // Fence against stale generations and app exit under `viewer_lifecycle`, advancing
        // `viewer_generation` atomically and registering any pending disconnect cleanup handle
        // before releasing the lock. Any concurrent startup for `generation` will see
        // `!host.active()` and refuse install; any exit teardown that runs afterwards will see
        // our `DisconnectCleanupHandle` and wait for it inside `EXIT_TEARDOWN_BUDGET`.
        let detached = {
            let mut state = lock_or_recover(&self.viewer_lifecycle);
            if state.exited || self.viewer_generation.load(Ordering::Acquire) != generation {
                return;
            }
            let disconnected_generation = self
                .viewer_generation
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
            let taken = self.pinned_viewer.upgrade().and_then(|slot| {
                let matches = slot
                    .load()
                    .as_deref()
                    .is_some_and(|v| v.generation() == generation);
                if matches { slot.swap(None) } else { None }
            });
            if taken.is_some()
                && let Some(handle_slot) = self.pinned_viewer_handle.upgrade()
            {
                // `taken` still owns an `Arc<ActiveViewer>` -> `Arc<PinnedViewerHandle>`, so
                // clearing the RT handle slot never drops the last `PinnedViewerHandle` here.
                handle_slot.store(None);
            }
            let cleanup = if let Some(stopper) = self.lease_stopper.clone()
                && !self.lease_stop_claimed.swap(true, Ordering::AcqRel)
            {
                let handle = Arc::new(DisconnectCleanupHandle::default());
                state.pending_disconnects.push(Arc::clone(&handle));
                let guard = DisconnectCleanupGuard {
                    lifecycle: Arc::clone(&self.viewer_lifecycle),
                    handle,
                    settled: false,
                };
                Some((stopper, guard))
            } else {
                None
            };
            (disconnected_generation, taken, cleanup)
        };
        let (disconnected_generation, taken, cleanup) = detached;

        // Capture any active presentation error and final GPU confirmations before `sink.stop()`
        // clears session state.
        let reason = reason.or_else(|| sink.last_push_error());
        let final_confirmations = sink.confirmation_snapshot();
        // Outside `viewer_lifecycle`: stopping the sink clears its surface and runs Rune's waker.
        sink.stop();

        // CRITICAL: We are executing on the `plugged-in-pinned-viewer` OS thread!
        // Stop the 10 Hz WAN HUD ticker immediately and hand `active` to `retire_viewer` so the
        // final `Arc<ActiveViewer>` / `PinnedViewerHandle` is NEVER dropped on this thread.
        let lease_session_id = if let Some(active) = taken {
            active.stop_workers();
            let sid = active.session_id.clone();
            SessionHandle::retire_viewer(active);
            sid
        } else {
            session_id.to_owned()
        };

        // Queue a generation-fenced UI update preserving any genuine error reason and restoring
        // the fallback surface.
        let scope =
            ViewerScope::viewer(Arc::clone(&self.viewer_generation), disconnected_generation);
        let surface = self.fallback_surface.clone();
        let update = crate::receiver::disconnect_update_with_confirmations(
            scope,
            addr,
            reason,
            Some(surface),
            Some(final_confirmations),
        );
        self.app.update(move |st, tx| {
            update(st);
            st.flush_pointer_mode(tx);
        });

        // Release this viewer's `plugged-in-agent` lease OFF-THREAD so neither the viewer thread
        // nor the UI thread ever blocks on `seat.sock`. The RAII `guard` moves into the worker
        // so spawn failure, worker panic, or `stopper` error all settle the pending exit handle
        // explicitly as `Failed`.
        if let Some((stopper, guard)) = cleanup {
            #[cfg(test)]
            if let Some(hook) = &self.before_spawn_hook {
                hook();
            }
            let app = self.app.clone();
            let current = Arc::clone(&self.viewer_generation);
            let spawned = self.spawn_lease_stop_worker(move || match stopper(lease_session_id) {
                Ok((_msg, refreshed)) => {
                    if let Some(desc) = refreshed {
                        app.update_if(move |st, _tx| {
                            if current.load(Ordering::Acquire) != disconnected_generation {
                                return false;
                            }
                            crate::receiver::apply_seat_descriptor(st, desc);
                            true
                        });
                    }
                    guard.finish(true);
                }
                Err(err) => {
                    append_disconnect_lease_warning(
                        &app,
                        current,
                        disconnected_generation,
                        addr,
                        format!(" (agent lease cleanup failed: {err})"),
                    );
                    guard.finish(false);
                }
            });
            if spawned.is_err() {
                // Dropping the unspawned closure already settled `guard` as `Failed`.
                append_disconnect_lease_warning(
                    &self.app,
                    Arc::clone(&self.viewer_generation),
                    disconnected_generation,
                    addr,
                    " (could not spawn agent lease cleanup worker)".to_owned(),
                );
            }
        }
    }
}

/// Retired pinned viewers can still drain callbacks on their decode threads. Give each
/// viewer its own counter and ignore late lifecycle events from earlier generations.
struct ScopedViewer {
    sink: Arc<dyn ScreenShareHost>,
    post_notice: Box<dyn Fn(ViewerNotice) + Send + Sync>,
    on_disconnect: Option<DisconnectCallback>,
    current: Arc<AtomicU64>,
    generation: u64,
    drops: Arc<AtomicU64>,
    last_error_notice: Mutex<Option<String>>,
    /// Closes the viewer's [`ViewerStopped`] latch when the viewer's threads drop their
    /// last clone of this adapter.
    _stop_signal: StopSignal,
}

/// Latch that closes when a viewer's own threads have ended.
///
/// `PinnedViewerHandle` joins its thread only when its last clone drops, and the WAN HUD
/// ticker or a presentation callback can hold a clone at that moment. Whoever waits for the
/// viewer must not depend on being the one that drops last. The viewer thread and its decode
/// thread hold the only lasting clones of the [`ScopedViewer`] adapter, and let go of them
/// when the viewer loop has returned. The adapter carries a [`StopSignal`], so the latch
/// closes exactly then: nothing of this viewer can call back into the app any more.
#[derive(Default)]
pub(crate) struct ViewerStopped {
    stopped: Mutex<bool>,
    changed: Condvar,
}

impl ViewerStopped {
    /// Block until the viewer's threads have ended. Any number of threads may wait.
    pub(crate) fn wait(&self) {
        let mut stopped = lock_or_recover(&self.stopped);
        while !*stopped {
            stopped = self
                .changed
                .wait(stopped)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_stopped(&self) -> bool {
        *lock_or_recover(&self.stopped)
    }
}

/// Closes its [`ViewerStopped`] latch when dropped.
struct StopSignal(Arc<ViewerStopped>);

impl Drop for StopSignal {
    fn drop(&mut self) {
        *lock_or_recover(&self.0.stopped) = true;
        self.0.changed.notify_all();
    }
}

impl ScopedViewer {
    fn active(&self) -> bool {
        self.current.load(Ordering::Acquire) == self.generation
    }

    fn last_error_notice(&self) -> Option<String> {
        lock_or_recover(&self.last_error_notice).clone()
    }

    fn take_last_error_notice(&self) -> Option<String> {
        lock_or_recover(&self.last_error_notice).take()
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
        if !self.active() {
            return;
        }
        let reason = self.take_last_error_notice();
        if let Some(on_disconnect) = &self.on_disconnect {
            on_disconnect(addr, reason);
        } else {
            self.sink.on_peer_disconnected(addr);
        }
    }

    fn on_recovery_state(&self, status: plugged_in_session::RecoveryStatus) {
        if self.active() {
            self.sink.on_recovery_state(status);
        }
    }

    fn on_stats(&self, stats: plugged_in_session::SessionStats) {
        if self.active() {
            match stats.notice.as_deref() {
                Some(note) if crate::receiver::is_error_session_notice(note) => {
                    *lock_or_recover(&self.last_error_notice) = Some(note.to_owned());
                }
                None if crate::receiver::is_healthy_stats(&stats) => {
                    *lock_or_recover(&self.last_error_notice) = None;
                }
                _ => {}
            }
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
            if crate::receiver::is_error_session_notice(&message) {
                *lock_or_recover(&self.last_error_notice) = Some(message.clone());
            }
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
    /// The agent's lease for this viewer. Exit and disconnect teardowns stop exactly this session.
    session_id: String,
    /// Generation matching `SessionHandle::viewer_generation` while this viewer is active.
    generation: u64,
    /// Closes when the viewer's threads have ended, whoever still holds `handle`.
    stopped: Arc<ViewerStopped>,
    /// Stops this viewer's 10 Hz WAN HUD ticker as soon as the viewer ends.
    wan_hud: WanHudGuard,
    /// Deadline and stop latch of this viewer's idle cursor reconciliation worker.
    idle_cursor: IdleCursorGuard,
    /// Viewer-side incoming host-to-viewer `PIFS` receiver manager (weakly held by `handle`).
    incoming_pifs: Mutex<Option<Arc<PifsReceiverManager>>>,
    /// Fail-open coordinator suspending `io-fabric` desk audio for this peer while screen-share
    /// computer sound is active.
    pub(crate) audio_coex: ScreenShareAudioCoordinator,
}

impl ActiveViewer {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn stop_wan_hud(&self) {
        self.wan_hud.0.stop();
    }

    /// Stop everything that runs beside this viewer: the 10 Hz WAN HUD ticker, the idle
    /// cursor reconciliation worker, any `io-fabric` audio suspension lease, and any incoming
    /// host-to-viewer `PIFS` receiver callbacks. Called as soon as the viewer ends, for whatever
    /// reason.
    pub(crate) fn stop_workers(&self) {
        self.stop_wan_hud();
        self.idle_cursor.0.stop();
        self.audio_coex.stop();
        self.handle.clear_incoming_pifs_manager();
        if let Some(mgr) = lock_or_recover(&self.incoming_pifs).as_ref() {
            mgr.clear_event_callback();
        }
    }

    /// The idle cursor schedule of this viewer. Local pointer moves arm it.
    pub(crate) fn idle_cursor(&self) -> &Arc<IdleCursorSchedule> {
        &self.idle_cursor.0
    }

    pub(crate) fn wan_hud_stop(&self) -> Arc<WanHudStop> {
        Arc::clone(&self.wan_hud.0)
    }

    pub(crate) fn is_wan_hud_stopped(&self) -> bool {
        self.wan_hud.0.is_stopped()
    }

    /// Generation scope for validating asynchronous callbacks (e.g. 10 Hz WAN HUD ticks) when
    /// they execute on the UI thread.
    pub(crate) fn scope(&self) -> crate::receiver::ViewerScope {
        self.sink.scope()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn has_stopped(&self) -> bool {
        self.stopped.is_stopped()
    }
}

impl ViewerExit for ActiveViewer {
    fn release_held_inputs(&self) {
        self.handle.release_all_now();
    }

    fn request_shutdown(&self) {
        self.handle.shutdown();
    }

    fn wait_stopped(&self) {
        self.stopped.wait();
    }
}

struct StartingViewer {
    host: Arc<ScopedViewer>,
    sink: Arc<RuneScreenShareHost>,
    telemetry: Arc<TelemetryHub>,
    stopped: Arc<ViewerStopped>,
    lease_stop_claimed: Arc<AtomicBool>,
}

/// What `SessionHandle::viewer_lifecycle` guards. Nothing that can call out of this module
/// (a seat request, a sink stop, a presentation callback, a join) runs while it is locked.
#[derive(Default)]
struct ViewerLifecycle {
    /// Set once by [`SessionHandle::teardown`]. Makes close followed by quit run the teardown
    /// once, refuses a viewer start that comes after it and the install of one already in
    /// flight.
    exited: bool,
    /// Viewer starts between their registration and their install or lease give-back. Exit
    /// waits for this to reach zero.
    pending_startups: usize,
    /// Set if an in-flight startup's compensating `stop_screen_session` failed during exit.
    startup_cleanup_failed: bool,
    /// Abrupt-disconnect lease cleanups registered under this lock and not yet settled. Exit
    /// waits for every handle here inside [`EXIT_TEARDOWN_BUDGET`].
    pending_disconnects: Vec<Arc<DisconnectCleanupHandle>>,
    /// Number of the manual reconnect that may attach a viewer now. `None` when no request
    /// is with the signalling owner, or when the one that is was dismissed, stopped,
    /// overtaken by another viewer start or a connected stream, or has attached its viewer.
    /// A viewer start for a reconnect is checked against this under the lock, at its detach
    /// and again at its install.
    reconnect_request: Option<u64>,
    /// `(request_seq, generation)` once `detach_viewer_for_reconnect` has started a viewer for
    /// `reconnect_request`, so an early `on_peer_connected` from that same viewer never revokes
    /// its own reconnect window before `install_pinned_viewer` runs.
    reconnect_viewer_generation: Option<(u64, u64)>,
}

/// The time in which one manual reconnect may attach a viewer: from its dispatch to the
/// signalling owner until that owner is done with it (see
/// [`SessionHandle::open_reconnect_window`]).
pub(crate) struct ReconnectAttachWindow {
    lifecycle: Arc<Mutex<ViewerLifecycle>>,
    request_seq: u64,
}

impl ReconnectAttachWindow {
    /// The owner is done with the request: a viewer it presents for it later is refused.
    /// Does nothing when the window was already revoked, used, or opened again for a later
    /// request.
    pub(crate) fn close(&self) {
        let mut state = lock_or_recover(&self.lifecycle);
        if state.reconnect_request == Some(self.request_seq) {
            state.reconnect_request = None;
            state.reconnect_viewer_generation = None;
        }
    }
}

/// Why a started viewer was not installed.
struct InstallRefusal {
    reason: String,
    /// It was started for a manual reconnect that ended before the install.
    reconnect_obsolete: bool,
}

/// What the session did with a command (test observation only).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchNote {
    /// `StartHost` reached the dispatcher for this target.
    StartHost(SocketAddr),
    /// A `ReleaseAll` burst went to the pinned viewer of this generation.
    ReleasedViewer(u64),
    /// A `ReleaseAll` burst went to the CLI harness session.
    ReleasedHarness,
    /// A live quality preset change reached the session dispatcher.
    SetQualityPreset(QualityPreset),
}

/// One viewer start that exit has to account for. Held from before the start touches the
/// agent until its viewer is installed, or refused and its lease given back.
#[must_use]
struct StartupGuard {
    lifecycle: Arc<Mutex<ViewerLifecycle>>,
    settled: Arc<Condvar>,
}

impl StartupGuard {
    fn mark_cleanup_failed(&self) {
        let mut state = lock_or_recover(&self.lifecycle);
        state.startup_cleanup_failed = true;
    }
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        let mut state = lock_or_recover(&self.lifecycle);
        state.pending_startups = state.pending_startups.saturating_sub(1);
        drop(state);
        self.settled.notify_all();
    }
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
    /// Lock-free `PinnedViewerHandle` mirror shared with `RtTapBridge` so Tier 3 macOS
    /// `CGEventTap` mouse/button/scroll events forward directly at 1000 Hz without UI hops.
    pub(crate) pinned_viewer_handle: Arc<ArcSwapOption<PinnedViewerHandle>>,
    /// Serialises rare viewer install/retire/exit transitions against `viewer_generation`
    /// (never locked on the input or telemetry hot paths, and never held across a callback
    /// or a seat request).
    viewer_lifecycle: Arc<Mutex<ViewerLifecycle>>,
    /// Signalled when a viewer start in flight ends (see [`StartupGuard`]).
    startups_settled: Arc<Condvar>,
    viewer_generation: Arc<AtomicU64>,
    /// Last quality preset chosen in the viewer UI, re-applied across reconnects.
    pub(crate) quality_preset: Arc<AtomicU8>,
    /// Whether the HUD or waterfall overlay is currently visible (gates 10 Hz vs 1 Hz ticker).
    diagnostics_active: Arc<AtomicBool>,
    pub(crate) seat_client: Option<UnixSeatClient>,
    lease_stopper: Option<ScreenLeaseStopper>,
    /// The signalling owner's reconnect entry point, shared by every clone of this handle.
    /// Empty until an owner registers (see [`Self::set_reconnect_handler`]).
    reconnect_handler: Arc<Mutex<Option<ReconnectHandler>>>,
    /// Idle cursor reconciliation for the CLI harness session, which has no pinned viewer.
    harness_idle_cursor: Option<Arc<IdleCursorGuard>>,
    pub(crate) app: AppHandle<ViewerState>,
    _poll_guard: Arc<SeatPollGuard>,
    #[cfg(test)]
    before_disconnect_spawn_hook: Option<TestHook>,
    #[cfg(test)]
    fail_disconnect_spawn: Arc<AtomicBool>,
    #[cfg(test)]
    before_install_hook: Option<BeforeInstallHook>,
    /// Stands in for [`Self::reconnect_route`] (a test has no CLI harness to spawn).
    #[cfg(test)]
    reconnect_route_override: Option<ReconnectRoute>,
    #[cfg(test)]
    dispatch_log: Arc<Mutex<Vec<DispatchNote>>>,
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
        poll_stop: Option<Arc<WanHudStop>>,
    ) -> Self {
        let lease_stopper = seat_client.clone().map(seat_client_lease_stopper);
        let poll_stop = poll_stop.unwrap_or_else(|| Arc::new(WanHudStop::default()));
        Self {
            host,
            harness_session,
            pinned_viewer: Arc::new(ArcSwapOption::empty()),
            pinned_viewer_handle: Arc::new(ArcSwapOption::empty()),
            viewer_lifecycle: Arc::default(),
            startups_settled: Arc::default(),
            viewer_generation: Arc::default(),
            quality_preset: Arc::default(),
            diagnostics_active: Arc::default(),
            seat_client,
            lease_stopper,
            reconnect_handler: Arc::default(),
            harness_idle_cursor: None,
            app,
            _poll_guard: Arc::new(SeatPollGuard {
                shutdown: poll_shutdown,
                poll_stop,
            }),
            #[cfg(test)]
            before_disconnect_spawn_hook: None,
            #[cfg(test)]
            fail_disconnect_spawn: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            before_install_hook: None,
            #[cfg(test)]
            reconnect_route_override: None,
            #[cfg(test)]
            dispatch_log: Arc::default(),
        }
    }

    /// Gate the WAN HUD ticker between 10 Hz (when HUD/waterfall are visible) and 1 Hz (hidden),
    /// waking immediately on transitions. Serialised under `viewer_lifecycle` so a concurrent
    /// toggle can never be lost while a new pinned viewer is being installed.
    pub(crate) fn set_diagnostics_active(&self, active: bool) {
        let _guard = lock_or_recover(&self.viewer_lifecycle);
        self.diagnostics_active.store(active, Ordering::Release);
        self._poll_guard.set_diagnostics_active(active);
        if let Some(viewer) = self.active_pinned_viewer().as_ref() {
            viewer.wan_hud_stop().set_diagnostics_active(active);
        }
    }

    #[cfg(test)]
    pub(crate) fn with_lease_stopper(mut self, stopper: ScreenLeaseStopper) -> Self {
        self.lease_stopper = Some(stopper);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_before_disconnect_spawn_hook(
        mut self,
        hook: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.before_disconnect_spawn_hook = Some(Arc::new(hook));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_fail_disconnect_spawn(self, fail: bool) -> Self {
        self.fail_disconnect_spawn.store(fail, Ordering::Release);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_before_install_hook(
        mut self,
        hook: impl Fn(&PinnedViewerHandle) + Send + Sync + 'static,
    ) -> Self {
        self.before_install_hook = Some(Arc::new(hook));
        self
    }

    #[cfg(test)]
    pub(crate) fn teardown_with_budget_for_test(&self, budget: Duration) -> Option<ExitTeardown> {
        self.teardown_with_budget(budget)
    }

    /// Route every manual reconnect of this session to `route`.
    #[cfg(test)]
    pub(crate) fn with_reconnect_route(mut self, route: ReconnectRoute) -> Self {
        self.reconnect_route_override = Some(route);
        self
    }

    #[cfg(test)]
    pub(crate) fn note_dispatch(&self, note: DispatchNote) {
        lock_or_recover(&self.dispatch_log).push(note);
    }

    /// What this session did with the commands sent to it so far, in order.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn dispatch_notes(&self) -> Vec<DispatchNote> {
        lock_or_recover(&self.dispatch_log).clone()
    }

    pub(crate) fn send(&self, cmd: SessionCommand) {
        crate::receiver::dispatch_command(self, cmd);
    }

    /// Give the CLI harness session its idle cursor reconciliation schedule. Its worker stops
    /// at exit teardown, or when the last clone of this handle is dropped.
    #[must_use]
    pub(crate) fn with_harness_idle_cursor(mut self, schedule: Arc<IdleCursorSchedule>) -> Self {
        self.harness_idle_cursor = Some(Arc::new(IdleCursorGuard::new(schedule)));
        self
    }

    /// Register the signalling owner's reconnect entry point, replacing any earlier one.
    ///
    /// The owner is the only party that can bring a lost session back: it runs a new
    /// `PrepareScreenViewer` -> signalling -> `CommitScreenViewer` round and presents the new
    /// `ViewerSessionGrant`. This handle keeps no grant and no binding token to replay.
    #[allow(
        dead_code,
        reason = "called by the signalling owner (none lives in this binary yet)"
    )]
    pub(crate) fn set_reconnect_handler(&self, handler: ReconnectHandler) {
        *lock_or_recover(&self.reconnect_handler) = Some(handler);
    }

    /// Where a manual reconnect goes: the signalling owner when one is registered, else the
    /// CLI harness when it runs, else nowhere that could grant authority.
    #[must_use]
    pub(crate) fn reconnect_route(&self) -> ReconnectRoute {
        #[cfg(test)]
        if let Some(route) = &self.reconnect_route_override {
            return route.clone();
        }
        if let Some(handler) = lock_or_recover(&self.reconnect_handler).clone() {
            ReconnectRoute::Owner(handler)
        } else if self.has_harness_session() {
            ReconnectRoute::Harness
        } else {
            ReconnectRoute::Standalone
        }
    }

    /// Manual reconnect `request_seq` goes to the signalling owner. From now on it, and only
    /// it, may attach a viewer through [`Self::attach_pinned_viewer_for_reconnect`] or
    /// [`Self::commit_seat_screen_viewer_for_reconnect`], until the returned window is closed
    /// or the request is revoked. An earlier request loses its window.
    pub(crate) fn open_reconnect_window(&self, request_seq: u64) -> ReconnectAttachWindow {
        let mut state = lock_or_recover(&self.viewer_lifecycle);
        state.reconnect_request = Some(request_seq);
        state.reconnect_viewer_generation = None;
        ReconnectAttachWindow {
            lifecycle: Arc::clone(&self.viewer_lifecycle),
            request_seq,
        }
    }

    /// The manual reconnect that is with the signalling owner may no longer attach a viewer:
    /// its card was dismissed, the session was stopped, or a stream connected. Taken under
    /// `viewer_lifecycle`, so a viewer start for that request either detached before this, or
    /// is refused.
    pub(crate) fn revoke_reconnect(&self) {
        let mut state = lock_or_recover(&self.viewer_lifecycle);
        state.reconnect_request = None;
        state.reconnect_viewer_generation = None;
    }

    /// Revoke any in-flight manual reconnect unless `connected_gen` is the viewer generation
    /// currently being started for that very reconnect request.
    pub(crate) fn revoke_reconnect_unless_generation(&self, connected_gen: Option<u64>) {
        let mut state = lock_or_recover(&self.viewer_lifecycle);
        if let Some(generation) = connected_gen
            && state
                .reconnect_viewer_generation
                .is_some_and(|(_, active_gen)| active_gen == generation)
        {
            return;
        }
        state.reconnect_request = None;
        state.reconnect_viewer_generation = None;
    }

    /// Send the ungated `ReleaseAll` burst to whatever takes input now: the pinned viewer,
    /// else the CLI harness session.
    pub(crate) fn release_all_now(&self) {
        if let Some(viewer) = self.active_pinned_viewer().as_deref() {
            viewer.handle.release_all_now();
            #[cfg(test)]
            self.note_dispatch(DispatchNote::ReleasedViewer(viewer.generation()));
        } else if let Some(harness) = self.harness_session.as_deref() {
            harness.release_all_now();
            #[cfg(test)]
            self.note_dispatch(DispatchNote::ReleasedHarness);
        }
    }

    /// Send the ungated `ReleaseAll` burst to one viewer only: the pinned viewer of
    /// `generation` while it is the one installed, or the CLI harness session for `None`.
    /// Returns whether a burst went out.
    ///
    /// The generation is read from the very viewer the burst then goes to. A replacement
    /// that was installed after the caller checked its scope has another generation, so it
    /// receives nothing. A viewer that was already retired released its keys when it shut
    /// down.
    pub(crate) fn release_all_for_generation(&self, generation: Option<u64>) -> bool {
        let Some(generation) = generation else {
            let Some(harness) = self.harness_session.as_deref() else {
                return false;
            };
            harness.release_all_now();
            #[cfg(test)]
            self.note_dispatch(DispatchNote::ReleasedHarness);
            return true;
        };
        match self.active_pinned_viewer().as_deref() {
            Some(viewer) if viewer.generation() == generation => {
                viewer.handle.release_all_now();
                #[cfg(test)]
                self.note_dispatch(DispatchNote::ReleasedViewer(generation));
                true
            }
            _ => false,
        }
    }

    /// The local pointer moved: its position authority ends at `deadline_us`, so the cursor
    /// is reconciled with the remote one then. Lock-free on the pointer path.
    pub(crate) fn arm_idle_cursor(&self, deadline_us: u64) {
        if let Some(viewer) = self.active_pinned_viewer().as_deref() {
            viewer.idle_cursor().arm(deadline_us);
        } else if let Some(harness_cursor) = &self.harness_idle_cursor {
            harness_cursor.0.arm(deadline_us);
        }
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
        self.commit_viewer_with(client, prepared, answer)
    }

    /// [`Self::commit_seat_screen_viewer`] for manual reconnect `request`, called by the
    /// signalling owner from its reconnect handler.
    ///
    /// Refused when `request` is no longer the one in flight (dismissed, stopped, or
    /// overtaken by another viewer or a connected stream). The installed viewer is then left
    /// alone, nothing is committed, and the prepared session is given back to the agent.
    #[allow(
        dead_code,
        reason = "called by the signalling owner (none lives in this binary yet)"
    )]
    pub(crate) fn commit_seat_screen_viewer_for_reconnect(
        &self,
        request: &ReconnectRequest,
        prepared: PreparedSeatScreenViewer,
        answer: ScreenShareAnswer,
    ) -> Result<ViewerSessionGrant, String> {
        let client = self
            .seat_client
            .as_ref()
            .ok_or_else(|| "seat.sock path unavailable on this platform".to_owned())?;
        self.commit_reconnect_viewer_with(client, request, prepared, answer)
    }

    /// [`Self::commit_seat_screen_viewer`] against `client`.
    ///
    /// The start is registered before it touches the agent. Exit refuses a start that comes
    /// after it, and waits for one already in flight until its viewer is installed, or
    /// refused and its lease given back.
    pub(crate) fn commit_viewer_with<C: SeatClient>(
        &self,
        client: &C,
        prepared: PreparedSeatScreenViewer,
        answer: ScreenShareAnswer,
    ) -> Result<ViewerSessionGrant, String> {
        self.commit_viewer(client, prepared, answer, None)
    }

    /// [`Self::commit_seat_screen_viewer_for_reconnect`] against `client`.
    pub(crate) fn commit_reconnect_viewer_with<C: SeatClient>(
        &self,
        client: &C,
        request: &ReconnectRequest,
        prepared: PreparedSeatScreenViewer,
        answer: ScreenShareAnswer,
    ) -> Result<ViewerSessionGrant, String> {
        self.commit_viewer(client, prepared, answer, Some(request.request_seq))
    }

    fn commit_viewer<C: SeatClient>(
        &self,
        client: &C,
        prepared: PreparedSeatScreenViewer,
        answer: ScreenShareAnswer,
        reconnect: Option<u64>,
    ) -> Result<ViewerSessionGrant, String> {
        let _startup = self.begin_startup()?;
        let viewer = match self.begin_viewer(prepared.session_id.clone(), reconnect) {
            Ok(viewer) => viewer,
            Err(err) => {
                // The reconnect this viewer was prepared for has ended. Nothing was detached
                // and nothing is committed. The agent still holds the prepared session: give
                // it back.
                if client
                    .stop_screen_session(Some(prepared.session_id.clone()))
                    .is_err()
                {
                    _startup.mark_cleanup_failed();
                }
                return Err(err);
            }
        };
        let lease_stop_claimed = Arc::clone(&viewer.lease_stop_claimed);
        let (grant, handle) = crate::receiver::commit_and_attach_seat_screen_viewer(
            client,
            prepared,
            answer,
            viewer.host.clone(),
            Some(viewer.telemetry.clone()),
        )?;
        #[cfg(test)]
        if let Some(hook) = &self.before_install_hook {
            hook(&handle);
        }
        if let Err(refusal) = self.install_pinned_viewer(&grant, handle, viewer, reconnect) {
            // The agent holds a viewer lease that nobody presents now: give it back, unless a
            // concurrent disconnect already claimed the single lease stop for this startup. An
            // exit that refused the install is still waiting on `_startup`, so it sees this stop.
            if !lease_stop_claimed.swap(true, Ordering::AcqRel)
                && client
                    .stop_screen_session(Some(grant.session_id.clone()))
                    .is_err()
            {
                _startup.mark_cleanup_failed();
            }
            return Err(refusal.reason);
        }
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
        self.attach_viewer(grant, transport, None)
    }

    /// [`Self::attach_pinned_viewer`] for manual reconnect `request`, called by the
    /// signalling owner from its reconnect handler.
    ///
    /// The request is checked under `viewer_lifecycle` in the same step that detaches the
    /// installed viewer, and again in the step that installs the new one. When it is no
    /// longer the one in flight (dismissed, stopped, or overtaken by another viewer or a
    /// connected stream) the attach is refused: the installed viewer is left alone, `grant`
    /// is not used, `transport` is closed, and the agent's lease for the grant is given back.
    #[allow(
        dead_code,
        reason = "called by the signalling owner (none lives in this binary yet)"
    )]
    pub(crate) fn attach_pinned_viewer_for_reconnect(
        &self,
        request: &ReconnectRequest,
        grant: ViewerSessionGrant,
        transport: PinnedViewerTransport,
    ) -> Result<(), String> {
        self.attach_viewer(grant, transport, Some(request.request_seq))
    }

    fn attach_viewer(
        &self,
        grant: ViewerSessionGrant,
        transport: PinnedViewerTransport,
        reconnect: Option<u64>,
    ) -> Result<(), String> {
        let _startup = self.begin_startup()?;
        let viewer = match self.begin_viewer(grant.session_id.clone(), reconnect) {
            Ok(viewer) => viewer,
            Err(err) => {
                // The reconnect this grant was issued for has ended. Nothing was detached.
                // The endpoints are closed and the lease that nobody presents is given back.
                drop(transport);
                if !self.give_back_lease(&grant.session_id) {
                    _startup.mark_cleanup_failed();
                }
                return Err(err);
            }
        };
        let lease_stop_claimed = Arc::clone(&viewer.lease_stop_claimed);
        let handle = crate::receiver::spawn_seat_pinned_viewer(
            &grant,
            transport,
            viewer.host.clone(),
            Some(viewer.telemetry.clone()),
        )?;
        let installed = self.install_pinned_viewer(&grant, handle, viewer, reconnect);
        if let Err(refusal) = &installed {
            let exited = self.has_exited();
            if (exited || refusal.reconnect_obsolete)
                && !lease_stop_claimed.swap(true, Ordering::AcqRel)
            {
                // Exit stops the lease of a viewer it finds installed. This one it refused,
                // so the lease is given back here, while exit still waits on `_startup`. The
                // lease of a reconnect that ended during its start is given back the same way.
                let given_back = if exited {
                    self.seat_client.as_ref().is_none_or(|client| {
                        client
                            .stop_screen_session(Some(grant.session_id.clone()))
                            .is_ok()
                    })
                } else {
                    self.give_back_lease(&grant.session_id)
                };
                if !given_back {
                    _startup.mark_cleanup_failed();
                }
            }
        }
        installed.map_err(|refusal| refusal.reason)
    }

    /// Stop the agent's lease of a viewer that will not be presented. `false` when the stop
    /// failed.
    fn give_back_lease(&self, session_id: &str) -> bool {
        self.lease_stopper
            .as_ref()
            .is_none_or(|stop| stop(session_id.to_owned()).is_ok())
    }

    /// Register a viewer start, or refuse it once the app is exiting.
    fn begin_startup(&self) -> Result<StartupGuard, String> {
        let mut state = lock_or_recover(&self.viewer_lifecycle);
        if state.exited {
            return Err("Plugged-In is closing: no viewer is started".into());
        }
        state.pending_startups += 1;
        Ok(StartupGuard {
            lifecycle: Arc::clone(&self.viewer_lifecycle),
            settled: Arc::clone(&self.startups_settled),
        })
    }

    /// [`Self::teardown`] has begun: the app is closing.
    #[must_use]
    pub(crate) fn has_exited(&self) -> bool {
        lock_or_recover(&self.viewer_lifecycle).exited
    }

    /// A check that `viewer_lifecycle` is free at the moment it is called (test observation
    /// only).
    #[cfg(test)]
    pub(crate) fn lifecycle_probe(&self) -> Box<dyn Fn() -> bool + Send + Sync> {
        let lifecycle = Arc::clone(&self.viewer_lifecycle);
        Box::new(move || {
            !matches!(
                lifecycle.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            )
        })
    }

    // Queue the reset before spawn so an early connected/stats callback survives installation.
    //
    // `reconnect` is the manual reconnect this viewer is started for, if any. Such a start is
    // refused, with nothing detached and nothing queued, when its request has ended.
    fn begin_viewer(
        &self,
        session_id: String,
        reconnect: Option<u64>,
    ) -> Result<StartingViewer, String> {
        let generation = match reconnect {
            Some(request_seq) => self.detach_viewer_for_reconnect(request_seq)?,
            None => self.detach_viewer(),
        };
        let telemetry = Arc::new(TelemetryHub::in_memory());
        let trace = Arc::clone(&telemetry);
        let drops = Arc::new(AtomicU64::new(0));
        let sink = self.host.for_viewer(
            ViewerScope::viewer(Arc::clone(&self.viewer_generation), generation),
            Arc::clone(&drops),
        );
        let surface = sink.surface.clone();
        let stopped = Arc::new(ViewerStopped::default());
        let lease_stop_claimed = Arc::new(AtomicBool::new(false));
        let app = self.app.clone();
        let disconnect_ctx = DisconnectContext {
            pinned_viewer: Arc::downgrade(&self.pinned_viewer),
            pinned_viewer_handle: Arc::downgrade(&self.pinned_viewer_handle),
            viewer_lifecycle: Arc::clone(&self.viewer_lifecycle),
            viewer_generation: Arc::clone(&self.viewer_generation),
            fallback_surface: self.host.surface.clone(),
            lease_stopper: self.lease_stopper.clone(),
            lease_stop_claimed: Arc::clone(&lease_stop_claimed),
            app: self.app.clone(),
            #[cfg(test)]
            before_spawn_hook: self.before_disconnect_spawn_hook.clone(),
            #[cfg(test)]
            fail_spawn: Arc::clone(&self.fail_disconnect_spawn),
        };
        let disconnect_sink = Arc::clone(&sink);
        let host = ScopedViewer {
            sink: sink.clone(),
            post_notice: Box::new(move |notice| {
                app.update_if(move |st, _| notice.apply(st));
            }),
            on_disconnect: Some(Box::new(move |addr, reason| {
                disconnect_ctx.on_peer_disconnected(
                    generation,
                    &session_id,
                    &disconnect_sink,
                    addr,
                    reason,
                );
            })),
            current: Arc::clone(&self.viewer_generation),
            generation,
            drops: Arc::clone(&drops),
            last_error_notice: Mutex::default(),
            _stop_signal: StopSignal(Arc::clone(&stopped)),
        };
        let current = self.viewer_generation.clone();
        self.app.update(move |st, _| {
            if current.load(Ordering::Acquire) != generation {
                return;
            }
            st.note_viewer_started();
            st.surface = surface;
            st.viewer_telemetry = Some(trace);
            st.viewer_drops = Some(drops);
        });
        Ok(StartingViewer {
            host: Arc::new(host),
            sink,
            telemetry,
            stopped,
            lease_stop_claimed,
        })
    }

    /// Update the live quality preset and forward it to any currently installed pinned viewer,
    /// serialized under `viewer_lifecycle` so concurrent `install_pinned_viewer` can never
    /// reapply a stale preset over a newer UI selection.
    pub(crate) fn apply_quality_preset(&self, preset: QualityPreset) {
        let _guard = lock_or_recover(&self.viewer_lifecycle);
        self.quality_preset.store(preset as u8, Ordering::Release);
        #[cfg(test)]
        self.note_dispatch(DispatchNote::SetQualityPreset(preset));
        if let Some(viewer) = self.active_pinned_viewer().as_deref() {
            viewer.handle.set_quality_preset(preset);
        }
    }

    fn install_pinned_viewer(
        &self,
        grant: &ViewerSessionGrant,
        handle: PinnedViewerHandle,
        viewer: StartingViewer,
        reconnect: Option<u64>,
    ) -> Result<(), InstallRefusal> {
        let StartingViewer {
            host,
            sink,
            stopped,
            ..
        } = viewer;
        let handle = Arc::new(handle);
        let weak = Arc::downgrade(&handle);
        let wan_hud = Arc::new(WanHudStop::default());
        let peer_ips = if grant.direction == ScreenDialDirection::ViewerDialsHost {
            grant
                .control_candidates
                .iter()
                .map(|c| c.addr.ip())
                .collect()
        } else {
            Vec::new()
        };
        let peer_label = (!grant.host_label.trim().is_empty()).then(|| grant.host_label.clone());
        let audio_coex = ScreenShareAudioCoordinator::start(
            "plugged-in-screen-share",
            peer_label,
            None,
            peer_ips,
        );
        let active = Arc::new(ActiveViewer {
            handle,
            sink: Arc::clone(&sink),
            session_id: grant.session_id.clone(),
            generation: host.generation,
            stopped,
            wan_hud: WanHudGuard(wan_hud),
            idle_cursor: IdleCursorGuard::new(Arc::default()),
            incoming_pifs: Mutex::new(None),
            audio_coex,
        });
        let (refused, reconnect_obsolete) = {
            let mut state = lock_or_recover(&self.viewer_lifecycle);
            // A reconnect that was dismissed or stopped while its viewer started installs
            // nothing.
            let reconnect_obsolete =
                reconnect.is_some_and(|request_seq| state.reconnect_request != Some(request_seq));
            let refused = !host.active() || state.exited || reconnect_obsolete;
            if !refused {
                if reconnect.is_some() {
                    // Genuine reconnect inherits the user's selected quality preset; apply before
                    // publishing under `viewer_lifecycle` so concurrent UI updates cannot lose.
                    let preset =
                        QualityPreset::from_u8(self.quality_preset.load(Ordering::Acquire));
                    if preset != QualityPreset::Auto {
                        active.handle.set_quality_preset(preset);
                    }
                    // One request attaches one viewer.
                    state.reconnect_request = None;
                    state.reconnect_viewer_generation = None;
                } else {
                    // Fresh session starts from the default Auto preset.
                    self.quality_preset
                        .store(QualityPreset::Auto as u8, Ordering::Release);
                }
                // Sync diagnostics ticker mode before publishing under `viewer_lifecycle` so a
                // concurrent HUD/waterfall/tab toggle can never be lost during install.
                active
                    .wan_hud_stop()
                    .set_diagnostics_active(self.diagnostics_active.load(Ordering::Acquire));
                self.pinned_viewer.store(Some(Arc::clone(&active)));
                self.pinned_viewer_handle
                    .store(Some(Arc::clone(&active.handle)));
            } else if reconnect_obsolete && host.active() {
                // Nothing replaced this viewer, so its callbacks still count as current.
                // Fence them: nothing of a refused viewer may reach the UI.
                self.viewer_generation.fetch_add(1, Ordering::AcqRel);
            }
            (refused, reconnect_obsolete)
        };
        // `viewer_lifecycle` is free from here on. Stopping a sink clears its surface, which
        // runs Rune's waker, and binding one delivers the presentation confirmations that
        // were buffered before the handle existed. Both are callbacks.
        if refused {
            active.stop_workers();
            sink.stop();
            Self::retire_viewer(active);
            let reason = if reconnect_obsolete {
                OBSOLETE_RECONNECT_REASON.to_owned()
            } else {
                host.last_error_notice()
                    .unwrap_or_else(|| "Viewer stopped during startup".into())
            };
            return Err(InstallRefusal {
                reason,
                reconnect_obsolete,
            });
        }
        // A viewer that was retired since the lock was released has a stopped sink, and a
        // stopped sink refuses the bind.
        sink.bind(move |id, at| {
            if let Some(handle) = weak.upgrade() {
                handle.frame_presented(id, at);
            }
        });
        if !active.is_wan_hud_stopped() && host.active() {
            crate::receiver::spawn_viewer_wan_hud_ticker(
                Arc::downgrade(&active),
                active.scope(),
                active.wan_hud_stop(),
                self._poll_guard.shutdown_flag(),
                self.app.clone(),
            );
            crate::receiver::spawn_idle_cursor_worker(
                Arc::clone(active.idle_cursor()),
                active.scope(),
                self.app.clone(),
            );
        }
        let generation = host.generation;
        let current = self.viewer_generation.clone();
        let pifs_handle_weak = Arc::downgrade(&active.handle);
        let pifs_app = self.app.clone();
        let interactive = grant.permissions == ScreenPermission::Interactive;
        let negotiated_pifs = active
            .handle
            .pifs_capabilities()
            .is_some_and(|c| !c.is_empty());
        let incoming_pifs = if interactive || negotiated_pifs {
            let mgr = Arc::new(PifsReceiverManager::new_viewer_receiver(
                HostPifsManagerConfig {
                    allowed_capabilities: active.handle.pifs_capabilities(),
                    ..HostPifsManagerConfig::default()
                },
            ));
            *lock_or_recover(&active.incoming_pifs) = Some(Arc::clone(&mgr));
            Some(mgr)
        } else {
            None
        };
        let cancel_handle_weak = Arc::downgrade(&active.handle);
        let cancel_fence = Arc::clone(&current);
        let unmount_handle_weak = Arc::downgrade(&active.handle);
        let unmount_fence = Arc::clone(&current);
        let incoming_handle_weak = Arc::downgrade(&active.handle);
        let incoming_app = self.app.clone();
        let quality_preset = Arc::clone(&self.quality_preset);
        let summary = SeatViewerSummary {
            session_id: grant.session_id.clone(),
            host_label: grant.host_label.clone(),
            interactive,
        };
        self.app.update(move |st, tx| {
            if current.load(Ordering::Acquire) != generation {
                return;
            }
            st.set_input_forwarding(interactive);
            st.flush_pointer_mode(tx);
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
            let synced_preset = QualityPreset::from_u8(quality_preset.load(Ordering::Acquire));
            st.apply_pinned_viewer_installed(summary, synced_preset);
            let ui_viewer_gen = st.viewer_generation;
            if let Some(mgr) = incoming_pifs {
                let ev_app = incoming_app;
                let ev_current = Arc::clone(&current);
                mgr.set_event_callback(Arc::new(move |event| {
                    if ev_current.load(Ordering::Acquire) != generation {
                        return;
                    }
                    let ev_current = Arc::clone(&ev_current);
                    ev_app.update_if(move |s, _tx| {
                        if ev_current.load(Ordering::Acquire) != generation {
                            return false;
                        }
                        s.apply_incoming_pifs_event(ui_viewer_gen, event)
                    });
                }));
                if let Some(handle) = incoming_handle_weak.upgrade() {
                    handle.set_incoming_pifs_manager(&mgr, false);
                    if current.load(Ordering::Acquire) != generation {
                        handle.clear_incoming_pifs_manager();
                        mgr.clear_event_callback();
                        return;
                    }
                }
            }
            st.set_file_drop_sink(make_pinned_viewer_file_drop_sink(
                pifs_handle_weak,
                pifs_app,
                Some((Arc::clone(&current), generation)),
            ));
            let cancel_cb: FileDropTransferAction = Arc::new(move |transfer_id| {
                if cancel_fence.load(Ordering::Acquire) != generation {
                    return false;
                }
                cancel_handle_weak
                    .upgrade()
                    .is_some_and(|handle| handle.cancel_file_drop(transfer_id))
            });
            let unmount_cb: FileDropTransferAction = Arc::new(move |transfer_id| {
                if unmount_fence.load(Ordering::Acquire) != generation {
                    return false;
                }
                unmount_handle_weak
                    .upgrade()
                    .is_some_and(|handle| handle.unmount_lazy_drop(transfer_id))
            });
            st.set_file_drop_actions(cancel_cb, unmount_cb);
        });
        Ok(())
    }

    /// Shut down the active pinned viewer (releasing held keys) and join it off the UI thread.
    ///
    /// Returns a [`ViewerScope`] pinned to the retired generation so async manual-stop
    /// completions can verify no successor viewer started while `seat.sock` was in flight.
    pub(crate) fn retire_pinned_viewer(&self) -> ViewerScope {
        let generation = self.detach_viewer();
        let scope = ViewerScope::viewer(Arc::clone(&self.viewer_generation), generation);
        let surface = self.host.surface.clone();
        let update_scope = scope.clone();
        self.app.update(move |st, tx| {
            if update_scope.is_current() {
                st.surface = surface;
                st.reset_viewer();
                st.flush_pointer_mode(tx);
            }
        });
        scope
    }

    /// Detach the installed viewer for a stop, or for a viewer that starts by any way other
    /// than a manual reconnect. Either one overtakes a reconnect that is with the signalling
    /// owner: a viewer it presents afterwards is refused.
    fn detach_viewer(&self) -> u64 {
        let (generation, previous) = {
            let mut state = lock_or_recover(&self.viewer_lifecycle);
            state.reconnect_request = None;
            state.reconnect_viewer_generation = None;
            self.take_viewer(&state)
        };
        Self::stop_detached(previous);
        generation
    }

    /// Detach the installed viewer for the viewer of manual reconnect `request_seq`.
    ///
    /// The request is compared and the viewer taken out in one step under `viewer_lifecycle`.
    /// A request that is no longer the one in flight detaches nothing: the installed viewer
    /// is not its to replace.
    fn detach_viewer_for_reconnect(&self, request_seq: u64) -> Result<u64, String> {
        let (generation, previous) = {
            let mut state = lock_or_recover(&self.viewer_lifecycle);
            if state.reconnect_request != Some(request_seq) {
                return Err(OBSOLETE_RECONNECT_REASON.to_owned());
            }
            let (generation, previous) = self.take_viewer(&state);
            state.reconnect_viewer_generation = Some((request_seq, generation));
            (generation, previous)
        };
        Self::stop_detached(previous);
        Ok(generation)
    }

    /// Advance the generation and take the installed viewer out. The caller holds
    /// `viewer_lifecycle` (`_state`). Runs no callback: the caller stops and retires the
    /// viewer after the lock is released.
    fn take_viewer(&self, _state: &ViewerLifecycle) -> (u64, Option<Arc<ActiveViewer>>) {
        let generation = self
            .viewer_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let taken = self.pinned_viewer.swap(None);
        self.pinned_viewer_handle.store(None);
        (generation, taken)
    }

    /// Stop and retire a viewer that was taken out. Outside `viewer_lifecycle`: stopping the
    /// sink runs Rune's waker.
    fn stop_detached(previous: Option<Arc<ActiveViewer>>) {
        if let Some(previous) = previous {
            previous.stop_workers();
            previous.sink.stop();
            Self::retire_viewer(previous);
        }
    }

    /// Ask a detached viewer to stop and let it end off the calling thread.
    fn retire_viewer(viewer: Arc<ActiveViewer>) {
        viewer.stop_workers();
        viewer.handle.shutdown();
        // Keep the viewer in a slot so a failed thread spawn leaks the handle instead of
        // dropping it inline (which could leave a decode callback holding the final clone).
        let slot = Arc::new(Mutex::new(Some(viewer)));
        let joiner = Arc::clone(&slot);
        #[expect(
            clippy::disallowed_methods,
            reason = "home(state::retire_viewer): `plugged-in-viewer-retire` joiner keeps the handle until the viewer's threads end"
        )]
        let spawned = std::thread::Builder::new()
            .name("plugged-in-viewer-retire".into())
            .spawn(move || {
                // Keep the handle until the viewer's own threads have ended. A presentation
                // callback on one of them must never be the one that drops the last clone:
                // the drop joins the viewer thread, which is itself joining that thread.
                let viewer = lock_or_recover(&joiner).take();
                if let Some(viewer) = viewer {
                    viewer.stopped.wait();
                    let mgr = lock_or_recover(&viewer.incoming_pifs).take();
                    if let Some(mgr) = mgr {
                        mgr.teardown();
                    }
                    drop(viewer);
                }
            });
        if spawned.is_err() {
            std::mem::forget(lock_or_recover(&slot).take());
        }
    }

    /// Window close, app quit or [`SessionCommand::Shutdown`]: release held inputs, stop this
    /// viewer's `seat.sock` lease and shut the viewer down, all inside
    /// [`EXIT_TEARDOWN_BUDGET`] on the calling thread.
    ///
    /// A viewer start that is in flight (it may hold a lease, with no viewer installed yet)
    /// is refused at its install and gives its lease back. This call waits for that inside
    /// the same budget.
    ///
    /// Runs once. Close is followed by quit, and the second call returns `None` without
    /// touching the wire. A viewer start that comes afterwards is refused before it reaches
    /// the agent.
    pub(crate) fn teardown(&self) -> Option<ExitTeardown> {
        self.teardown_with_budget(EXIT_TEARDOWN_BUDGET)
    }

    fn teardown_with_budget(&self, budget: Duration) -> Option<ExitTeardown> {
        let deadline = Instant::now() + budget;
        let (taken, startups_in_flight, pending_disconnects) = {
            let mut state = lock_or_recover(&self.viewer_lifecycle);
            if std::mem::replace(&mut state.exited, true) {
                return None;
            }
            // Late callbacks from the viewer's threads are ignored from here on.
            self.viewer_generation.fetch_add(1, Ordering::AcqRel);
            let taken = self.pinned_viewer.swap(None);
            self.pinned_viewer_handle.store(None);
            (
                taken,
                state.pending_startups > 0,
                state.pending_disconnects.clone(),
            )
        };
        self._poll_guard.stop();
        if let Some(viewer) = taken.as_ref() {
            viewer.stop_workers();
        }
        if let Some(harness_cursor) = &self.harness_idle_cursor {
            harness_cursor.0.stop();
        }
        // The harness input channel is released up front too, before anything can wait.
        if let Some(harness) = self.harness_session.as_deref() {
            harness.release_all_now();
        }
        let sink = taken.as_ref().map(|viewer| Arc::clone(&viewer.sink));
        let viewer = taken.map(|viewer| {
            let session_id = viewer.session_id.clone();
            (viewer, session_id)
        });
        // The lease stop gets the same bound as the wait, in place of the 4 s poll timeout.
        let seat_client = self
            .seat_client
            .clone()
            .map(|client| client.with_timeout(budget));
        let mut outcome = run_exit_teardown(viewer, seat_client, deadline, move || {
            if let Some(sink) = sink {
                sink.stop();
            }
        });
        self.host.stop();
        if let Some(harness) = self.harness_session.as_deref() {
            harness.shutdown();
        }
        if startups_in_flight {
            outcome.startup = self.wait_for_startups(deadline);
        }
        if !pending_disconnects.is_empty() {
            let disconnect_step = wait_for_disconnects(&pending_disconnects, deadline);
            outcome.seat_stop = merge_exit_step(outcome.seat_stop, disconnect_step);
        }
        if !outcome.complete() {
            eprintln!("plugged-in-desktop: exit teardown did not finish in time: {outcome:?}");
        }
        Some(outcome)
    }

    /// Wait until `deadline` for the viewer starts that were in flight when exit began. No
    /// new one can register, and each of them drops its [`StartupGuard`] after its install
    /// was refused and its lease given back.
    fn wait_for_startups(&self, deadline: Instant) -> ExitStep {
        let mut state = lock_or_recover(&self.viewer_lifecycle);
        while state.pending_startups > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return ExitStep::TimedOut;
            }
            state = self
                .startups_settled
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if state.startup_cleanup_failed {
            ExitStep::Failed
        } else {
            ExitStep::Done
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

/// Refusal reasons surfaced on both hover pills and drop toasts when OS file drag-and-drop is
/// blocked by fail-closed viewer gates.
pub(crate) const FILE_DROP_BLOCK_EMPTY: &str = "No files selected to drop";
pub(crate) const FILE_DROP_BLOCK_NOT_LIVE: &str = "Connect to the remote screen to drop files";
pub(crate) const FILE_DROP_BLOCK_VIEW_ONLY: &str = "View-only session — file drop disabled";
pub(crate) const FILE_DROP_BLOCK_POINTER_LOCKED: &str = "Release pointer lock to drop files";
pub(crate) const FILE_DROP_BLOCK_RELAYED: &str = "Paused on relayed connection";
pub(crate) const FILE_DROP_BLOCK_OUTSIDE_VIDEO: &str = "Move onto the remote screen to drop";
pub(crate) const FILE_DROP_BLOCK_NO_SINK: &str =
    "No active pinned viewer session is attached for file transfer";

/// Result of evaluating all fail-closed OS file drag-and-drop gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileDropDecision {
    /// Drop allowed at normalized stream coordinates (`0..=65535`).
    Allowed { x_norm: u16, y_norm: u16 },
    /// Drop rejected with a concise user-facing reason.
    Blocked(&'static str),
}

/// Validated OS file drop payload ready for the `PIFS` `offer_files` transport hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingFileDrop {
    pub(crate) viewer_generation: u64,
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) x_norm: u16,
    pub(crate) y_norm: u16,
}

/// Active OS file drag hover snapshot shown over the fitted video rect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileDropHover {
    pub(crate) decision: FileDropDecision,
    pub(crate) file_count: usize,
}

/// Summary of the most recent `PIFS` file-drop lifecycle event for UI feedback and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileDropStatus {
    Sending {
        count: usize,
        peer: String,
    },
    EagerCompleted {
        transfer_id: u64,
        total_entries: usize,
        total_bytes: u64,
    },
    LazyMountActive {
        transfer_id: u64,
        total_entries: usize,
        total_bytes: u64,
        mount_confirmed: bool,
        mount_label: Option<String>,
    },
    LazyMountClosed {
        transfer_id: u64,
        closure: LazyOfferClosure,
    },
    Rejected {
        reason: String,
    },
    Unsupported {
        message: String,
    },
    Failed {
        error: String,
    },
}

pub(crate) fn format_entry_count(count: usize) -> String {
    if count == 1 {
        "1 file".to_owned()
    } else {
        format!("{count} files")
    }
}

pub(crate) fn format_byte_count(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MIB {
        format!("{:.1} KB", b / KIB)
    } else if b < GIB {
        format!("{:.1} MB", b / MIB)
    } else {
        format!("{:.1} GB", b / GIB)
    }
}

impl FileDropStatus {
    /// Human-readable status text shown in the viewer notice bar.
    #[must_use]
    pub(crate) fn format_notice(&self, peer: &str) -> String {
        match self {
            Self::Sending { count, peer } => {
                format!("Sending {} to {peer}", format_entry_count(*count))
            }
            Self::EagerCompleted {
                total_entries,
                total_bytes,
                ..
            } => format!(
                "Sent {} ({}) to {peer}",
                format_entry_count(*total_entries),
                format_byte_count(*total_bytes)
            ),
            Self::LazyMountActive {
                total_entries,
                total_bytes,
                mount_confirmed,
                mount_label,
                ..
            } => {
                let entries = format_entry_count(*total_entries);
                let bytes = format_byte_count(*total_bytes);
                if *mount_confirmed {
                    let custom_label = mount_label
                        .as_deref()
                        .map(str::trim)
                        .filter(|l| !l.is_empty() && *l != "Plugged-In Share");
                    match custom_label {
                        Some(label) => format!("Mounted {entries} ({bytes}) on {peer} ({label})"),
                        None => format!("Mounted {entries} ({bytes}) on {peer}"),
                    }
                } else {
                    format!("Sharing {entries} ({bytes}) on demand with {peer}")
                }
            }
            Self::LazyMountClosed { closure, .. } => match closure {
                LazyOfferClosure::HostClosed => {
                    format!("Stopped sharing on demand with {peer}")
                }
                LazyOfferClosure::Revoked => "On-demand share revoked".to_owned(),
                LazyOfferClosure::Cancelled(reason) => {
                    format!("On-demand share cancelled: {}", clean_error_text(reason))
                }
                LazyOfferClosure::Failed(err) => {
                    format!("On-demand share failed: {}", clean_error_text(err))
                }
            },
            Self::Rejected { reason } => format!("File drop rejected: {reason}"),
            Self::Unsupported { message } => {
                format!("File drop unsupported: {}", clean_error_text(message))
            }
            Self::Failed { error } => format!("File drop failed: {}", clean_error_text(error)),
        }
    }
}

/// Live progress snapshot for an outgoing `PIFS` transfer tracked in [`FileDropState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InflightFileTransfer {
    pub(crate) transfer_id: u64,
    pub(crate) files_completed: u32,
    pub(crate) total_files: u32,
    pub(crate) bytes_transferred: u64,
    pub(crate) total_bytes: u64,
    pub(crate) bytes_per_sec: u64,
}

impl From<PifsTransferProgress> for InflightFileTransfer {
    fn from(progress: PifsTransferProgress) -> Self {
        Self {
            transfer_id: progress.transfer_id,
            files_completed: progress.files_completed,
            total_files: progress.total_files,
            bytes_transferred: progress.bytes_transferred,
            total_bytes: progress.total_bytes,
            bytes_per_sec: progress.bytes_per_sec,
        }
    }
}

/// Active Rung 2 lazy mount displayed inside the interactive mount-manager popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveLazyMountUi {
    pub(crate) transfer_id: u64,
    pub(crate) label: String,
    pub(crate) total_entries: usize,
    pub(crate) total_bytes: u64,
    pub(crate) mount_confirmed: bool,
}

/// Optional live session hook that forwards validated drops to `PIFS` `offer_files`.
pub(crate) type FileDropSink = Arc<dyn Fn(&PendingFileDrop) -> Result<(), String> + Send + Sync>;

/// Callback receiving asynchronous `PIFS` outcome updates tagged with `viewer_generation`.
pub(crate) type FileDropStatusCallback = Arc<dyn Fn(u64, FileDropStatus) + Send + Sync>;

/// Callback receiving throttled live `PIFS` progress updates tagged with `viewer_generation`.
pub(crate) type FileDropProgressCallback = Arc<dyn Fn(u64, PifsTransferProgress) + Send + Sync>;

/// Callback clearing an in-flight `PIFS` transfer entry tagged with `(viewer_generation, transfer_id)`.
pub(crate) type FileDropFinishCallback = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Callback invoking cancel or unmount for a specific `transfer_id` on the active viewer handle.
pub(crate) type FileDropTransferAction = Arc<dyn Fn(u64) -> bool + Send + Sync>;

enum MonitorStep {
    Outcome(Result<ViewerFileDropOutcome, tokio::sync::oneshot::error::RecvError>),
    Progress(
        Option<(
            tokio::sync::watch::Receiver<PifsTransferProgress>,
            PifsTransferProgress,
        )>,
    ),
}

async fn await_next_pifs_progress(
    mut rx: tokio::sync::watch::Receiver<PifsTransferProgress>,
) -> Option<(
    tokio::sync::watch::Receiver<PifsTransferProgress>,
    PifsTransferProgress,
)> {
    rx.changed().await.ok()?;
    let snap = rx.borrow_and_update().clone();
    Some((rx, snap))
}

/// Build a [`FileDropSink`] wired to a live [`PinnedViewerHandle`], forwarding throttled
/// `PIFS` progress updates, terminal cleanup, and async outcomes (plus Rung 2 lazy mount closure
/// reasons) through callbacks.
///
/// The sink holds only a [`Weak`] reference to `handle` and drops any temporary strong clone
/// before spawning the outcome monitor thread so the monitor can never retain the final
/// `Arc<PinnedViewerHandle>` across teardown.
pub(crate) fn make_pinned_viewer_file_drop_sink_with_callbacks(
    handle: Weak<PinnedViewerHandle>,
    on_status: FileDropStatusCallback,
    on_progress: FileDropProgressCallback,
    on_finish: FileDropFinishCallback,
) -> FileDropSink {
    Arc::new(move |pending| {
        let Some(viewer) = handle.upgrade() else {
            return Err("Viewer session closed".into());
        };
        let lazy_supported = viewer.pifs_capabilities().is_none_or(|c| c.lazy_mount);
        let (rx, mut progress_rx) = viewer.send_file_drop_with_progress(
            pending.paths.clone(),
            DropOrigin::CanvasDrop,
            Some(DropTargetHint {
                x_norm: pending.x_norm,
                y_norm: pending.y_norm,
            }),
            PIFS_DEFAULT_MAX_QUOTA_BYTES,
            lazy_supported,
        );
        // Synchronously read transfer_id before releasing the temporary strong handle.
        let initial_progress = progress_rx.borrow_and_update().clone();
        let transfer_id = initial_progress.transfer_id;
        // Never keep a strong `Arc<PinnedViewerHandle>` alive inside the monitor thread.
        drop(viewer);
        let drop_generation = pending.viewer_generation;
        let on_status = Arc::clone(&on_status);
        let on_progress = Arc::clone(&on_progress);
        let on_finish = Arc::clone(&on_finish);
        #[expect(
            clippy::disallowed_methods,
            reason = "home(state::make_pinned_viewer_file_drop_sink_with_callbacks): `plugged-in-pifs-outcome` worker drives the current-thread runtime off the drop path"
        )]
        let spawned = std::thread::Builder::new()
            .name("plugged-in-pifs-outcome".into())
            .spawn(move || {
                let outcome = match tokio::runtime::Builder::new_current_thread().build() {
                    Ok(rt) => rt.block_on(async move {
                        let mut outcome_rx = std::pin::pin!(rx);
                        let mut prog_opt = Some(progress_rx);
                        let mut sent_initial = false;
                        loop {
                            let mut prog_fut = prog_opt
                                .take()
                                .map(|p| Box::pin(await_next_pifs_progress(p)));
                            let step = std::future::poll_fn(|cx| {
                                if let std::task::Poll::Ready(res) = outcome_rx.as_mut().poll(cx) {
                                    return std::task::Poll::Ready(MonitorStep::Outcome(res));
                                }
                                if !sent_initial {
                                    sent_initial = true;
                                    on_progress(drop_generation, initial_progress.clone());
                                }
                                if let Some(pf) = prog_fut.as_mut()
                                    && let std::task::Poll::Ready(ev) = pf.as_mut().poll(cx)
                                {
                                    return std::task::Poll::Ready(MonitorStep::Progress(ev));
                                }
                                std::task::Poll::Pending
                            })
                            .await;
                            match step {
                                MonitorStep::Outcome(res) => break res,
                                MonitorStep::Progress(Some((rx_back, snap))) => {
                                    on_progress(drop_generation, snap);
                                    prog_opt = Some(rx_back);
                                }
                                MonitorStep::Progress(None) => {
                                    prog_opt = None;
                                }
                            }
                        }
                    }),
                    Err(_) => rx.blocking_recv(),
                };
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        on_finish(drop_generation, transfer_id);
                        on_status(
                            drop_generation,
                            FileDropStatus::Failed {
                                error: "transfer channel closed before completion".into(),
                            },
                        );
                        return;
                    }
                };
                match outcome {
                    ViewerFileDropOutcome::EagerCompleted {
                        transfer_id,
                        total_entries,
                        total_bytes,
                    } => {
                        on_finish(drop_generation, transfer_id);
                        on_status(
                            drop_generation,
                            FileDropStatus::EagerCompleted {
                                transfer_id,
                                total_entries,
                                total_bytes,
                            },
                        );
                    }
                    ViewerFileDropOutcome::LazyMountActive {
                        transfer_id,
                        total_entries,
                        total_bytes,
                        mount_confirmed,
                        mount_label,
                        handle,
                    } => {
                        on_finish(drop_generation, transfer_id);
                        on_status(
                            drop_generation,
                            FileDropStatus::LazyMountActive {
                                transfer_id,
                                total_entries,
                                total_bytes,
                                mount_confirmed,
                                mount_label,
                            },
                        );
                        let closure = match tokio::runtime::Builder::new_current_thread().build() {
                            Ok(rt) => rt.block_on(handle.wait_closed()),
                            Err(err) => LazyOfferClosure::Failed(format!(
                                "cannot monitor lazy mount: {err}"
                            )),
                        };
                        on_status(
                            drop_generation,
                            FileDropStatus::LazyMountClosed {
                                transfer_id,
                                closure,
                            },
                        );
                    }
                    ViewerFileDropOutcome::Rejected(reason) => {
                        on_finish(drop_generation, transfer_id);
                        on_status(
                            drop_generation,
                            FileDropStatus::Rejected {
                                reason: reason.to_string(),
                            },
                        );
                    }
                    ViewerFileDropOutcome::Unsupported(message) => {
                        on_finish(drop_generation, transfer_id);
                        on_status(drop_generation, FileDropStatus::Unsupported { message });
                    }
                    ViewerFileDropOutcome::Failed(err) => {
                        on_finish(drop_generation, transfer_id);
                        on_status(
                            drop_generation,
                            FileDropStatus::Failed {
                                error: err.to_string(),
                            },
                        );
                    }
                }
            });
        if let Err(err) = spawned {
            return Err(format!("could not start file drop monitor: {err}"));
        }
        Ok(())
    })
}

/// Build a [`FileDropSink`] wired to a live [`PinnedViewerHandle`], forwarding async `PIFS`
/// outcomes (and Rung 2 lazy mount closure reasons) through `on_status`.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn make_pinned_viewer_file_drop_sink_with_callback(
    handle: Weak<PinnedViewerHandle>,
    on_status: FileDropStatusCallback,
) -> FileDropSink {
    make_pinned_viewer_file_drop_sink_with_callbacks(
        handle,
        on_status,
        Arc::new(|_, _| {}),
        Arc::new(|_, _| {}),
    )
}

/// Build a production [`FileDropSink`] wired to `handle` that delivers async `PIFS` progress and
/// status updates back into `ViewerState` via `app.update_if`, guarded by both `viewer_generation`
/// and the optional `SessionHandle` generation fence.
pub(crate) fn make_pinned_viewer_file_drop_sink(
    handle: Weak<PinnedViewerHandle>,
    app: AppHandle<ViewerState>,
    session_fence: Option<(Arc<AtomicU64>, u64)>,
) -> FileDropSink {
    let status_app = app.clone();
    let status_fence = session_fence.clone();
    let on_status: FileDropStatusCallback = Arc::new(move |drop_generation, status| {
        if let Some((current, expected)) = &status_fence
            && current.load(Ordering::Acquire) != *expected
        {
            return;
        }
        let fence = status_fence.clone();
        status_app.update_if(move |st, _tx| {
            if let Some((current, expected)) = &fence
                && current.load(Ordering::Acquire) != *expected
            {
                return false;
            }
            st.apply_file_drop_status(drop_generation, status)
        });
    });
    let progress_app = app.clone();
    let progress_fence = session_fence.clone();
    let on_progress: FileDropProgressCallback = Arc::new(move |drop_generation, progress| {
        if let Some((current, expected)) = &progress_fence
            && current.load(Ordering::Acquire) != *expected
        {
            return;
        }
        let fence = progress_fence.clone();
        progress_app.update_if(move |st, _tx| {
            if let Some((current, expected)) = &fence
                && current.load(Ordering::Acquire) != *expected
            {
                return false;
            }
            st.apply_file_drop_progress(drop_generation, progress)
        });
    });
    let finish_fence = session_fence;
    let on_finish: FileDropFinishCallback = Arc::new(move |drop_generation, transfer_id| {
        if let Some((current, expected)) = &finish_fence
            && current.load(Ordering::Acquire) != *expected
        {
            return;
        }
        let fence = finish_fence.clone();
        app.update_if(move |st, _tx| {
            if let Some((current, expected)) = &fence
                && current.load(Ordering::Acquire) != *expected
            {
                return false;
            }
            st.finish_file_drop_transfer(drop_generation, transfer_id)
        });
    });
    make_pinned_viewer_file_drop_sink_with_callbacks(handle, on_status, on_progress, on_finish)
}

/// Viewer-side OS file drag-and-drop state, fail-closed hover overlay, and deterministic queue.
#[derive(Default)]
pub(crate) struct FileDropState {
    pub(crate) hover: Option<FileDropHover>,
    pub(crate) queue: Vec<PendingFileDrop>,
    pub(crate) last_decision: Option<FileDropDecision>,
    pub(crate) last_status: Option<FileDropStatus>,
    pub(crate) inflight_transfers: BTreeMap<u64, InflightFileTransfer>,
    pub(crate) active_mounts: BTreeMap<u64, ActiveLazyMountUi>,
    pub(crate) mount_popover_open: bool,
    pub(crate) active_lazy_mounts: usize,
    pub(crate) confirmed_lazy_mount_ids: BTreeSet<u64>,
    cancel_cb: Option<FileDropTransferAction>,
    unmount_cb: Option<FileDropTransferAction>,
    actions_generation: Option<u64>,
    sink: Option<FileDropSink>,
    sink_generation: Option<u64>,
}

impl fmt::Debug for FileDropState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileDropState")
            .field("hover", &self.hover)
            .field("queue", &self.queue)
            .field("last_decision", &self.last_decision)
            .field("last_status", &self.last_status)
            .field("inflight_transfers", &self.inflight_transfers.len())
            .field("active_mounts", &self.active_mounts.len())
            .field("mount_popover_open", &self.mount_popover_open)
            .field("active_lazy_mounts", &self.active_lazy_mounts)
            .field(
                "confirmed_lazy_mounts",
                &self.confirmed_lazy_mount_ids.len(),
            )
            .field("has_cancel_cb", &self.cancel_cb.is_some())
            .field("has_unmount_cb", &self.unmount_cb.is_some())
            .field("actions_generation", &self.actions_generation)
            .field("has_sink", &self.sink.is_some())
            .field("sink_generation", &self.sink_generation)
            .finish()
    }
}

impl FileDropState {
    /// Clear active drag hover state. Returns `true` if hover was active.
    pub(crate) fn clear_hover(&mut self) -> bool {
        self.hover.take().is_some()
    }

    /// Clear all hover, queue, decision, status, transfer, mount, action, and sink state when a
    /// viewer resets, stops, or retires.
    pub(crate) fn reset(&mut self) {
        self.hover = None;
        self.queue.clear();
        self.last_decision = None;
        self.last_status = None;
        self.inflight_transfers.clear();
        self.active_mounts.clear();
        self.mount_popover_open = false;
        self.active_lazy_mounts = 0;
        self.confirmed_lazy_mount_ids.clear();
        self.cancel_cb = None;
        self.unmount_cb = None;
        self.actions_generation = None;
        self.sink = None;
        self.sink_generation = None;
    }

    /// Install live cancel & unmount callbacks pinned to `generation`.
    pub(crate) fn set_actions(
        &mut self,
        generation: u64,
        cancel_cb: FileDropTransferAction,
        unmount_cb: FileDropTransferAction,
    ) {
        self.cancel_cb = Some(cancel_cb);
        self.unmount_cb = Some(unmount_cb);
        self.actions_generation = Some(generation);
    }

    /// Install a live session sink (e.g., `PIFS` `offer_files`) pinned to `generation`.
    pub(crate) fn set_sink(&mut self, generation: u64, sink: FileDropSink) {
        self.sink = Some(sink);
        self.sink_generation = Some(generation);
    }

    /// Remove any active session drop sink on disconnect, reset, or exit.
    pub(crate) fn clear_sink(&mut self) {
        self.sink = None;
        self.sink_generation = None;
    }

    /// Whether a session drop sink is currently installed.
    #[must_use]
    pub(crate) fn has_sink(&self) -> bool {
        self.sink.is_some()
    }

    /// Whether a session drop sink is currently installed for `current_generation`.
    #[must_use]
    pub(crate) fn has_sink_for_generation(&self, current_generation: u64) -> bool {
        self.sink.is_some() && self.sink_generation == Some(current_generation)
    }

    /// Dispatch a drop only if both the payload and installed sink match `current_generation`.
    pub(crate) fn dispatch(
        &self,
        pending: &PendingFileDrop,
        current_generation: u64,
    ) -> Option<Result<(), String>> {
        if pending.viewer_generation != current_generation
            || self.sink_generation != Some(current_generation)
        {
            return None;
        }
        let sink = self.sink.clone()?;
        Some(sink(pending))
    }

    /// Drain queued drops, discarding any stamped with a prior `viewer_generation`.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "called by the live session hook once plugged-in git pin is bumped"
        )
    )]
    pub(crate) fn drain_queued(&mut self, current_generation: u64) -> Vec<PendingFileDrop> {
        std::mem::take(&mut self.queue)
            .into_iter()
            .filter(|drop| drop.viewer_generation == current_generation)
            .collect()
    }

    /// Inspect queued drops in tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn queued(&self) -> &[PendingFileDrop] {
        &self.queue
    }
}

/// Active agent-authorized seat viewer, as shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SeatViewerSummary {
    pub(crate) session_id: String,
    pub(crate) host_label: String,
    pub(crate) interactive: bool,
}

/// Reason capture is forcibly exited without a user-initiated release pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureExitReason {
    FocusLost,
    ViewOnly,
    Disconnect,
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
    /// `true` while the local viewer pointer is inside the fitted video rectangle (`fit_rect`).
    pub(crate) pointer_in_video_rect: bool,
    /// Monotonic counter incremented whenever a viewer session starts, resets, disconnects,
    /// stops, or tears down, fencing pending OS file drops to their originating session.
    pub(crate) viewer_generation: u64,
    /// OS file drag-and-drop hover state, pluggable sink, and deterministic pending drop queue.
    pub(crate) file_drop: FileDropState,
    /// Tracks whether a physical host mouse moved while the local viewer pointer was idle.
    pub(crate) host_takeover: HostTakeoverDetector,
    /// Last absolute pointer coordinates (`0..=65535`) forwarded to the host (used for pre-scroll
    /// `MouseAbs` sync in `plugged_in_desktop_surface::wheel::encode_wheel_event`).
    pub(crate) last_synced_abs: Option<(u16, u16)>,
    /// `true` while a pinch gesture started in the viewer canvas is active on the host so
    /// mid-gesture drift into letterbox bars keeps Rune's gesture ownership alive and gate
    /// close/reopen starts cleanly with a fresh `Began`.
    pub(crate) pinch_active: bool,
    /// Client-side stateful keyboard shortcut translator running before `forward_key`.
    pub(crate) key_translator: KeyTranslator,
    /// Three-tier input capture state machine (`Uncaptured`, `KeyboardCaptured`, `PointerLocked`).
    pub(crate) capture: CaptureState,
    /// False-positive-free auto-pointer-lock / auto-unlock detector driven by `PICR` visibility.
    pub(crate) auto_lock: AutoPointerLockDetector,
    /// Automatically engage Tier 3 FPS pointer lock when a remote game hides its cursor.
    pub(crate) auto_pointer_lock_enabled: bool,
    /// Automatically switch `KeyTranslator` to 1:1 `Physical` while Tier 3 pointer lock is active
    /// and restore the previous profile on exit.
    pub(crate) auto_physical_keys_on_lock: bool,
    /// Profile saved before entering Tier 3 so exiting restores the user's preferred profile.
    pub(crate) saved_profile_before_lock: Option<KeyboardProfile>,
    /// Short-lived top-centre capture HUD pill `(message, expires_monotonic_us)` (2.2 s TTL).
    pub(crate) capture_hud_message: Option<(&'static str, u64)>,
    /// `true` while this Rune window is the OS key / focused window.
    pub(crate) window_is_focused: bool,
    /// Relative pointer sensitivity multiplier in Tier 3 FPS pointer lock (default `1.0`).
    pub(crate) pointer_lock_sensitivity: f32,
    /// Cumulative relative mouse accumulator for Rune's zero-TCC `PointerMode::locked()` fallback.
    pub(crate) mouse_accum: RelativeMouseAccumulator,
    /// `true` once at least one `PICR` cursor sample arrived on the active stream.
    pub(crate) has_remote_cursor_sample: bool,
    /// Tracks whether the viewer is currently in native fullscreen immersive mode (`view()` syncs).
    pub(crate) immersive_fullscreen: AtomicBool,
    /// Previous fullscreen flag observed by `poll_viewer` (used for edge-triggered auto-Tier-2).
    pub(crate) was_immersive_fullscreen: bool,
    /// Pending `PointerMode` transition flushed immediately to the next available `Tx` / `poll`.
    pub(crate) pending_pointer_mode: Option<PointerMode>,
    /// Cached non-prompting macOS Accessibility trust state (refreshed on capture entry / focus).
    #[cfg_attr(
        not(any(target_os = "macos", test)),
        allow(dead_code, reason = "macOS-only helper exercised in tests")
    )]
    pub(crate) macos_ax_trusted: bool,
    /// Lock-free bridge connecting the RT macOS `CGEventTap` thread to the active viewer and UI.
    pub(crate) rt_bridge: Arc<RtTapBridge>,
    /// Optional viewer-scoped macOS `CGEventTap` (lazily started only when TCC is already granted).
    #[cfg(target_os = "macos")]
    pub(crate) mac_tap: MacTapController,
    /// Top-left of the hardware cursor glyph inside `viewer-capture`, in points. Bound with
    /// `El::live_offset`, so a 120 Hz `PICR` move redraws the overlay without re-running the view.
    /// Every write to `cursor`, `viewport_size` or the stream size calls
    /// [`Self::sync_cursor_offset`].
    pub(crate) cursor_offset: Live<[f32; 2]>,
    pub(crate) viewport_size: [f32; 2],
    pub(crate) show_hud: bool,
    pub(crate) quality_preset: QualityPreset,
    /// Toggleable 10 Hz waterfall diagnostics / stress HUD (ADR-006).
    pub(crate) waterfall: WaterfallHud,
    pub(crate) input_forwarding: bool,
    /// HUD/UI display snapshot of forwarded input events, synced from `input_events_sent_live`
    /// on the 250 ms `on_stats` tick so pointer/drag/wheel events stay `Tx::live_only()`.
    pub(crate) input_events_sent: u64,
    pub(crate) input_events_sent_live: AtomicU64,
    /// Monotonic wire sequence counter shared between UI-thread input and `rt_bridge`.
    pub(crate) shared_input_seq: Arc<AtomicU64>,
    pub(crate) input_seq: u64,
    /// Keys and buttons held on the host. The view never reads it, so key and button
    /// handlers stay `Tx::live_only()`.
    pub(crate) remote_held: RemoteHeld,
    /// Physical keys a local shortcut took on their first press. A key stays here until it
    /// comes up, so its auto-repeats and its release never reach the host, whatever the
    /// modifiers do in between. The view never reads it.
    pub(crate) consumed_keys: Vec<PhysicalKeyCode>,
    /// Everything sent to the input wire, in order (test observation only).
    #[cfg(test)]
    pub(crate) wire_log: Vec<WireInput>,
    pub(crate) host_source: HostSourceMode,
    pub(crate) host_target: Option<String>,
    pub(crate) peer_addr_input: TextEdit,
    pub(crate) host_streaming: bool,
    pub(crate) host_status: Option<String>,
    pub(crate) video_peer_connected: bool,
    /// Address of the connected screen peer, kept for the disconnect card.
    pub(crate) video_peer_addr: Option<SocketAddr>,
    /// The lost session and the attempts to bring it back, as the viewer shows them.
    pub(crate) reconnect: ReconnectUiState,
    pub(crate) video_host_injected: u64,
    pub(crate) seat_agent_connected: bool,
    pub(crate) seat_agent_error: Option<String>,
    pub(crate) seat_socket_path: String,
    pub(crate) seat_descriptor: Option<SeatDescriptor>,
    pub(crate) topology: TopologyState,
    pub(crate) permissions: PermissionReport,
    /// `true` while the cold-start permission probe is still in flight on live launch.
    pub(crate) permissions_probing: bool,
    pub(crate) appearance: ColorScheme,
    /// Explicit CLI harness listen address; `None` in production seat mode (no direct listener).
    pub(crate) listen_addr: Option<String>,
    /// Active agent-authorized seat viewer session, if any.
    pub(crate) seat_viewer: Option<SeatViewerSummary>,
    pub(crate) flight_out_path: Option<PathBuf>,
    pub(crate) is_fixture_scene: bool,
    pub(crate) last_disconnect_summary: Option<crate::link_hud::RedactedAttemptInput>,
    pub(crate) notice: Option<String>,
    pub(crate) session: Option<SessionHandle>,
    pub(crate) io_fabric: IoFabricPanelState,
    pub(crate) io_fabric_worker: Option<IoFabricWorkerHandle>,
    pub(crate) io_fabric_last_synced_focus: FocusSync,
    pub(crate) rune_trace: Option<crate::rune_trace::RuneTraceHandle>,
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
        let shared_input_seq = Arc::new(AtomicU64::new(0));
        let rt_bridge = Arc::new(RtTapBridge::new(
            Arc::new(ArcSwapOption::empty()),
            Arc::clone(&shared_input_seq),
        ));
        let state = Self {
            tab: ShellTab::Viewer,
            surface: NativeSurface::new(),
            status: ConnectionStatus::Waiting,
            telemetry: StreamTelemetry::default(),
            viewer_drops: None,
            viewer_telemetry: None,
            cursor: CursorOverlayState::default(),
            pointer_in_video_rect: false,
            viewer_generation: 0,
            file_drop: FileDropState::default(),
            host_takeover: HostTakeoverDetector::new(),
            last_synced_abs: None,
            pinch_active: false,
            key_translator: KeyTranslator::new(default_keyboard_profile()),
            capture: CaptureState::new(),
            auto_lock: AutoPointerLockDetector::new(),
            auto_pointer_lock_enabled: true,
            auto_physical_keys_on_lock: true,
            saved_profile_before_lock: None,
            capture_hud_message: None,
            window_is_focused: true,
            pointer_lock_sensitivity: 1.0,
            mouse_accum: RelativeMouseAccumulator::default(),
            has_remote_cursor_sample: false,
            immersive_fullscreen: AtomicBool::new(false),
            was_immersive_fullscreen: false,
            pending_pointer_mode: None,
            macos_ax_trusted: false,
            rt_bridge,
            #[cfg(target_os = "macos")]
            mac_tap: MacTapController::new(),
            cursor_offset: Live::new([0.0, 0.0]),
            viewport_size: [1280.0, 720.0],
            show_hud: true,
            quality_preset: QualityPreset::Auto,
            waterfall: WaterfallHud::default(),
            input_forwarding: true,
            input_events_sent: 0,
            input_events_sent_live: AtomicU64::new(0),
            shared_input_seq,
            input_seq: 0,
            remote_held: RemoteHeld::default(),
            consumed_keys: Vec::new(),
            #[cfg(test)]
            wire_log: Vec::new(),
            host_source: HostSourceMode::Display,
            host_target: None,
            peer_addr_input: TextEdit::new("192.168.0.65:24940"),
            host_streaming: false,
            host_status: None,
            video_peer_connected: false,
            video_peer_addr: None,
            reconnect: ReconnectUiState::default(),
            video_host_injected: 0,
            seat_agent_connected: true,
            seat_agent_error: None,
            seat_socket_path,
            seat_descriptor: Some(descriptor),
            topology: TopologyState::default(),
            permissions,
            permissions_probing: false,
            appearance: ColorScheme::Dark,
            listen_addr: None,
            seat_viewer: None,
            flight_out_path: None,
            is_fixture_scene: false,
            last_disconnect_summary: None,
            notice: None,
            session: None,
            io_fabric: IoFabricPanelState::default(),
            io_fabric_worker: None,
            io_fabric_last_synced_focus: FocusSync::default(),
            rune_trace: None,
        };
        state.sync_cursor_offset();
        state
    }
}

impl ViewerState {
    fn reset_file_drop_session(&mut self) {
        self.viewer_generation = self.viewer_generation.wrapping_add(1);
        self.file_drop.reset();
    }

    pub(crate) fn reset_viewer(&mut self) {
        self.status = ConnectionStatus::Waiting;
        self.video_peer_connected = false;
        self.video_peer_addr = None;
        self.reconnect.on_viewer_reset();
        // The session these keys were held in is gone. A retired viewer released them on the
        // host when it shut down. A disconnect goes through `release_all_for_scope` first.
        self.remote_held.clear();
        self.key_translator.reset();
        self.exit_capture_without_release(CaptureExitReason::Disconnect);
        self.last_synced_abs = None;
        self.pinch_active = false;
        self.pointer_in_video_rect = false;
        self.reset_file_drop_session();
        self.has_remote_cursor_sample = false;
        self.host_takeover.reset();
        self.cursor.clear_on_disconnect();
        self.seat_viewer = None;
        self.quality_preset = QualityPreset::Auto;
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

    /// A new viewer starts: the stream state is reset, and the session the user dismissed is
    /// history. What this viewer reports, its disconnect included, is shown again.
    pub(crate) fn note_viewer_started(&mut self) {
        self.reset_viewer();
        self.reconnect.dismissed = false;
    }

    /// Record a newly installed pinned seat viewer on the UI thread, reconciling the displayed
    /// quality preset from `SessionHandle`'s authoritative atomic state so genuine reconnects
    /// restore the active preset after [`Self::note_viewer_started`] reset the view, while fresh
    /// sessions display `Auto`.
    pub(crate) fn apply_pinned_viewer_installed(
        &mut self,
        summary: SeatViewerSummary,
        quality_preset: QualityPreset,
    ) {
        self.quality_preset = quality_preset;
        self.seat_viewer = Some(summary);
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

    /// Resolve the single-cursor rendering decision (native OS cursor + whether the remote `PICR`
    /// overlay should be mounted) for the viewer canvas.
    #[must_use]
    pub(crate) fn viewer_cursor_decision(&self) -> ViewerCursorDecision {
        let stream_active = self.status != ConnectionStatus::Waiting && !self.status.blocks_input();
        let can_send_input = stream_active && self.input_forwarding;
        let effective_visible = if self.cursor.local_override_until_us != 0 && self.cursor.seq != 0
        {
            self.cursor.remote_visible
        } else {
            self.cursor.visible
        };
        resolve_viewer_cursor(ViewerCursorInputs {
            can_send_input,
            pointer_locked: self.capture.is_pointer_locked(),
            pointer_in_video_rect: self.pointer_in_video_rect,
            picr_renders_overlay: self.cursor.owner.picr_renders_overlay(),
            host_visible: stream_active && effective_visible,
            host_shape_code: cursor_shape_code(self.cursor.shape),
            host_cursor_takeover: self.host_takeover.is_takeover(),
        })
    }

    /// Coarse view-rebuild key for cursor rendering: changes only when the native canvas cursor,
    /// overlay mount state, or mounted overlay shape actually changes.
    #[must_use]
    pub(crate) fn viewer_cursor_render_key(&self) -> (ViewerCursorDecision, Option<CursorShape>) {
        let decision = self.viewer_cursor_decision();
        let overlay_shape = decision.mount_remote_overlay.then_some(self.cursor.shape);
        (decision, overlay_shape)
    }

    /// Apply a remote `PICR` cursor update and move the overlay through its `Live` binding.
    /// Returns `true` only when the view must re-run: the effective native cursor, overlay mount
    /// state, host takeover state, or mounted glyph shape changed. Sub-pixel jitter within the
    /// same quantised cell is suppressed so it never wakes the renderer.
    pub(crate) fn apply_remote_cursor(&mut self, cursor: CursorUpdate, now_us: u64) -> bool {
        let in_order = cursor.seq == 0
            || self.cursor.seq == 0
            || cursor.seq.wrapping_sub(self.cursor.seq) <= (u32::MAX / 2);
        let before_glyph = self.cursor.glyph();
        let before_render = self.viewer_cursor_render_key();
        if self.cursor.apply_remote(cursor, now_us) {
            self.sync_cursor_offset();
        }
        if in_order && cursor.owner.picr_renders_overlay() {
            self.has_remote_cursor_sample = true;
            self.host_takeover.on_host_sample(
                cursor.norm_x,
                cursor.norm_y,
                self.cursor.remote_visible,
                now_us,
            );
        } else if in_order && !cursor.owner.picr_renders_overlay() {
            self.has_remote_cursor_sample = false;
            self.auto_lock.reset();
        }
        self.cursor.glyph() != before_glyph || self.viewer_cursor_render_key() != before_render
    }

    /// The local pointer moved over the stream: show the cursor there at once, hold position
    /// authority for [`LOCAL_CURSOR_AUTHORITY_US`], reclaim control from any host takeover, and
    /// schedule the reconciliation that hands the cursor back to the remote position when the
    /// pointer rests.
    pub(crate) fn apply_local_pointer(&mut self, norm_x: f32, norm_y: f32, now_us: u64) {
        self.host_takeover.on_local_move(norm_x, norm_y, now_us);
        if self.cursor.apply_local_pointer(norm_x, norm_y, now_us) {
            self.sync_cursor_offset();
        }
        let deadline_us = self.cursor.local_override_until_us;
        if deadline_us != 0
            && let Some(sess) = &self.session
        {
            sess.arm_idle_cursor(deadline_us);
        }
    }

    /// The local pointer has rested for [`LOCAL_CURSOR_AUTHORITY_US`]: move the overlay to the
    /// last remote `PICR` position through its `Live` binding and check whether a distant host
    /// cursor triggers takeover. Returns `true` only when the view must re-run because the native
    /// cursor or mounted overlay state changed. A move alone redraws the overlay and rebuilds
    /// nothing.
    pub(crate) fn reconcile_idle_cursor(&mut self, now_us: u64) -> bool {
        let before_glyph = self.cursor.glyph();
        let before_render = self.viewer_cursor_render_key();
        if self.cursor.reconcile_local_override(now_us) {
            self.sync_cursor_offset();
        }
        if self.cursor.owner.picr_renders_overlay() {
            self.host_takeover.on_host_sample(
                self.cursor.remote_norm_x,
                self.cursor.remote_norm_y,
                self.cursor.remote_visible,
                now_us,
            );
        }
        self.cursor.glyph() != before_glyph || self.viewer_cursor_render_key() != before_render
    }

    /// Record the viewer canvas size from layout and keep the cursor glyph on its stream point.
    pub(crate) fn set_viewport_size(&mut self, size: [f32; 2]) {
        if (self.viewport_size[0] - size[0]).abs() < f32::EPSILON
            && (self.viewport_size[1] - size[1]).abs() < f32::EPSILON
        {
            return;
        }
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
        let shared_input_seq = Arc::new(AtomicU64::new(0));
        let rt_bridge = Arc::new(RtTapBridge::new(
            Arc::clone(&session.pinned_viewer_handle),
            Arc::clone(&shared_input_seq),
        ));
        rt_bridge.set_harness_session(session.harness_session.clone());
        let perms_handle = session.app.clone();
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
            topology: TopologyState::live(),
            permissions: pending_permission_report(),
            permissions_probing: true,
            flight_out_path,
            shared_input_seq,
            rt_bridge,
            session: Some(session),
            ..Self::default()
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "home(state::live): `plugged-in-perms-init` probe started once at app start"
        )]
        let _ = std::thread::Builder::new()
            .name("plugged-in-perms-init".into())
            .spawn(move || {
                let report = probe_local_permissions();
                perms_handle.update_if(move |st, _| {
                    if st.seat_agent_connected {
                        return false;
                    }
                    let was_probing = std::mem::replace(&mut st.permissions_probing, false);
                    if !was_probing && st.permissions == report {
                        return false;
                    }
                    st.permissions = report;
                    true
                });
            });
        s.sync_diagnostics_ticker_mode();
        #[cfg(target_os = "macos")]
        {
            // Non-prompting read only — NEVER prompt macOS Accessibility on startup!
            s.macos_ax_trusted = plugged_in_platform::macos_accessibility_trusted();
        }
        s.telemetry.peer_label = listen_addr.map_or_else(
            || SEAT_MODE_PEER_LABEL.to_owned(),
            |addr| format!("listening on {addr}"),
        );
        s
    }

    #[must_use]
    pub(crate) fn with_show_hud(mut self, show_hud: bool) -> Self {
        self.show_hud = show_hud;
        self.sync_diagnostics_ticker_mode();
        self
    }

    /// Push whether HUD or waterfall diagnostics are currently visible on the Viewer tab to
    /// the background WAN HUD ticker (10 Hz when visible, 1 Hz when hidden).
    /// Suppressed while in native immersive fullscreen (where both overlays are hidden).
    pub(crate) fn sync_diagnostics_ticker_mode(&self) {
        let active = self.tab == ShellTab::Viewer
            && !self.immersive_fullscreen.load(Ordering::Acquire)
            && (self.show_hud || self.waterfall.visible);
        if let Some(sess) = &self.session {
            sess.set_diagnostics_active(active);
        }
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

    /// `true` when running live in production seat mode (no explicit `--listen` / `--host` harness).
    #[must_use]
    pub(crate) fn is_production_seat_mode(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|sess| !sess.has_harness_session())
    }

    /// `true` when `target` points at this viewer's own `--listen` socket (self-loopback).
    #[must_use]
    fn is_self_loopback_target(&self, target: SocketAddr) -> bool {
        let Some(listen_raw) = self.listen_addr.as_deref() else {
            return false;
        };
        let Ok(listen) = listen_raw.trim().parse::<SocketAddr>() else {
            return false;
        };
        if target.port() != listen.port() {
            return false;
        }
        target.ip() == listen.ip()
            || (target.ip().is_loopback()
                && (listen.ip().is_loopback() || listen.ip().is_unspecified()))
    }

    /// Toggle the Sidecar virtual display. Never flips attached state optimistically when the
    /// live session rejects the request or has not yet confirmed the change.
    pub(crate) fn toggle_virtual_display(&mut self) {
        let next = !self.topology.virtual_display_active;
        if let Some(sess) = &self.session {
            if !sess.has_harness_session() {
                self.notice =
                    Some("Virtual displays are not available in production seat mode yet.".into());
                return;
            }
            sess.send(SessionCommand::SetVirtualDisplay(next));
            self.notice = Some(if next {
                "Requested virtual display attachment via CLI harness; state updates once confirmed."
                    .into()
            } else {
                "Requested virtual display detach via CLI harness; state updates once confirmed."
                    .into()
            });
            return;
        }
        self.topology.virtual_display_active = next;
    }

    /// Validate `peer_addr_input` (`<ip:port>`, non-zero port) and start live outgoing sharing
    /// through the explicit CLI harness session.
    pub(crate) fn start_sharing_from_input(&mut self) {
        let raw = self.peer_addr_input.text.trim().to_owned();
        match raw.parse::<SocketAddr>() {
            Ok(addr) if addr.port() != 0 => {
                if self.is_production_seat_mode() {
                    self.host_streaming = false;
                    self.notice = Some(
                        "Direct host sharing needs the explicit CLI harness (--listen / --host). Production seat mode shares screens only through plugged-in-agent."
                            .into(),
                    );
                    return;
                }
                if self.is_self_loopback_target(addr) {
                    self.host_streaming = false;
                    let msg = format!(
                        "Cannot share to this viewer's own listen address ({addr}). Enter a different peer address."
                    );
                    self.host_status = Some(msg.clone());
                    self.notice = Some(msg);
                    return;
                }
                let local_perms = probe_local_permissions();
                if cfg!(target_os = "macos")
                    && self.session.is_some()
                    && self.host_source != HostSourceMode::Synthetic
                    && local_perms.is_missing(PermissionKind::ScreenRecording)
                {
                    let msg = format!(
                        "Screen Recording permission required for {} — opening System Settings; enable it and click Relaunch app.",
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
        self.sync_io_fabric_focus_target(next_remote, false);
    }

    /// Stop the active KVM session owned by `plugged-in-agent` via `seat.sock`.
    pub(crate) fn stop_seat_session(&mut self) {
        // A stop the user asked for is not a failure: no disconnect card follows it.
        self.clear_reconnect();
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
        if self.capture.is_captured() {
            self.exit_capture_without_release(CaptureExitReason::Disconnect);
            self.release_all_remote();
        }
        self.reset_file_drop_session();
        // A stop the user asked for is not a failure: no disconnect card follows it.
        self.clear_reconnect();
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

    /// The peer of the current session went away. Show why, remember who it was, and offer a
    /// manual reconnect. A manual reconnect that is still in flight stays in flight.
    pub(crate) fn note_disconnected(
        &mut self,
        reason: String,
        peer_label: Option<String>,
        peer_addr: Option<SocketAddr>,
    ) {
        self.status = ConnectionStatus::Disconnected;
        self.video_peer_connected = false;
        self.last_synced_abs = None;
        self.pinch_active = false;
        self.pointer_in_video_rect = false;
        self.reset_file_drop_session();
        self.has_remote_cursor_sample = false;
        self.host_takeover.reset();
        self.exit_capture_without_release(CaptureExitReason::Disconnect);
        let reconnect = &mut self.reconnect;
        reconnect.attempt = 0;
        reconnect.max_attempts = 0;
        reconnect.next_retry_ms = None;
        reconnect.reason = Some(reason);
        if peer_label.is_some() {
            reconnect.last_peer_label = peer_label;
        }
        if peer_addr.is_some() {
            reconnect.last_peer_addr = peer_addr;
        }
        reconnect.can_manual_reconnect = true;
        reconnect.dismissed = false;
    }

    /// Put the notice that says the peer went away in [`Self::notice`], and remember that
    /// this text is the disconnect notice (see [`Self::note_connected`]).
    pub(crate) fn show_disconnect_notice(&mut self, notice: String) {
        self.reconnect.disconnect_notice = Some(notice.clone());
        self.notice = Some(notice);
    }

    /// A peer connected, or the recovery owner reported the session back: nothing about the
    /// lost session is shown any more, and a reconnect request that is still in flight has
    /// ended. Its result will be dropped, and a viewer its owner presents later is refused.
    ///
    /// The notice that said the peer went away is cleared with the card. Any other notice
    /// stays.
    ///
    /// A stats tick never calls this: telemetry that trails a lost session says nothing
    /// about a new one.
    #[cfg(test)]
    pub(crate) fn note_connected(&mut self) {
        self.note_connected_for_scope(&ViewerScope::shared());
    }

    /// Generation-aware variant of [`Self::note_connected`]: clears the lost-session UI and
    /// revokes any unrelated in-flight reconnect, while allowing an early `on_peer_connected`
    /// from the reconnect's own starting viewer to complete installation.
    pub(crate) fn note_connected_for_scope(&mut self, scope: &ViewerScope) {
        if let Some(shown) = self.reconnect.disconnect_notice.take()
            && self.notice.as_deref() == Some(shown.as_str())
        {
            self.notice = None;
        }
        let was_in_flight = self.reconnect.in_flight;
        self.reconnect.clear();
        if was_in_flight && let Some(sess) = &self.session {
            sess.revoke_reconnect_unless_generation(scope.generation());
        }
    }

    /// The manual reconnect that is with the signalling owner, if any, may no longer attach a
    /// viewer.
    fn revoke_reconnect(&self) {
        if let Some(sess) = &self.session {
            sess.revoke_reconnect();
        }
    }

    /// Whether the viewer shows the disconnect card: the session is gone, or a manual
    /// reconnect for it is in flight (the card then keeps its Dismiss button).
    #[must_use]
    pub(crate) fn shows_disconnect_card(&self) -> bool {
        match self.status {
            ConnectionStatus::Disconnected => true,
            ConnectionStatus::Reconnecting => self.reconnect.in_flight,
            _ => false,
        }
    }

    /// Reconnect button on the disconnect card.
    ///
    /// Marks the request in flight, shows `Reconnecting`, clears the stale error banner and
    /// hands the request to the session, which routes it to the signalling owner off the UI
    /// thread. Nothing here connects by itself: no grant and no binding token is kept, so
    /// there is nothing to replay. The request names the lost session only. It carries no
    /// `--host` target: outgoing sharing to another machine is never started or restarted
    /// by a reconnect. A second click while the first request is in flight does nothing.
    pub(crate) fn request_manual_reconnect(&mut self) {
        if self.reconnect.in_flight || !self.reconnect.can_manual_reconnect {
            return;
        }
        let reconnect = &mut self.reconnect;
        reconnect.request_seq = reconnect.request_seq.wrapping_add(1);
        reconnect.in_flight = true;
        reconnect.attempt = reconnect.attempt.saturating_add(1);
        reconnect.max_attempts = 0;
        reconnect.next_retry_ms = None;
        reconnect.disconnect_notice = None;
        let request = ReconnectRequest {
            request_seq: reconnect.request_seq,
            peer_label: reconnect.last_peer_label.clone(),
            peer_addr: reconnect.last_peer_addr,
            reason: reconnect.reason.take(),
        };
        self.notice = None;
        let Some(sess) = &self.session else {
            // Headless scenes have no session to authorise anything.
            let seq = request.request_seq;
            self.finish_manual_reconnect(
                seq,
                ReconnectOutcome::Refused(
                    "Reconnect is unavailable in fixture mode: there is no live session to authorize."
                        .into(),
                ),
            );
            return;
        };
        self.status = ConnectionStatus::Reconnecting;
        self.pinch_active = false;
        sess.send(SessionCommand::ManualReconnect { request });
    }

    /// The result of manual reconnect `request_seq` came back. Returns whether anything
    /// changed.
    ///
    /// A result is dropped when its request is no longer the one in flight: the card was
    /// dismissed, the session was stopped, or a stream connected in the meantime. A refusal
    /// goes back to `Disconnected` with its reason. A start hands over to the new session,
    /// which reports its own progress: this never sets `Live` itself.
    pub(crate) fn finish_manual_reconnect(
        &mut self,
        request_seq: u64,
        outcome: ReconnectOutcome,
    ) -> bool {
        if !self.reconnect.in_flight || self.reconnect.request_seq != request_seq {
            return false;
        }
        self.reconnect.in_flight = false;
        match outcome {
            ReconnectOutcome::Started => {
                // A disconnect that arrived while the request was in flight keeps its card.
                if self.status == ConnectionStatus::Reconnecting {
                    self.status = ConnectionStatus::Waiting;
                }
            }
            // A stream that connected meanwhile already ended the request (`note_connected`),
            // so a refusal that gets here has no live session to put aside.
            ReconnectOutcome::Refused(reason) => self.note_disconnected(reason, None, None),
        }
        true
    }

    /// Forget the lost session: Dismiss on the disconnect card, or a stop the user asked for.
    /// The viewer goes back to waiting. A reconnect result that arrives later is dropped, and
    /// a viewer the signalling owner presents for that request later is refused.
    ///
    /// The lost session may not have ended on the wire yet: a recovery that gave up shows the
    /// card before the viewer delivers its terminal disconnect. Whatever that session still
    /// delivers is ignored from here on (see [`ReconnectUiState::is_dismissed`]), until a
    /// peer connects or a new viewer starts.
    pub(crate) fn clear_reconnect(&mut self) {
        let was_dismissed = self.reconnect.dismissed;
        let lost = self.status == ConnectionStatus::Disconnected
            || (self.status == ConnectionStatus::Reconnecting && self.reconnect.in_flight);
        self.reconnect.clear();
        self.revoke_reconnect();
        if lost {
            self.status = ConnectionStatus::Waiting;
            self.reconnect.dismissed = true;
        } else if was_dismissed {
            // A second Stop while already Waiting must not clear an earlier dismissal before
            // the lost session's late disconnect arrives.
            self.reconnect.dismissed = true;
        }
    }

    /// Dismiss on the disconnect card: the card and the disconnect banner both go away.
    pub(crate) fn dismiss_disconnect(&mut self) {
        self.clear_reconnect();
        self.last_disconnect_summary = None;
        self.notice = None;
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
            if !cfg!(target_os = "macos") && !self.seat_agent_connected {
                self.notice = Some(format!(
                    "Configure {perm_name} in your desktop environment settings (System Settings deep-links are macOS-only)."
                ));
                return;
            }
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
        let seq = self
            .shared_input_seq
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        self.input_seq = seq;
        seq
    }

    /// Live count of forwarded input events (updated atomically without dirtying view state).
    #[must_use]
    pub(crate) fn live_input_events_sent(&self) -> u64 {
        self.input_events_sent_live
            .load(Ordering::Relaxed)
            .saturating_add(self.rt_bridge.events_sent())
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

    /// Whether an input event may go to the host: forwarding is on, and the session is neither
    /// lost nor being re-established. Nothing is ever forwarded while `Reconnecting` or
    /// `Disconnected`.
    #[must_use]
    pub(crate) fn input_gate_open(&self) -> bool {
        self.input_forwarding && !self.status.blocks_input()
    }

    /// Whether interactive screen-viewer input forwarding is currently active on the Viewer tab.
    #[must_use]
    pub(crate) fn can_forward_input(&self) -> bool {
        self.tab == ShellTab::Viewer
            && self.status != ConnectionStatus::Waiting
            && !self.shows_disconnect_card()
            && self.input_gate_open()
    }

    /// Evaluate all non-spatial fail-closed OS file drag-and-drop gates.
    ///
    /// Returns `Some(reason)` when dropping must be refused regardless of cursor position.
    #[must_use]
    pub(crate) fn evaluate_file_drop_gate(&self) -> Option<&'static str> {
        if self.tab != ShellTab::Viewer
            || self.status == ConnectionStatus::Waiting
            || self.shows_disconnect_card()
            || self.status.blocks_input()
        {
            return Some(FILE_DROP_BLOCK_NOT_LIVE);
        }
        if !self.input_forwarding {
            return Some(FILE_DROP_BLOCK_VIEW_ONLY);
        }
        if !self.can_forward_input() {
            return Some(FILE_DROP_BLOCK_NOT_LIVE);
        }
        if self.capture.is_pointer_locked() {
            return Some(FILE_DROP_BLOCK_POINTER_LOCKED);
        }
        if self.telemetry.route.is_capped_recovery() {
            return Some(FILE_DROP_BLOCK_RELAYED);
        }
        if !self
            .file_drop
            .has_sink_for_generation(self.viewer_generation)
        {
            return Some(FILE_DROP_BLOCK_NO_SINK);
        }
        None
    }

    /// Evaluate all fail-closed gates for an OS file drag/drop, including spatial mapping
    /// through [`local_to_stream_norm`] against the fitted video rectangle (letterbox/pillarbox
    /// drops are rejected, never clamped).
    #[must_use]
    pub(crate) fn evaluate_file_drop(
        &self,
        paths: &[PathBuf],
        local_point: Option<(f32, f32)>,
    ) -> FileDropDecision {
        if let Some(reason) = self.evaluate_file_drop_gate() {
            return FileDropDecision::Blocked(reason);
        }
        if paths.is_empty() {
            return FileDropDecision::Blocked(FILE_DROP_BLOCK_EMPTY);
        }
        let Some((x, y)) = local_point else {
            return FileDropDecision::Blocked(FILE_DROP_BLOCK_OUTSIDE_VIDEO);
        };
        let Some((_, _, x_norm, y_norm)) = local_to_stream_norm(
            x,
            y,
            self.viewport_size[0],
            self.viewport_size[1],
            self.telemetry.width,
            self.telemetry.height,
        ) else {
            return FileDropDecision::Blocked(FILE_DROP_BLOCK_OUTSIDE_VIDEO);
        };
        FileDropDecision::Allowed { x_norm, y_norm }
    }

    /// Coarse view-rebuild key for the file-drop overlay so dragging across the fitted video
    /// rectangle stays `Tx::live_only()` unless acceptance, refusal reason, or file count flips.
    #[must_use]
    pub(crate) fn file_drop_render_key(&self) -> Option<(bool, Option<&'static str>, usize)> {
        self.file_drop.hover.map(|h| match h.decision {
            FileDropDecision::Allowed { .. } => (true, None, h.file_count),
            FileDropDecision::Blocked(reason) => (false, Some(reason), h.file_count),
        })
    }

    /// Concise peer label for file-drop hover pills and status toasts.
    #[must_use]
    pub(crate) fn file_drop_peer_label(&self) -> &str {
        let raw = self
            .seat_viewer
            .as_ref()
            .map_or(self.telemetry.peer_label.as_str(), |v| {
                v.host_label.as_str()
            })
            .trim();
        if raw.is_empty() { "remote peer" } else { raw }
    }

    /// Update active file-drop hover state from current drag paths and element-local position.
    /// Returns `true` only when the rendered overlay key changed.
    pub(crate) fn update_file_drop_hover(
        &mut self,
        paths: &[PathBuf],
        local_point: Option<(f32, f32)>,
    ) -> bool {
        let before = self.file_drop_render_key();
        let decision = self.evaluate_file_drop(paths, local_point);
        self.file_drop.hover = Some(FileDropHover {
            decision,
            file_count: paths.len(),
        });
        self.file_drop_render_key() != before
    }

    /// Clear active file-drop hover state. Returns `true` if hover was active.
    pub(crate) fn clear_file_drop_hover(&mut self) -> bool {
        self.file_drop.clear_hover()
    }

    /// Install a live session drop sink pinned to the current [`Self::viewer_generation`].
    pub(crate) fn set_file_drop_sink(&mut self, sink: FileDropSink) {
        self.file_drop.set_sink(self.viewer_generation, sink);
    }

    /// Install live cancel & unmount callbacks pinned to the current [`Self::viewer_generation`].
    pub(crate) fn set_file_drop_actions(
        &mut self,
        cancel_cb: FileDropTransferAction,
        unmount_cb: FileDropTransferAction,
    ) {
        self.file_drop
            .set_actions(self.viewer_generation, cancel_cb, unmount_cb);
    }

    /// Apply a throttled live `PIFS` progress update only when `drop_generation` matches
    /// the current [`Self::viewer_generation`]. Returns `true` if state changed.
    pub(crate) fn apply_file_drop_progress(
        &mut self,
        drop_generation: u64,
        progress: PifsTransferProgress,
    ) -> bool {
        if self.viewer_generation != drop_generation {
            return false;
        }
        let transfer_id = progress.transfer_id;
        let next = InflightFileTransfer::from(progress);
        let changed = self.file_drop.inflight_transfers.get(&transfer_id) != Some(&next);
        if changed {
            self.file_drop.inflight_transfers.insert(transfer_id, next);
        }
        changed
    }

    /// Remove a finished in-flight transfer entry only when `drop_generation` matches
    /// the current [`Self::viewer_generation`]. Returns `true` if an entry was removed.
    pub(crate) fn finish_file_drop_transfer(
        &mut self,
        drop_generation: u64,
        transfer_id: u64,
    ) -> bool {
        if self.viewer_generation != drop_generation {
            return false;
        }
        self.file_drop
            .inflight_transfers
            .remove(&transfer_id)
            .is_some()
    }

    /// Cancel an active outgoing `PIFS` transfer by `transfer_id`.
    pub(crate) fn cancel_active_file_drop(&mut self, transfer_id: u64) -> bool {
        let cb_ok = if self.file_drop.actions_generation == Some(self.viewer_generation) {
            self.file_drop
                .cancel_cb
                .as_ref()
                .is_some_and(|cb| cb(transfer_id))
        } else {
            false
        };
        let removed = self
            .file_drop
            .inflight_transfers
            .remove(&transfer_id)
            .is_some();
        if cb_ok || removed {
            self.notice = Some("Cancelled file transfer".to_owned());
            true
        } else {
            false
        }
    }

    /// Unmount a single active viewer-originated lazy mount without affecting siblings.
    pub(crate) fn unmount_active_lazy_mount(&mut self, transfer_id: u64) -> bool {
        let cb_ok = if self.file_drop.actions_generation == Some(self.viewer_generation) {
            self.file_drop
                .unmount_cb
                .as_ref()
                .is_some_and(|cb| cb(transfer_id))
        } else {
            false
        };
        let removed = self.file_drop.active_mounts.remove(&transfer_id).is_some();
        if removed {
            self.file_drop.active_lazy_mounts = self.file_drop.active_mounts.len();
            self.file_drop.confirmed_lazy_mount_ids.remove(&transfer_id);
            if self.file_drop.active_mounts.is_empty() {
                self.file_drop.mount_popover_open = false;
            }
        }
        if cb_ok || removed {
            self.notice = Some("Unmounted on-demand share".to_owned());
            true
        } else {
            false
        }
    }

    /// Toggle the interactive lazy-mount manager popover when mounts are active.
    pub(crate) fn toggle_lazy_mount_popover(&mut self) {
        if self.file_drop.active_mounts.is_empty() {
            self.file_drop.mount_popover_open = false;
        } else {
            self.file_drop.mount_popover_open = !self.file_drop.mount_popover_open;
        }
    }

    /// Apply an incoming host-to-viewer `PIFS` event only when `viewer_generation` matches
    /// the current [`Self::viewer_generation`]. Returns `true` if state changed.
    pub(crate) fn apply_incoming_pifs_event(
        &mut self,
        viewer_generation: u64,
        event: IncomingPifsEvent,
    ) -> bool {
        if self.viewer_generation != viewer_generation {
            return false;
        }
        let peer = self.file_drop_peer_label().to_owned();
        let notice = match event {
            IncomingPifsEvent::EagerReceived {
                files, total_bytes, ..
            } => format!(
                "Received {} ({}) from {peer}",
                format_entry_count(files.len()),
                format_byte_count(total_bytes)
            ),
            IncomingPifsEvent::LazyMounted { mount_label, .. } => {
                format!("Mounted remote share ({mount_label}) from {peer}")
            }
            IncomingPifsEvent::LazyUnmounted { .. } => "Remote share closed".to_owned(),
            IncomingPifsEvent::Failed { error, .. } => {
                format!("Incoming file drop failed: {}", clean_error_text(&error))
            }
        };
        self.notice = Some(notice);
        true
    }

    /// Apply an asynchronous `PIFS` file-drop status update only when `drop_generation` matches
    /// the current [`Self::viewer_generation`]. Returns `true` if state changed.
    pub(crate) fn apply_file_drop_status(
        &mut self,
        drop_generation: u64,
        status: FileDropStatus,
    ) -> bool {
        if self.viewer_generation != drop_generation {
            return false;
        }
        match &status {
            FileDropStatus::EagerCompleted { transfer_id, .. } => {
                self.file_drop.inflight_transfers.remove(transfer_id);
            }
            FileDropStatus::LazyMountActive {
                transfer_id,
                total_entries,
                total_bytes,
                mount_confirmed,
                mount_label,
            } => {
                self.file_drop.inflight_transfers.remove(transfer_id);
                let label = mount_label
                    .as_deref()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map_or_else(|| format_entry_count(*total_entries), ToOwned::to_owned);
                self.file_drop.active_mounts.insert(
                    *transfer_id,
                    ActiveLazyMountUi {
                        transfer_id: *transfer_id,
                        label,
                        total_entries: *total_entries,
                        total_bytes: *total_bytes,
                        mount_confirmed: *mount_confirmed,
                    },
                );
                self.file_drop.active_lazy_mounts = self.file_drop.active_mounts.len();
                if *mount_confirmed {
                    self.file_drop.confirmed_lazy_mount_ids.insert(*transfer_id);
                } else {
                    self.file_drop.confirmed_lazy_mount_ids.remove(transfer_id);
                }
            }
            FileDropStatus::LazyMountClosed { transfer_id, .. } => {
                self.file_drop.inflight_transfers.remove(transfer_id);
                self.file_drop.active_mounts.remove(transfer_id);
                self.file_drop.active_lazy_mounts = self.file_drop.active_mounts.len();
                self.file_drop.confirmed_lazy_mount_ids.remove(transfer_id);
                if self.file_drop.active_mounts.is_empty() {
                    self.file_drop.mount_popover_open = false;
                }
            }
            _ => {}
        }
        let peer = self.file_drop_peer_label().to_owned();
        self.notice = Some(status.format_notice(&peer));
        self.file_drop.last_status = Some(status);
        true
    }

    /// Drain queued drops belonging to the current [`Self::viewer_generation`], dropping any
    /// stale entries from an earlier viewer session.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "called by the live session hook once plugged-in git pin is bumped"
        )
    )]
    pub(crate) fn take_pending_file_drops(&mut self) -> Vec<PendingFileDrop> {
        self.file_drop.drain_queued(self.viewer_generation)
    }

    /// Dispatch a pending drop to the active sink only if both match [`Self::viewer_generation`].
    pub(crate) fn dispatch_pending_file_drop(
        &self,
        pending: &PendingFileDrop,
    ) -> Option<Result<(), String>> {
        self.file_drop.dispatch(pending, self.viewer_generation)
    }

    /// Re-evaluate every fail-closed gate at drop time (never trusting stale hover state),
    /// forward the payload through the active sink when allowed, and fail closed with an explicit
    /// status notice when no live sink is attached (never queueing into an undrained buffer).
    pub(crate) fn submit_file_drop(
        &mut self,
        paths: &[PathBuf],
        local_point: Option<(f32, f32)>,
    ) -> FileDropDecision {
        self.file_drop.clear_hover();
        if self.file_drop.has_sink()
            && !self
                .file_drop
                .has_sink_for_generation(self.viewer_generation)
        {
            self.file_drop.clear_sink();
        }
        let decision = self.evaluate_file_drop(paths, local_point);
        self.file_drop.last_decision = Some(decision);
        match decision {
            FileDropDecision::Blocked(reason) => {
                if reason == FILE_DROP_BLOCK_NO_SINK {
                    let status = FileDropStatus::Unsupported {
                        message: reason.to_owned(),
                    };
                    let peer = self.file_drop_peer_label().to_owned();
                    self.notice = Some(status.format_notice(&peer));
                    self.file_drop.last_status = Some(status);
                } else {
                    self.notice = Some(reason.to_owned());
                }
            }
            FileDropDecision::Allowed { x_norm, y_norm } => {
                let pending = PendingFileDrop {
                    viewer_generation: self.viewer_generation,
                    paths: paths.to_vec(),
                    x_norm,
                    y_norm,
                };
                let peer = self.file_drop_peer_label().to_owned();
                match self.dispatch_pending_file_drop(&pending) {
                    Some(Ok(())) => {
                        let status = FileDropStatus::Sending {
                            count: paths.len(),
                            peer: peer.clone(),
                        };
                        self.notice = Some(status.format_notice(&peer));
                        self.file_drop.last_status = Some(status);
                    }
                    Some(Err(err)) => {
                        let clean = clean_error_text(&err);
                        let status = FileDropStatus::Failed { error: clean };
                        self.notice = Some(status.format_notice(&peer));
                        self.file_drop.last_status = Some(status);
                    }
                    None => {
                        self.file_drop.clear_sink();
                        let status = FileDropStatus::Unsupported {
                            message: FILE_DROP_BLOCK_NO_SINK.to_owned(),
                        };
                        self.notice = Some(status.format_notice(&peer));
                        self.file_drop.last_status = Some(status);
                        let blocked = FileDropDecision::Blocked(FILE_DROP_BLOCK_NO_SINK);
                        self.file_drop.last_decision = Some(blocked);
                        return blocked;
                    }
                }
            }
        }
        decision
    }

    /// Returns `true` while the RT macOS `MacViewerInputTap` is actively streaming Tier 3 pointer
    /// deltas and buttons directly (so Rune's `poll` discards its own raw pointer drain).
    #[inline]
    #[must_use]
    pub(crate) fn is_rt_tap_streaming_pointer(&self) -> bool {
        self.rt_bridge.is_streaming_pointer()
    }

    /// Flush any pending programmatic [`PointerMode`] request onto `tx`.
    pub(crate) fn flush_pointer_mode(&mut self, tx: &mut Tx) {
        if let Some(mode) = self.pending_pointer_mode.take() {
            tx.set_pointer_mode(mode);
        }
    }

    /// Show a 2.2-second capture HUD pill at the top-centre of the viewer canvas.
    pub(crate) fn set_capture_hud(&mut self, message: &'static str, now_us: u64) {
        self.capture_hud_message = Some((message, now_us.saturating_add(CAPTURE_HUD_TTL_US)));
    }

    /// Expire the capture HUD pill once its 2.2 s TTL elapses. Returns `true` if a pill expired.
    pub(crate) fn expire_capture_hud(&mut self, now_us: u64) -> bool {
        if let Some((_, expires_us)) = self.capture_hud_message
            && now_us >= expires_us
        {
            self.capture_hud_message = None;
            return true;
        }
        false
    }

    /// Synchronise `RtTapBridge` gates, optional macOS `MacViewerInputTap`, and pending
    /// `PointerMode` onto `tx` (when available).
    pub(crate) fn sync_capture_backends(&mut self, tx: Option<&mut Tx>) {
        let can_forward = self.can_forward_input();
        self.rt_bridge.set_input_allowed(can_forward);
        self.rt_bridge
            .set_sensitivity(self.pointer_lock_sensitivity);
        #[cfg(target_os = "macos")]
        {
            self.mac_tap.sync(
                &self.rt_bridge,
                self.capture.tier(),
                self.window_is_focused,
                can_forward,
                self.is_fixture_scene,
            );
        }
        if let Some(tx) = tx {
            self.flush_pointer_mode(tx);
            if let Some((_, expires_us)) = self.capture_hud_message {
                let now_us = plugged_in_media::now_monotonic_us();
                let rem = expires_us.saturating_sub(now_us).max(1_000);
                tx.wake_after_key(WAKE_KEY_CAPTURE_HUD, Duration::from_micros(rem));
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn refresh_macos_ax_trust(&mut self) {
        if !self.is_fixture_scene {
            self.macos_ax_trusted = plugged_in_platform::macos_accessibility_trusted();
        }
    }

    /// Explicit user-clicked opt-in to prompt macOS Accessibility trust for OS-eaten shortcuts
    /// (`⌘Tab`, `⌘Space`, `⌃Arrows`) and 1000 Hz RT pointer tap. Never called on startup.
    #[cfg(target_os = "macos")]
    pub(crate) fn prompt_macos_accessibility_for_capture(&mut self, tx: &mut Tx) {
        let trusted = if self.is_fixture_scene {
            true
        } else {
            plugged_in_platform::prompt_macos_accessibility_trust()
        };
        self.macos_ax_trusted = trusted;
        if trusted {
            self.sync_capture_backends(Some(tx));
        }
        if self.capture.is_captured() {
            tx.focus("viewer-capture", false);
        }
    }

    /// Restore any keyboard profile saved when entering Tier 3 pointer lock.
    fn restore_saved_profile_after_lock(&mut self) {
        if let Some(saved) = self.saved_profile_before_lock.take() {
            self.set_keyboard_profile(saved);
        }
    }

    /// Exit capture to `Uncaptured` without emitting `ReleaseAll` (for callers that already emit
    /// `release_all_remote` or `release_all_for_scope`).
    fn exit_capture_without_release(&mut self, reason: CaptureExitReason) {
        let was_locked = self.capture.is_pointer_locked();
        let tr = match reason {
            CaptureExitReason::FocusLost => self.capture.on_focus_lost(),
            CaptureExitReason::ViewOnly => self.capture.on_view_only_or_paused(),
            CaptureExitReason::Disconnect => self.capture.on_disconnect(),
        };
        self.auto_lock.reset();
        self.mouse_accum.reset();
        self.rt_bridge.reset_mouse_accum();
        if was_locked || tr.pointer_locked_changed {
            self.pending_pointer_mode = Some(PointerMode::FREE);
            self.restore_saved_profile_after_lock();
        }
        #[cfg(target_os = "macos")]
        self.mac_tap.disable(&self.rt_bridge);
        self.pinch_active = false;
        self.rt_bridge.set_input_allowed(self.can_forward_input());
    }

    /// Enter Tier 2 (`KeyboardCaptured`), or step down from Tier 3 (`PointerLocked`) to Tier 2.
    pub(crate) fn enter_keyboard_capture(&mut self, tx: Option<&mut Tx>, now_us: u64) -> bool {
        if !self.can_forward_input() || !self.window_is_focused {
            return false;
        }
        #[cfg(target_os = "macos")]
        self.refresh_macos_ax_trust();

        let was_locked = self.capture.is_pointer_locked();
        let tr = self.capture.enter_keyboard_capture();
        if tr.should_release_all {
            self.release_all_remote();
        }
        if was_locked || tr.pointer_locked_changed {
            self.pending_pointer_mode = Some(PointerMode::FREE);
            self.mouse_accum.reset();
            self.rt_bridge.reset_mouse_accum();
            self.restore_saved_profile_after_lock();
        }
        if let Some(msg) = tr.hud_message {
            self.set_capture_hud(msg, now_us);
        }
        self.sync_capture_backends(tx);
        tr.tier_changed || tr.hud_message.is_some()
    }

    /// Enter Tier 3 FPS Pointer Lock (`PointerMode::locked()` + `MouseAccum`), optionally
    /// switching `KeyTranslator` to 1:1 `Physical` while locked.
    pub(crate) fn enter_pointer_lock(
        &mut self,
        reason: PointerLockReason,
        tx: Option<&mut Tx>,
        now_us: u64,
    ) -> bool {
        if !self.can_forward_input() || !self.window_is_focused {
            return false;
        }
        #[cfg(target_os = "macos")]
        self.refresh_macos_ax_trust();

        let tr = self.capture.enter_pointer_lock(reason);
        if tr.pointer_locked_changed {
            self.mouse_accum.reset();
            self.rt_bridge.reset_mouse_accum();
            if self.auto_physical_keys_on_lock {
                let current = self.keyboard_profile();
                if current != KeyboardProfile::Physical {
                    self.saved_profile_before_lock = Some(current);
                    self.set_keyboard_profile(KeyboardProfile::Physical);
                } else {
                    self.saved_profile_before_lock = None;
                }
            }
            self.pending_pointer_mode = Some(PointerMode::locked());
        }
        if let Some(msg) = tr.hud_message {
            self.set_capture_hud(msg, now_us);
        }
        self.sync_capture_backends(tx);
        tr.tier_changed || tr.hud_message.is_some()
    }

    /// Universal release chord (`⌃⌥Esc` / `⌃⌥⇧Esc`) or explicit capture release:
    /// exits Tier 3/2 -> Tier 1 (`Uncaptured`), notifies `auto_lock.on_manual_release()`, restores
    /// any saved keyboard profile, requests `PointerMode::FREE`, disables `MacViewerInputTap`,
    /// flushes `key_translator`, emits `ReleaseAll`, and displays `"Input released"`.
    pub(crate) fn release_capture(&mut self, tx: Option<&mut Tx>, now_us: u64) -> bool {
        self.auto_lock.on_manual_release();
        let was_locked = self.capture.is_pointer_locked();
        let tr = self.capture.release_to_uncaptured();
        self.consumed_keys.clear();
        self.release_all_remote();
        self.mouse_accum.reset();
        self.rt_bridge.reset_mouse_accum();
        if was_locked || tr.pointer_locked_changed {
            self.restore_saved_profile_after_lock();
        }
        self.pending_pointer_mode = Some(PointerMode::FREE);
        if tr.tier_changed {
            self.set_capture_hud(HUD_INPUT_RELEASED, now_us);
        }
        self.sync_capture_backends(tx);
        tr.tier_changed
    }

    /// Toggle Tier 2 (`KeyboardCaptured` <-> `Uncaptured`) via `⌃⌥K` or toolbar button.
    pub(crate) fn toggle_keyboard_capture(&mut self, tx: &mut Tx, now_us: u64) -> bool {
        if self.capture.tier() == CaptureTier::KeyboardCaptured {
            self.release_capture(Some(tx), now_us)
        } else {
            self.enter_keyboard_capture(Some(tx), now_us)
        }
    }

    /// Toggle Tier 3 (`PointerLocked(Manual)` <-> `Uncaptured`) via `⌃⌥M` or toolbar button.
    pub(crate) fn toggle_pointer_lock(&mut self, tx: &mut Tx, now_us: u64) -> bool {
        if self.capture.is_pointer_locked() {
            self.release_capture(Some(tx), now_us)
        } else {
            self.enter_pointer_lock(PointerLockReason::Manual, Some(tx), now_us)
        }
    }

    /// Process Rune's drained raw pointer motion & buttons in Tier 3 (zero-TCC / non-macOS
    /// fallback). Discards everything when the RT `MacViewerInputTap` is already streaming Tier 3.
    pub(crate) fn process_rune_raw_pointer(
        &mut self,
        dx: f32,
        dy: f32,
        buttons: &[PointerButtonEvent],
    ) {
        if !self.capture.is_pointer_locked()
            || !self.can_forward_input()
            || self.is_rt_tap_streaming_pointer()
        {
            return;
        }
        if let Some((acc_x, acc_y)) =
            self.mouse_accum
                .push_f32(dx, dy, self.pointer_lock_sensitivity)
        {
            self.send_input_kind(InputKind::MouseAccum, 0, acc_x, acc_y);
        }
        for ev in buttons {
            if let Some(code) = pointer_button_to_wire(ev.button) {
                self.send_input_kind(InputKind::MouseButton, code, i32::from(ev.pressed), 0);
            }
        }
    }

    /// Latest host `PICR` visibility flag (respecting `remote_visible` while local prediction holds
    /// position authority).
    #[must_use]
    fn effective_host_cursor_visible(&self) -> bool {
        if self.cursor.local_override_until_us != 0 && self.cursor.seq != 0 {
            self.cursor.remote_visible
        } else {
            self.cursor.visible
        }
    }

    /// Whether conditions allow `AutoPointerLockDetector` to engage Tier 3 on a hidden host cursor.
    #[must_use]
    pub(crate) fn can_auto_lock_now(&self) -> bool {
        self.auto_pointer_lock_enabled
            && self.can_forward_input()
            && self.window_is_focused
            && self.pointer_in_video_rect
    }

    /// Evaluate `AutoPointerLockDetector` against the latest remote `PICR` cursor state at `now_us`
    /// and apply any `EngageAutoLock` / `ReleaseAutoLock` transition.
    pub(crate) fn evaluate_auto_lock(&mut self, mut tx: Option<&mut Tx>, now_us: u64) -> bool {
        if !self.has_remote_cursor_sample || !self.cursor.owner.picr_renders_overlay() {
            return false;
        }
        let host_visible = self.effective_host_cursor_visible();
        let shape_code = cursor_shape_code(self.cursor.shape);
        let can_auto_lock = self.can_auto_lock_now();
        let is_auto_locked = self.capture.is_auto_pointer_locked();

        match self.auto_lock.on_cursor_sample(
            host_visible,
            shape_code,
            can_auto_lock,
            is_auto_locked,
            now_us,
        ) {
            AutoLockAction::None => false,
            AutoLockAction::EngageAutoLock => {
                self.enter_pointer_lock(PointerLockReason::AutoHostHidden, tx, now_us)
            }
            AutoLockAction::ReleaseAutoLock => {
                let changed = self.enter_keyboard_capture(tx.as_deref_mut(), now_us);
                self.sync_mouse_abs_to_host_cursor();
                if let Some(tx) = tx {
                    self.flush_pointer_mode(tx);
                }
                changed
            }
        }
    }

    /// Schedule a one-shot keyed Rune wake when a cursor visibility transition needs a follow-up
    /// `poll` tick to finish the 100 ms hide or 50 ms show debounce.
    pub(crate) fn schedule_auto_lock_wake(&self, tx: &mut Tx) {
        if !self.has_remote_cursor_sample || !self.cursor.owner.picr_renders_overlay() {
            tx.cancel_wake(WAKE_KEY_AUTO_LOCK);
            return;
        }
        let host_visible = self.effective_host_cursor_visible();
        let shape_code = cursor_shape_code(self.cursor.shape);
        let effectively_visible = host_visible && shape_code != 0;

        if effectively_visible && self.capture.is_auto_pointer_locked() {
            tx.wake_after_key(
                WAKE_KEY_AUTO_LOCK,
                Duration::from_micros(VISIBLE_UNLOCK_DEBOUNCE_US + 5_000),
            );
        } else if !effectively_visible
            && !self.capture.is_auto_pointer_locked()
            && self.can_auto_lock_now()
            && !self.auto_lock.is_suppressed()
            && self.auto_lock.last_visible_shape_code() != CURSOR_SHAPE_IBEAM
        {
            tx.wake_after_key(
                WAKE_KEY_AUTO_LOCK,
                Duration::from_micros(HIDDEN_LOCK_DEBOUNCE_US + 5_000),
            );
        } else {
            tx.cancel_wake(WAKE_KEY_AUTO_LOCK);
        }
    }

    /// Emit one `MouseAbs` aligned to the host's latest `PICR` cursor coordinates (called on
    /// auto-unlock from Tier 3 -> Tier 2 so the cursor lands on the remote menu cursor).
    fn sync_mouse_abs_to_host_cursor(&mut self) {
        let (nx, ny) = if self.cursor.seq != 0 {
            (self.cursor.remote_norm_x, self.cursor.remote_norm_y)
        } else {
            (self.cursor.norm_x, self.cursor.norm_y)
        };
        let ax = (nx.clamp(0.0, 1.0) * 65535.0).round() as i32;
        let ay = (ny.clamp(0.0, 1.0) * 65535.0).round() as i32;
        self.send_input_kind(InputKind::MouseAbs, 0, ax, ay);
    }

    /// Forward an input event when `input_forwarding` is enabled (only incrementing `input_seq`
    /// for events actually dispatched). Updates the atomic live counter without mutating the
    /// HUD display snapshot so pointer/drag/wheel handlers remain `Tx::live_only()`.
    ///
    /// Keys and the mouse button go through [`Self::forward_key`] and [`Self::forward_button`],
    /// which keep [`RemoteHeld`] in step with the host.
    pub(crate) fn send_input_kind(
        &mut self,
        kind: plugged_in_protocol::InputKind,
        code: u16,
        val_a: i32,
        val_b: i32,
    ) {
        if !self.input_gate_open() {
            return;
        }
        if kind == InputKind::MouseAbs
            && let (Ok(ax), Ok(ay)) = (u16::try_from(val_a), u16::try_from(val_b))
        {
            self.last_synced_abs = Some((ax, ay));
        }
        let seq = self.next_input_seq();
        let ts = plugged_in_media::now_monotonic_us();
        let ev = InputEvent::new(seq, ts, kind, code, val_a, val_b);
        self.input_events_sent_live.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        self.wire_log.push(WireInput::Event {
            kind,
            code,
            val_a,
            val_b,
        });
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::ForwardInput(ev));
        }
    }

    /// Return the currently active viewer [`QualityPreset`].
    #[must_use]
    pub(crate) const fn quality_preset(&self) -> QualityPreset {
        self.quality_preset
    }

    /// Update the viewer [`QualityPreset`] (`Auto` / `CrispText` / `LowLatencyMotion`) and
    /// forward it over the control plane to the active pinned viewer (if any).
    pub(crate) fn set_quality_preset(&mut self, next: QualityPreset) {
        self.quality_preset = next;
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::SetQualityPreset(next));
        }
    }

    /// Cycle through `Auto` -> `CrispText` -> `LowLatencyMotion` -> `Auto`.
    pub(crate) fn cycle_quality_preset(&mut self) {
        let next = match self.quality_preset {
            QualityPreset::Auto => QualityPreset::CrispText,
            QualityPreset::CrispText => QualityPreset::LowLatencyMotion,
            QualityPreset::LowLatencyMotion => QualityPreset::Auto,
        };
        self.set_quality_preset(next);
    }

    /// Return the currently active client-side [`KeyboardProfile`].
    #[must_use]
    pub(crate) const fn keyboard_profile(&self) -> KeyboardProfile {
        self.key_translator.profile()
    }

    /// Switch the active [`KeyboardProfile`] live, flushing any currently held translated keys via
    /// [`Self::forward_key`] so switching mid-session never sticks a key on the host.
    pub(crate) fn set_keyboard_profile(&mut self, next: KeyboardProfile) {
        let releases = self.key_translator.set_profile(next);
        for action in releases {
            self.forward_key_inner(u16::from(action.hid), action.pressed, false);
        }
    }

    /// Cycle through `MacToLinux` -> `MacToLinuxTerminalCopy` -> `Physical` -> `MacToLinux`.
    pub(crate) fn cycle_keyboard_profile(&mut self) {
        // An explicit manual profile choice overrides any auto-saved Tier 3 profile.
        self.saved_profile_before_lock = None;
        let next = match self.keyboard_profile() {
            KeyboardProfile::MacToLinux => KeyboardProfile::MacToLinuxTerminalCopy,
            KeyboardProfile::MacToLinuxTerminalCopy => KeyboardProfile::Physical,
            KeyboardProfile::Physical => KeyboardProfile::MacToLinux,
        };
        self.set_keyboard_profile(next);
    }

    /// Send a single `LeftGui` (`Super`) tap via `KeyTranslator` for the toolbar "Activities
    /// (Super)" button when the viewer is interactive.
    pub(crate) fn send_super_tap(&mut self) {
        if !self.input_gate_open() || self.status == ConnectionStatus::Waiting {
            return;
        }
        let actions = self.key_translator.send_super_tap();
        for action in actions {
            self.forward_key_inner(u16::from(action.hid), action.pressed, false);
        }
    }

    /// Translate one physical HID key edge through [`Self::key_translator`] and forward every
    /// resulting wire transition through [`Self::forward_key`].
    pub(crate) fn forward_physical_key(&mut self, hid_code: u8, pressed: bool) -> bool {
        if pressed && !self.input_gate_open() {
            return false;
        }
        if pressed
            && is_modifier_hid(u16::from(hid_code))
            && !self.key_translator.physical_held().contains(hid_code)
        {
            self.remote_held.note_key_down(u16::from(hid_code));
        }
        let actions = self.key_translator.on_key(hid_code, pressed);
        let mut sent = false;
        for action in actions {
            if self.forward_key_inner(u16::from(action.hid), action.pressed, false) {
                sent = true;
            }
        }
        sent
    }

    /// Forward one translated key edge and keep the host's key state symmetric. Returns whether
    /// an event went out.
    ///
    /// A release is sent only for a key the host holds. The release of a key that a local
    /// shortcut took, that went down before the canvas had focus, or that a `ReleaseAll`
    /// already released, is dropped.
    #[cfg(test)]
    pub(crate) fn forward_key(&mut self, code: u16, pressed: bool) -> bool {
        self.forward_key_inner(code, pressed, true)
    }

    fn forward_key_inner(&mut self, code: u16, pressed: bool, track_direct_modifier: bool) -> bool {
        if pressed {
            if !self.input_gate_open() {
                return false;
            }
            if self.remote_held.parked.contains(&code) {
                // Auto-repeat of a parked modifier. It goes down again with the next real key.
                return false;
            }
            self.press_parked_modifiers();
            if !self.remote_held.keys.contains(&code) {
                self.remote_held.keys.push(code);
                if track_direct_modifier {
                    self.remote_held.note_key_down(code);
                }
            }
            self.send_input_kind(InputKind::KeyDown, code, 1, 0);
            return true;
        }
        if let Some(i) = self.remote_held.parked.iter().position(|c| *c == code) {
            self.remote_held.parked.swap_remove(i);
            return false;
        }
        let Some(i) = self.remote_held.keys.iter().position(|c| *c == code) else {
            return false;
        };
        self.remote_held.keys.swap_remove(i);
        self.send_input_kind(InputKind::KeyUp, code, 0, 0);
        true
    }

    /// Modifiers a local shortcut released on the host are still down on this keyboard. Press
    /// them again before the next key, so `Cmd+I` then `C` with Cmd held is `Cmd+C` on the
    /// host and never a bare `C`.
    fn press_parked_modifiers(&mut self) {
        let mut parked = std::mem::take(&mut self.remote_held.parked);
        for code in parked.drain(..) {
            self.remote_held.keys.push(code);
            self.send_input_kind(InputKind::KeyDown, code, 1, 0);
        }
        self.remote_held.parked = parked;
    }

    /// Bring held and parked modifiers back in line with a `Modifiers` snapshot without fighting
    /// `KeyTranslator`'s virtual modifiers. Returns whether a release went out.
    ///
    /// Physical modifiers tracked by `key_translator.physical_held()` are reconciled by feeding
    /// synthetic physical releases through `key_translator.on_key(phys_mod, false)`, so virtual
    /// modifiers (such as virtual `LeftCtrl` produced from physical `Cmd` in `MacToLinux`) stay
    /// 100% consistent and never drop mid-chord while `mods.ctrl == false` and `mods.logo == true`.
    ///
    /// Only a physical modifier whose own press raised its HID family in a snapshot is reconciled,
    /// preserving swapped layouts such as `altwin:swap_alt_win`.
    pub(crate) fn reconcile_modifiers(&mut self, mods: Mods) -> bool {
        let now = modifier_families(mods);
        let held = &mut self.remote_held;
        let before = std::mem::replace(&mut held.families_down, now);
        let raised = now & !before;
        if let Some(code) = held.last_modifier.take() {
            if raised & modifier_family(code) != 0 {
                held.confirmed |= modifier_bit(code);
            } else if raised != 0 {
                // Its press raised another family: this layout maps the key elsewhere.
                held.confirmed &= !modifier_bit(code);
            }
        }
        let went_up = before & !now;
        if went_up == 0 {
            return false;
        }
        let confirmed = held.confirmed;
        let is_up = |code: u16| {
            is_modifier_hid(code)
                && confirmed & modifier_bit(code) != 0
                && went_up & modifier_family(code) != 0
        };
        held.parked.retain(|code| !is_up(*code));

        // 1. Reconcile physical modifiers owned by `KeyTranslator` via synthetic physical ups.
        let mut phys_released = Vec::new();
        for code in hid::KEY_LEFT_CTRL..=hid::KEY_RIGHT_GUI {
            if self.key_translator.physical_held().contains(code) && is_up(u16::from(code)) {
                phys_released.push(code);
            }
        }
        let mut emitted = false;
        for phys_mod in phys_released {
            let actions = self.key_translator.on_key(phys_mod, false);
            for action in actions {
                if self.forward_key_inner(u16::from(action.hid), action.pressed, false) {
                    emitted = true;
                }
            }
        }

        // 2. Reconcile any direct (untranslated) modifiers in `remote_held.keys` that are NOT
        //    owned by `key_translator.virtual_held()`.
        let direct_released: Vec<u16> = self
            .remote_held
            .keys
            .iter()
            .copied()
            .filter(|&c| {
                is_up(c)
                    && u8::try_from(c)
                        .map_or(true, |b| !self.key_translator.virtual_held().contains(b))
            })
            .collect();
        for code in direct_released {
            if self.forward_key_inner(code, false, false) {
                emitted = true;
            }
        }
        emitted
    }

    /// Whether a local shortcut took `key` on its first press and the key is still down.
    #[must_use]
    pub(crate) fn key_consumed(&self, key: PhysicalKeyCode) -> bool {
        self.consumed_keys.contains(&key)
    }

    /// A local shortcut took the first press of `key`. The key stays consumed until
    /// [`Self::release_consumed_key`] sees it come up.
    pub(crate) fn consume_key(&mut self, key: PhysicalKeyCode) {
        if !self.consumed_keys.contains(&key) {
            self.consumed_keys.push(key);
        }
    }

    /// `key` came up, or went down again with no shortcut on it. Returns whether a shortcut
    /// had taken it.
    pub(crate) fn release_consumed_key(&mut self, key: PhysicalKeyCode) -> bool {
        let Some(i) = self.consumed_keys.iter().position(|k| *k == key) else {
            return false;
        };
        self.consumed_keys.swap_remove(i);
        true
    }

    /// Press or release the primary mouse button on the host. Returns whether an event went
    /// out. A release is sent only for a press the host holds.
    pub(crate) fn forward_button(&mut self, pressed: bool) -> bool {
        if pressed {
            if !self.input_gate_open() || self.remote_held.button {
                return false;
            }
            self.remote_held.button = true;
            self.send_input_kind(InputKind::MouseButton, 0, 1, 0);
            return true;
        }
        if !std::mem::take(&mut self.remote_held.button) {
            return false;
        }
        self.send_input_kind(InputKind::MouseButton, 0, 0, 0);
        true
    }

    /// Ungated redundant `ReleaseAll` burst. Callers go through [`Self::release_all_remote`]
    /// or [`Self::release_for_local_shortcut`] so [`RemoteHeld`] stays in step.
    fn send_release_all_ungated(&mut self) {
        self.pinch_active = false;
        #[cfg(test)]
        self.wire_log.push(WireInput::ReleaseAll);
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::ReleaseAllNow);
        }
    }

    /// [`Self::release_all_remote`] for a queued update of the viewer in `scope` (a stats
    /// tick, a recovery report, a disconnect).
    ///
    /// Such an update checks its scope and releases afterwards, and a replacement viewer can
    /// be installed in between. So the burst is addressed to the viewer of `scope` and to no
    /// other: a replacement never gets a `ReleaseAll` that was meant for its predecessor.
    pub(crate) fn release_all_for_scope(&mut self, scope: &ViewerScope) {
        self.remote_held.clear();
        self.key_translator.reset();
        self.exit_capture_without_release(CaptureExitReason::Disconnect);
        self.last_synced_abs = None;
        self.pinch_active = false;
        #[cfg(test)]
        self.wire_log.push(WireInput::ReleaseAll);
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::ReleaseAllFor(scope.generation()));
        }
    }

    /// Safety invariant: `FocusLost`, leaving the Viewer tab, disabling forwarding, or the
    /// stream going away can NEVER strand held keys, modifiers or buttons on the host. Always
    /// sends, whatever [`RemoteHeld`] believes.
    pub(crate) fn release_all_remote(&mut self) {
        self.remote_held.clear();
        self.key_translator.reset();
        self.last_synced_abs = None;
        self.pinch_active = false;
        self.send_release_all_ungated();
    }

    /// A local shortcut is about to act and its key never reaches the host. When the host
    /// already holds something (the shortcut's own modifiers), release it first. Always resets
    /// `key_translator` alongside `ReleaseAll` so translator state can never desync. Returns
    /// whether a `ReleaseAll` went out.
    pub(crate) fn release_for_local_shortcut(&mut self) -> bool {
        let had_translator_held = !self.key_translator.physical_held().is_empty()
            || !self.key_translator.virtual_held().is_empty();
        self.key_translator.reset();
        if !self.remote_held.any() {
            return false;
        }
        if had_translator_held {
            // `key_translator` was reset, so do not park modifiers it no longer tracks.
            self.remote_held.clear();
        } else {
            self.remote_held.park_modifiers();
        }
        self.send_release_all_ungated();
        true
    }

    /// Switch the workspace tab. Leaving the Viewer unmounts the canvas, which can no longer
    /// hear a release, so everything held on the host is released first.
    pub(crate) fn set_tab(&mut self, tab: ShellTab) {
        if self.tab == ShellTab::Viewer && tab != ShellTab::Viewer {
            self.pointer_in_video_rect = false;
            self.file_drop.clear_hover();
            self.host_takeover.reset();
            self.release_all_remote();
            self.exit_capture_without_release(CaptureExitReason::FocusLost);
        }
        self.tab = tab;
        self.sync_diagnostics_ticker_mode();
        self.sync_capture_backends(None);
        self.sync_input_events_sent();
    }

    /// The window gained or lost focus. Losing it releases everything on the host at once,
    /// whichever element had the keyboard.
    pub(crate) fn on_window_focus(&mut self, focused: bool) {
        self.window_is_focused = focused;
        #[cfg(target_os = "macos")]
        self.mac_tap.set_window_is_key(focused);
        if !focused {
            self.pointer_in_video_rect = false;
            self.file_drop.clear_hover();
            self.on_keyboard_lost();
        } else {
            #[cfg(target_os = "macos")]
            self.refresh_macos_ax_trust();
            self.sync_capture_backends(None);
        }
    }

    /// This window, or the canvas in it, lost the keyboard. Everything on the host is
    /// released at once. No key that is down now reports its release here, so the keys a
    /// shortcut took are forgotten too.
    pub(crate) fn on_keyboard_lost(&mut self) {
        self.consumed_keys.clear();
        self.release_all_remote();
        self.exit_capture_without_release(CaptureExitReason::FocusLost);
    }

    /// Window close or app quit. Runs the session's bounded exit teardown. Both hooks call
    /// this and the second call does nothing (`None`).
    pub(crate) fn with_io_fabric_worker(mut self, worker: IoFabricWorkerHandle) -> Self {
        self.io_fabric.socket_label = worker.socket_label().to_owned();
        self.io_fabric_worker = Some(worker);
        self
    }

    /// Synchronise `io-fabric` focus with the active KVM seat focus target when
    /// `follow_mouse_focus` is enabled. Non-blocking and deduplicated via
    /// `io_fabric_last_synced_focus` unless `force` is `true`.
    pub(crate) fn sync_io_fabric_focus_target(&mut self, focus_remote: bool, force: bool) {
        let follow_mouse_focus = self.io_fabric.follow_mouse_focus;
        let active = self
            .active_seat_session()
            .map(|active| (active.peer_label.clone(), active.peer_daemon_id.clone()));
        let peer_id = match active {
            Some((peer_label, peer_daemon_id)) => self.io_fabric_last_synced_focus.sync(
                follow_mouse_focus,
                Some(FocusSyncTarget {
                    focus_remote,
                    peer_label: &peer_label,
                    peer_daemon_id: peer_daemon_id.as_deref(),
                }),
                self.io_fabric.status.as_ref(),
                force,
            ),
            None => self.io_fabric_last_synced_focus.sync(
                follow_mouse_focus,
                None,
                self.io_fabric.status.as_ref(),
                force,
            ),
        };
        let Some(peer_id) = peer_id else {
            return;
        };
        if let Some(worker) = &self.io_fabric_worker {
            worker.send(IoFabricAction::FocusPeer(peer_id));
        } else {
            self.io_fabric
                .apply_preview_action(&IoFabricAction::FocusPeer(peer_id));
        }
    }

    pub(crate) fn sync_io_fabric_focus_from_seat(&mut self, force: bool) {
        let Some(focus_remote) = self.active_seat_session().map(|s| s.focus_remote) else {
            self.io_fabric_last_synced_focus.clear();
            return;
        };
        self.sync_io_fabric_focus_target(focus_remote, force);
    }

    pub(crate) fn dispatch_io_fabric_action(&mut self, action: IoFabricAction) {
        if self.io_fabric.apply_local_ui_action(&action) {
            if matches!(action, IoFabricAction::ToggleFollowMouseFocus) {
                if self.io_fabric.follow_mouse_focus {
                    self.sync_io_fabric_focus_from_seat(true);
                } else {
                    self.io_fabric_last_synced_focus.clear();
                }
            }
            return;
        }
        if let Some(worker) = &self.io_fabric_worker {
            self.io_fabric.busy = true;
            worker.send(action);
        } else {
            self.io_fabric.apply_preview_action(&action);
        }
    }

    #[must_use]
    pub(crate) fn with_rune_trace(
        mut self,
        rune_trace: Option<crate::rune_trace::RuneTraceHandle>,
    ) -> Self {
        self.rune_trace = rune_trace;
        self
    }

    pub(crate) fn teardown_for_exit(&mut self) -> Option<ExitTeardown> {
        if let Some(trace) = self.rune_trace.take() {
            trace.flush_to_stderr();
        }
        if let Some(worker) = &self.io_fabric_worker {
            worker.stop();
        }
        self.consumed_keys.clear();
        self.remote_held.clear();
        self.key_translator.reset();
        self.reset_file_drop_session();
        self.exit_capture_without_release(CaptureExitReason::Disconnect);
        #[cfg(target_os = "macos")]
        self.mac_tap.shutdown(&self.rt_bridge);
        self.last_synced_abs = None;
        self.pinch_active = false;
        self.session.as_ref().and_then(SessionHandle::teardown)
    }

    /// Toggle input forwarding; turning forwarding OFF always fires an ungated `ReleaseAll`.
    pub(crate) fn set_input_forwarding(&mut self, enabled: bool) {
        let was_enabled = self.input_forwarding;
        self.input_forwarding = enabled;
        if !enabled {
            self.pinch_active = false;
            self.file_drop.clear_hover();
            if was_enabled {
                self.release_all_remote();
            }
            self.exit_capture_without_release(CaptureExitReason::ViewOnly);
        } else {
            self.sync_capture_backends(None);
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
                present_ms: 0.0,
                zero_copy: true,
                used_nv12_renderer: true,
                frames_rendered: 4820,
                gpu_confirmed_frames: 0,
                recovery_epoch: 0,
                recovery_confirmed_frames: 0,
                fec_recovered: 0,
                fec_group_size: 8,
                needs_keyframe: false,
                push_frame_errors: 0,
                consecutive_push_frame_errors: 0,
            },
            cursor: CursorOverlayState {
                visible: true,
                remote_visible: true,
                norm_x: 0.62,
                norm_y: 0.44,
                remote_norm_x: 0.62,
                remote_norm_y: 0.44,
                shape_id: 1,
                seq: 912,
                ..CursorOverlayState::default()
            },
            video_peer_connected: true,
            seat_agent_connected: true,
            seat_agent_error: None,
            seat_descriptor: Some(seat_descriptor),
            permissions,
            permissions_probing: false,
            show_hud: true,
            input_forwarding: true,
            input_events_sent: 1_240,
            input_events_sent_live: AtomicU64::new(1_240),
            appearance: ColorScheme::System,
            listen_addr: None,
            is_fixture_scene: true,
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
        if matches!(
            self.status,
            ConnectionStatus::Waiting | ConnectionStatus::Disconnected
        ) {
            return changed;
        }
        let recorded = self.record_waterfall_sample(now_us);
        let waterfall_visible = self.tab == ShellTab::Viewer
            && !self.immersive_fullscreen.load(Ordering::Acquire)
            && self.waterfall.visible;
        changed || (recorded && waterfall_visible)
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
            let present = self.telemetry.present_ms;
            snapshot.last_present_ms = (present.is_finite() && present > 0.0).then_some(present);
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

    /// Captures the allowlisted summary input from the live telemetry before a disconnect reset.
    #[must_use]
    pub(crate) fn redacted_attempt_summary_input(&self) -> crate::link_hud::RedactedAttemptInput {
        let status_label = match self.status {
            ConnectionStatus::Waiting => "waiting",
            ConnectionStatus::Live => "live",
            ConnectionStatus::IdleSkipping => "idle_skipping",
            ConnectionStatus::Degraded => "degraded",
            ConnectionStatus::Reconnecting => "reconnecting",
            ConnectionStatus::Disconnected => "disconnected",
        };
        let samples = self.waterfall.samples();
        let waterfall = crate::link_hud::WaterfallHud::summarise(&samples);
        crate::link_hud::RedactedAttemptInput {
            runtime: crate::link_hud::RuntimeMediaProbe::detect(),
            is_fixture_scene: self.is_fixture_scene,
            status_label,
            route: self.telemetry.route.clone(),
            video_peer_connected: self.video_peer_connected,
            frames_rendered: self.telemetry.frames_rendered,
            gpu_confirmed_frames: self.telemetry.gpu_confirmed_frames,
            recovery_epoch: self.telemetry.recovery_epoch,
            recovery_confirmed_frames: self.telemetry.recovery_confirmed_frames,
            zero_copy: self.telemetry.zero_copy,
            push_frame_errors: self.telemetry.push_frame_errors,
            drop_events: self.drop_events(),
            fec_recovered: self
                .telemetry
                .has_stats
                .then_some(self.telemetry.fec_recovered),
            needs_keyframe: self
                .telemetry
                .has_stats
                .then_some(self.telemetry.needs_keyframe),
            waterfall,
        }
    }

    /// Builds a strictly allowlisted, redacted attempt summary safe to copy for triage.
    #[must_use]
    pub(crate) fn redacted_attempt_summary(&self) -> String {
        if self.status == ConnectionStatus::Disconnected
            && let Some(mut saved) = self.last_disconnect_summary.clone()
        {
            saved.status_label = "disconnected";
            return crate::link_hud::format_redacted_attempt_summary(&saved);
        }
        let input = self.redacted_attempt_summary_input();
        let summary = crate::link_hud::format_redacted_attempt_summary(&input);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if !self.is_fixture_scene
            && self.status != ConnectionStatus::Disconnected
            && let Some(audio) =
                crate::ui::sound_handle(self).and_then(|handle| handle.audio_telemetry())
        {
            let mut summary = summary;
            plugged_in_desktop_surface::audio_summary::append(&mut summary, &audio);
            return summary;
        }
        summary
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
        s.io_fabric = IoFabricPanelState::sample_desk();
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
        Self {
            appearance: ColorScheme::System,
            is_fixture_scene: true,
            ..Self::default()
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "home(tests): unit tests spawn concurrent viewer actors and pace assertions"
)]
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
            on_disconnect: None,
            current: Arc::default(),
            generation: 0,
            drops: Arc::default(),
            last_error_notice: Mutex::default(),
            _stop_signal: StopSignal(Arc::default()),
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
            on_disconnect: None,
            current: Arc::default(),
            generation: 0,
            drops: Arc::default(),
            last_error_notice: Mutex::default(),
            _stop_signal: StopSignal(Arc::default()),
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
        assert!(st.telemetry.route.is_capped_recovery());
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
        assert!(!st.telemetry.route.is_capped_recovery());

        // No media while waiting: route still tracked, no waterfall bins.
        st.status = ConnectionStatus::Waiting;
        let before = st.waterfall.recorded_len();
        let _ = st.on_wan_tick(None, 9_000_000);
        assert_eq!(st.waterfall.recorded_len(), before);
    }

    #[test]
    fn immersive_fullscreen_and_off_tab_suppress_waterfall_rebuilds() {
        let mut st = ViewerState::scene_viewer_live();
        st.waterfall.visible = true;
        st.tab = ShellTab::Viewer;
        st.immersive_fullscreen.store(true, Ordering::Release);
        assert!(
            !st.on_wan_tick(None, 2_000_000),
            "waterfall sample must not request rebuild in immersive fullscreen"
        );
        st.immersive_fullscreen.store(false, Ordering::Release);
        st.tab = ShellTab::Peers;
        assert!(
            !st.on_wan_tick(None, 2_100_000),
            "waterfall sample must not request rebuild off Viewer tab"
        );
        st.tab = ShellTab::Viewer;
        assert!(
            st.on_wan_tick(None, 2_200_000),
            "waterfall sample must request rebuild when visible on Viewer tab"
        );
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

    const CMD: u16 = hid::KEY_LEFT_GUI as u16;
    const SHIFT: u16 = hid::KEY_LEFT_SHIFT as u16;
    const KEY_A: u16 = hid::KEY_A as u16;
    const KEY_C: u16 = hid::KEY_C as u16;
    const KEY_I: u16 = hid::KEY_I as u16;

    #[test]
    fn tab_switch_and_window_focus_loss_release_everything_at_once() {
        let mut st = ViewerState::scene_viewer_live();
        assert!(st.forward_key(SHIFT, true));
        assert!(st.forward_key(KEY_A, true));
        assert!(st.forward_button(true));
        assert!(st.remote_held.key_down(SHIFT) && st.remote_held.button_down());
        st.wire_log.clear();

        // Leaving the Viewer unmounts the canvas: one ReleaseAll, before the tab changes.
        st.set_tab(ShellTab::Topology);
        assert_eq!(st.tab, ShellTab::Topology);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert!(!st.remote_held.any());

        // The physical releases that follow have nothing left to release on the host.
        assert!(!st.forward_key(KEY_A, false));
        assert!(!st.forward_key(SHIFT, false));
        assert!(!st.forward_button(false));
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);

        // Moving between other tabs, or back to the Viewer, sends nothing.
        st.set_tab(ShellTab::Peers);
        st.set_tab(ShellTab::Viewer);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);

        // Window focus loss releases at once, held keys or not. Focus gain sends nothing.
        assert!(st.forward_key(KEY_A, true));
        st.wire_log.clear();
        st.on_window_focus(false);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert!(!st.remote_held.any());
        st.on_window_focus(true);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        st.on_window_focus(false);
        assert_eq!(st.wire_log, [WireInput::ReleaseAll, WireInput::ReleaseAll]);
    }

    #[test]
    fn local_shortcut_releases_forwarded_modifiers_and_never_leaks_an_unpaired_edge() {
        // Cmd goes to the host, then Cmd+I is taken locally.
        let mut st = ViewerState::scene_viewer_live();
        assert!(st.forward_key(CMD, true));
        assert!(st.release_for_local_shortcut());
        assert_eq!(
            st.wire_log,
            [WireInput::key_down(CMD), WireInput::ReleaseAll]
        );
        assert!(!st.remote_held.any());
        assert!(
            !st.release_for_local_shortcut(),
            "auto-repeat of the shortcut has nothing left to release"
        );
        // I comes up, then Cmd: the host has no press for either, so neither is sent.
        assert!(!st.forward_key(KEY_I, false));
        assert!(!st.forward_key(CMD, false));
        assert_eq!(st.wire_log.len(), 2);

        // Cmd stays down after the shortcut and C follows: the host must see Cmd+C, never a
        // bare C, and every press gets exactly one release.
        st.wire_log.clear();
        assert!(st.forward_key(CMD, true));
        assert!(st.release_for_local_shortcut());
        assert!(!st.forward_key(KEY_I, false));
        assert!(st.forward_key(KEY_C, true));
        assert!(st.forward_key(KEY_C, false));
        assert!(st.forward_key(CMD, false));
        assert_eq!(
            st.wire_log,
            [
                WireInput::key_down(CMD),
                WireInput::ReleaseAll,
                WireInput::key_down(CMD),
                WireInput::key_down(KEY_C),
                WireInput::key_up(KEY_C),
                WireInput::key_up(CMD),
            ]
        );
        assert!(!st.remote_held.any());

        // A non-modifier held through the shortcut is released by the ReleaseAll and is not
        // pressed again; its own release is dropped.
        st.wire_log.clear();
        assert!(st.forward_key(KEY_A, true));
        assert!(st.forward_key(CMD, true));
        assert!(st.release_for_local_shortcut());
        assert!(!st.forward_key(KEY_A, false));
        assert!(!st.forward_key(CMD, false));
        assert_eq!(
            st.wire_log,
            [
                WireInput::key_down(KEY_A),
                WireInput::key_down(CMD),
                WireInput::ReleaseAll,
            ]
        );

        // Nothing was forwarded (forwarding is off): the shortcut sends no ReleaseAll.
        st.set_input_forwarding(false);
        st.wire_log.clear();
        assert!(!st.forward_key(CMD, true));
        assert!(!st.release_for_local_shortcut());
        assert!(!st.forward_key(CMD, false));
        assert!(st.wire_log.is_empty());
    }

    #[test]
    fn modifier_snapshot_reconciles_only_keys_that_raised_their_own_family() {
        const ALT: u16 = hid::KEY_LEFT_ALT as u16;
        let alt = Mods {
            alt: true,
            ..Mods::default()
        };
        let logo = Mods {
            logo: true,
            ..Mods::default()
        };
        let alt_and_logo = Mods { alt: true, ..logo };

        // Plain layout: the Alt key raises `alt`. Its KeyUp is lost, and the snapshot that
        // shows `alt` up releases it on the host.
        let mut st = ViewerState::scene_viewer_live();
        assert!(st.forward_key(ALT, true));
        assert!(!st.reconcile_modifiers(alt));
        assert!(st.reconcile_modifiers(Mods::default()));
        assert_eq!(
            st.wire_log,
            [WireInput::key_down(ALT), WireInput::key_up(ALT)]
        );
        assert!(!st.remote_held.any());

        // `altwin:swap_alt_win`: here the Alt key raises `logo` and the Super key raises
        // `alt`. Keys go to the host by position, so a family going up says nothing about
        // them. The Alt key comes up, `logo` goes up, and the Super key the host holds as
        // Left GUI must stay down.
        st.wire_log.clear();
        assert!(st.forward_key(ALT, true));
        assert!(!st.reconcile_modifiers(logo));
        assert!(st.forward_key(CMD, true));
        assert!(!st.reconcile_modifiers(alt_and_logo));
        assert!(st.forward_key(ALT, false));
        assert!(!st.reconcile_modifiers(alt));
        assert!(st.remote_held.key_down(CMD));
        assert!(st.forward_key(CMD, false));
        assert!(!st.reconcile_modifiers(Mods::default()));
        assert_eq!(
            st.wire_log,
            [
                WireInput::key_down(ALT),
                WireInput::key_down(CMD),
                WireInput::key_up(ALT),
                WireInput::key_up(CMD),
            ]
        );
    }

    #[test]
    fn losing_the_keyboard_forgets_shortcut_keys_and_releases_the_host() {
        let mut st = ViewerState::scene_viewer_live();
        st.consume_key(PhysicalKeyCode::KeyI);
        st.consume_key(PhysicalKeyCode::KeyI);
        assert!(st.key_consumed(PhysicalKeyCode::KeyI));
        assert!(st.forward_key(KEY_A, true));
        st.wire_log.clear();

        // No key that is down now reports its release to this window.
        st.on_window_focus(false);
        assert!(!st.key_consumed(PhysicalKeyCode::KeyI));
        assert!(!st.release_consumed_key(PhysicalKeyCode::KeyI));
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
        assert!(!st.remote_held.any());
    }

    #[test]
    fn viewer_stopped_latch_closes_when_the_viewer_threads_let_go_of_their_host() {
        use std::sync::mpsc;

        let stopped = Arc::new(ViewerStopped::default());
        let adapter: Arc<dyn ScreenShareHost> = Arc::new(ScopedViewer {
            sink: Arc::new(ViewerTestSink),
            post_notice: Box::new(|_| {}),
            on_disconnect: None,
            current: Arc::default(),
            generation: 0,
            drops: Arc::default(),
            last_error_notice: Mutex::default(),
            _stop_signal: StopSignal(Arc::clone(&stopped)),
        });
        // The stand-in viewer thread holds the adapter until it ends, as the viewer thread
        // and its decode thread do.
        let (end, ended) = mpsc::channel::<()>();
        let viewer_thread = std::thread::spawn(move || {
            let _ = ended.recv();
            drop(adapter);
        });
        let (report, joined) = mpsc::channel();
        let waiter = {
            let stopped = Arc::clone(&stopped);
            std::thread::spawn(move || {
                stopped.wait();
                let _ = report.send(());
            })
        };

        // Nothing but the end of the viewer thread closes the latch.
        assert!(joined.recv_timeout(Duration::from_millis(100)).is_err());
        assert!(!stopped.is_stopped());
        end.send(()).expect("end the viewer thread");
        joined
            .recv_timeout(Duration::from_secs(5))
            .expect("the wait ends with the viewer thread");
        assert!(stopped.is_stopped());
        viewer_thread.join().expect("viewer thread");
        waiter.join().expect("waiter");
        // A later wait returns at once.
        stopped.wait();
    }

    #[test]
    fn button_release_is_sent_once_and_only_for_a_press_the_host_holds() {
        let mut st = ViewerState::scene_viewer_live();
        assert!(!st.forward_button(false), "no press on the host yet");
        assert!(st.forward_button(true));
        assert!(st.forward_button(false));
        assert!(!st.forward_button(false));
        assert_eq!(
            st.wire_log,
            [WireInput::button(true), WireInput::button(false)]
        );

        // Turning forwarding off mid-drag releases with ReleaseAll, and the late Up is dropped.
        st.wire_log.clear();
        assert!(st.forward_button(true));
        st.set_input_forwarding(false);
        assert!(!st.forward_button(false));
        assert_eq!(
            st.wire_log,
            [WireInput::button(true), WireInput::ReleaseAll]
        );

        // A disconnect forgets what was held: the old session released it on shutdown.
        st.set_input_forwarding(true);
        assert!(st.forward_button(true));
        assert!(st.forward_key(KEY_A, true));
        st.reset_viewer();
        assert!(!st.remote_held.any());
    }

    #[test]
    fn exit_teardown_is_a_no_op_twice_without_a_session() {
        let mut st = ViewerState::scene_viewer_live();
        assert!(st.forward_key(KEY_A, true));
        assert!(st.teardown_for_exit().is_none(), "on_close in fixture mode");
        assert!(st.teardown_for_exit().is_none(), "on_quit in fixture mode");
        assert!(!st.remote_held.any());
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

    #[test]
    fn scoped_viewer_captures_last_notice_and_stats_reason_for_disconnect() {
        let seen = Arc::new(Mutex::new(Vec::<(SocketAddr, Option<String>)>::new()));
        let seen_cb = Arc::clone(&seen);
        let current = Arc::new(AtomicU64::new(3));
        let viewer = ScopedViewer {
            sink: Arc::new(ViewerTestSink),
            post_notice: Box::new(|_| {}),
            on_disconnect: Some(Box::new(move |addr, reason| {
                lock_or_recover(&seen_cb).push((addr, reason));
            })),
            current: Arc::clone(&current),
            generation: 3,
            drops: Arc::default(),
            last_error_notice: Mutex::default(),
            _stop_signal: StopSignal(Arc::default()),
        };
        let addr: SocketAddr = "127.0.0.1:24940".parse().expect("addr");

        viewer.on_notice("Pinned screen viewer setup failed: connection refused".into());
        viewer.on_peer_disconnected(addr);
        assert_eq!(
            lock_or_recover(&seen).as_slice(),
            &[(
                addr,
                Some("Pinned screen viewer setup failed: connection refused".to_owned()),
            )]
        );

        // Stats notices (e.g. decoder errors) are also captured for disconnect surfacing.
        viewer.on_stats(plugged_in_session::SessionStats {
            status: plugged_in_session::SessionLinkStatus::Degraded,
            width: 1920,
            height: 1080,
            fps: 0.0,
            bitrate_mbps: 0.0,
            decode_ms: 0.0,
            gpu_ms: 0.0,
            zero_copy: false,
            used_nv12_renderer: false,
            frames_rendered: 12,
            fec_recovered: 0,
            needs_keyframe: true,
            notice: Some("Video decode error: bitstream reset".into()),
        });
        viewer.on_peer_disconnected(addr);
        assert_eq!(
            lock_or_recover(&seen).last(),
            Some(&(addr, Some("Video decode error: bitstream reset".to_owned())))
        );

        // Once the generation advances, stale callbacks never invoke `on_disconnect`.
        current.store(4, Ordering::Release);
        viewer.on_notice("stale notice".into());
        viewer.on_peer_disconnected(addr);
        assert_eq!(lock_or_recover(&seen).len(), 2);
    }

    #[test]
    fn scoped_viewer_ignores_informational_notices_and_clears_transient_errors_on_healthy_stats() {
        let seen = Arc::new(Mutex::new(Vec::<(SocketAddr, Option<String>)>::new()));
        let seen_cb = Arc::clone(&seen);
        let posted = Arc::new(Mutex::new(Vec::<String>::new()));
        let posted_cb = Arc::clone(&posted);
        let current = Arc::new(AtomicU64::new(5));
        let viewer = ScopedViewer {
            sink: Arc::new(ViewerTestSink),
            post_notice: Box::new(move |notice| {
                lock_or_recover(&posted_cb).push(notice.message);
            }),
            on_disconnect: Some(Box::new(move |addr, reason| {
                lock_or_recover(&seen_cb).push((addr, reason));
            })),
            current: Arc::clone(&current),
            generation: 5,
            drops: Arc::default(),
            last_error_notice: Mutex::default(),
            _stop_signal: StopSignal(Arc::default()),
        };
        let addr: SocketAddr = "127.0.0.1:24940".parse().expect("addr");
        let healthy_stats = plugged_in_session::SessionStats {
            status: plugged_in_session::SessionLinkStatus::Live,
            width: 1920,
            height: 1080,
            fps: 120.0,
            bitrate_mbps: 18.0,
            decode_ms: 1.5,
            gpu_ms: 0.4,
            zero_copy: true,
            used_nv12_renderer: true,
            frames_rendered: 240,
            fec_recovered: 0,
            needs_keyframe: false,
            notice: None,
        };

        // (a) Informational network rebind notice is shown in UI, but NEVER becomes a disconnect
        // reason after healthy stats.
        viewer.on_notice("Network path rebound cleanly (#1)".into());
        assert_eq!(
            lock_or_recover(&posted).as_slice(),
            &["Network path rebound cleanly (#1)".to_owned()]
        );
        viewer.on_stats(healthy_stats.clone());
        viewer.on_peer_disconnected(addr);
        assert_eq!(lock_or_recover(&seen).as_slice(), &[(addr, None)]);

        // Transient decode error is cleared once healthy stats (`notice: None`) resume.
        let mut degraded = healthy_stats.clone();
        degraded.status = plugged_in_session::SessionLinkStatus::Degraded;
        degraded.needs_keyframe = true;
        degraded.notice = Some("Video decode error: bitstream reset".into());
        viewer.on_stats(degraded);
        viewer.on_stats(healthy_stats);
        viewer.on_peer_disconnected(addr);
        assert_eq!(lock_or_recover(&seen).last(), Some(&(addr, None)));

        // (c) Genuine setup/session error without recovery is preserved on disconnect.
        viewer.on_notice("Pinned screen viewer setup failed: connection refused".into());
        viewer.on_peer_disconnected(addr);
        assert_eq!(
            lock_or_recover(&seen).last(),
            Some(&(
                addr,
                Some("Pinned screen viewer setup failed: connection refused".to_owned()),
            ))
        );
    }

    #[test]
    fn viewer_push_frame_error_emits_no_misclassified_flight_recorder_event() {
        use plugged_in_media::{
            ColorMatrix, FrameBacking, PixelFormat, VideoFrame, generate_test_card_with_format,
        };

        let app = rune::App::new(rune::AppSpec::new(
            "viewer-push-err-telemetry-test",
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
        let session = SessionHandle::new(
            host,
            None,
            None,
            handle,
            Arc::new(AtomicBool::new(false)),
            None,
        );
        let starting = session
            .begin_viewer("scr-no-vsync-misclass".into(), None)
            .expect("a plain viewer start is never refused");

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
        assert!(
            !starting
                .host
                .on_video_frame(&invalid_frame, false)
                .presented
        );
        assert_eq!(starting.host.drops.load(Ordering::Relaxed), 1);
        assert_eq!(starting.sink.push_error_snapshot().total, 1);
        assert!(
            starting.telemetry.flight_recorder().snapshot().is_empty(),
            "desktop push_frame errors must not emit misclassified ViewerVsyncMissed events"
        );
    }

    #[test]
    fn reconcile_local_override_waits_for_the_window_and_reports_only_visible_changes() {
        let t0 = 2_000_000;
        let mut cursor = CursorOverlayState::default();

        // Nothing armed: nothing to reconcile, whatever the time.
        assert!(!cursor.reconcile_local_override(t0));

        // The pointer moves. The remote echo lands on the same quantized cell meanwhile.
        assert!(cursor.apply_local_pointer(0.40, 0.60, t0));
        let echo = CursorUpdate {
            visible: true,
            norm_x: 0.40,
            norm_y: 0.60,
            shape_id: 1,
            seq: 5,
            ..CursorUpdate::default()
        };
        assert!(!cursor.apply_remote(echo, t0 + 30_000));

        // The window is still open: the local position keeps its authority.
        assert!(!cursor.reconcile_local_override(t0 + LOCAL_CURSOR_AUTHORITY_US - 1));
        assert_eq!(
            cursor.local_override_until_us,
            t0 + LOCAL_CURSOR_AUTHORITY_US
        );

        // It closes with the remote cursor where the local one is: authority ends, and
        // nothing visible changed.
        assert!(!cursor.reconcile_local_override(t0 + LOCAL_CURSOR_AUTHORITY_US));
        assert_eq!(cursor.local_override_until_us, 0);
        assert!(cursor.visible);
        assert!(!cursor.reconcile_local_override(t0 + 10 * LOCAL_CURSOR_AUTHORITY_US));

        // The host took the cursor into the video while the override was armed: the overlay
        // is hidden, not moved.
        let t1 = t0 + 1_000_000;
        assert!(cursor.apply_local_pointer(0.10, 0.10, t1));
        cursor.owner = CursorOwner::EmbeddedInVideo;
        assert!(cursor.reconcile_local_override(t1 + LOCAL_CURSOR_AUTHORITY_US));
        assert!(!cursor.visible);
        assert!((cursor.norm_x - 0.10).abs() < 1e-6);
        assert_eq!(cursor.local_override_until_us, 0);
    }

    #[test]
    fn idle_cursor_snaps_to_the_remote_position_without_rebuilding_the_view() {
        let mut s = ViewerState::scene_viewer_live();
        let t0 = 5_000_000;

        // The local pointer moves and predicts the cursor at (0.80, 0.20).
        s.apply_local_pointer(0.80, 0.20, t0);
        let predicted = s.cursor_offset.get();
        assert_eq!(
            s.cursor.local_override_until_us,
            t0 + LOCAL_CURSOR_AUTHORITY_US
        );

        // `PICR` echoes arrive inside the 150 ms window. They are kept, not applied.
        // The final echo `(0.79, 0.21)` is within the 0.02 takeover threshold (minor rounding
        // drift, not a physical host mouse takeover).
        for (seq, x, y) in [(913, 0.70, 0.26), (914, 0.79, 0.21)] {
            let echo = CursorUpdate {
                visible: true,
                norm_x: x,
                norm_y: y,
                shape_id: 1,
                seq,
                ..CursorUpdate::default()
            };
            assert!(!s.apply_remote_cursor(echo, t0 + 40_000));
        }
        assert_eq!(s.cursor_offset.get(), predicted);
        assert!((s.cursor.remote_norm_x - 0.79).abs() < 1e-6);
        assert!((s.cursor.remote_norm_y - 0.21).abs() < 1e-6);

        // The pointer stops and no further `PICR` arrives. Inside the window nothing moves.
        assert!(!s.reconcile_idle_cursor(t0 + LOCAL_CURSOR_AUTHORITY_US - 1));
        assert_eq!(s.cursor_offset.get(), predicted);

        // The window ends: the overlay snaps to the last remote position through `Live`.
        // Because the drift is below the takeover threshold and the glyph is unchanged, the view
        // is not rebuilt.
        assert!(
            !s.reconcile_idle_cursor(t0 + LOCAL_CURSOR_AUTHORITY_US),
            "a sub-takeover position-only snap must not rebuild the view"
        );
        assert!(!s.host_takeover.is_takeover());
        assert!((s.cursor.norm_x - 0.79).abs() < 1e-6);
        assert!((s.cursor.norm_y - 0.21).abs() < 1e-6);
        assert!(s.cursor.visible);
        assert_eq!(s.cursor.local_override_until_us, 0);
        assert_ne!(s.cursor_offset.get(), predicted);
        assert_eq!(s.cursor_offset.get(), s.cursor_overlay_origin());

        // Reconciled once. A later wake finds nothing to do.
        let snapped = s.cursor_offset.get();
        assert!(!s.reconcile_idle_cursor(t0 + 3 * LOCAL_CURSOR_AUTHORITY_US));
        assert_eq!(s.cursor_offset.get(), snapped);

        // A distant physical host mouse move after the idle window triggers takeover and rebuilds.
        let takeover_move = CursorUpdate {
            visible: true,
            norm_x: 0.20,
            norm_y: 0.75,
            shape_id: 1,
            seq: 915,
            ..CursorUpdate::default()
        };
        assert!(s.apply_remote_cursor(takeover_move, t0 + 4 * LOCAL_CURSOR_AUTHORITY_US));
        assert!(s.host_takeover.is_takeover());
    }

    #[test]
    fn idle_cursor_hides_the_glyph_and_rebuilds_when_the_remote_cursor_is_hidden() {
        let mut s = ViewerState::scene_viewer_live();
        let t0 = 7_000_000;
        s.apply_local_pointer(0.55, 0.45, t0);
        assert!(s.cursor.glyph().is_some());

        // The host hides its cursor while the local pointer still holds authority.
        let hidden = CursorUpdate {
            visible: false,
            norm_x: 0.55,
            norm_y: 0.45,
            shape_id: 1,
            seq: 913,
            ..CursorUpdate::default()
        };
        assert!(!s.apply_remote_cursor(hidden, t0 + 20_000));
        assert!(
            s.cursor.glyph().is_some(),
            "the local prediction still shows"
        );
        assert!(!s.cursor.remote_visible);

        // The pointer rests: the glyph goes away, which the view has to hear about.
        assert!(
            s.reconcile_idle_cursor(t0 + LOCAL_CURSOR_AUTHORITY_US),
            "a glyph that disappears must rebuild the view"
        );
        assert!(!s.cursor.visible);
        assert!(s.cursor.glyph().is_none());
        assert_eq!(s.cursor.local_override_until_us, 0);
    }

    #[test]
    fn idle_cursor_deadline_extension_and_lost_claim_never_lose_the_wake() {
        let micros = Duration::from_micros;
        let schedule = IdleCursorSchedule::default();
        assert_eq!(schedule.step(0), IdleCursorStep::Idle);

        // The pointer moves: deadline D1.
        schedule.arm(150_000);
        assert_eq!(
            schedule.step(100_000),
            IdleCursorStep::Sleep(micros(50_000))
        );

        // It keeps moving: D1 becomes D2 with no wake sent. The worker wakes at D1, reads
        // the deadline again and sleeps on to D2. It neither fires early nor goes idle.
        schedule.arm(230_000);
        assert_eq!(
            schedule.step(150_000),
            IdleCursorStep::Sleep(micros(80_000))
        );

        // The race at the deadline: the worker has read D2 as due, and a pointer move lands
        // before its compare-and-swap. The claim fails and the new deadline D3 stays armed.
        let read_as_due = schedule.deadline_us();
        assert_eq!(read_as_due, 230_000);
        schedule.arm(310_000);
        assert!(
            !schedule.claim(read_as_due),
            "a moved deadline is not claimed"
        );
        assert_eq!(schedule.deadline_us(), 310_000);
        assert_eq!(
            schedule.step(230_000),
            IdleCursorStep::Sleep(micros(80_000)),
            "the retry sleeps to the moved deadline: its wake is not lost"
        );

        // The pointer rests: D3 fires exactly once, then the worker is idle.
        assert_eq!(schedule.step(310_000), IdleCursorStep::Fire);
        assert_eq!(schedule.deadline_us(), 0);
        assert_eq!(schedule.step(400_000), IdleCursorStep::Idle);
    }

    #[test]
    fn idle_cursor_worker_fires_once_after_the_last_move_and_stops_cleanly() {
        const WAIT: Duration = Duration::from_secs(5);
        let now = plugged_in_media::now_monotonic_us;
        let schedule = Arc::new(IdleCursorSchedule::default());
        let (fired_tx, fired_rx) = std::sync::mpsc::channel::<u64>();
        let worker = Arc::clone(&schedule);
        let thread = std::thread::spawn(move || {
            worker.run(now, || {
                let _ = fired_tx.send(now());
            });
            worker.mark_exited();
        });

        // Nothing armed: the worker waits and fires nothing.
        assert!(fired_rx.recv_timeout(Duration::from_millis(40)).is_err());

        // The pointer keeps moving: every move pushes the deadline out.
        let mut last_deadline = 0;
        for _ in 0..5 {
            last_deadline = now() + 100_000;
            schedule.arm(last_deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        // The pointer rests. The reconciliation for the last deadline comes, and not before
        // that deadline. (A scheduler stall longer than the window can let an earlier
        // deadline fire first. That one is skipped here.)
        let fired_at = loop {
            let fired_at = fired_rx
                .recv_timeout(WAIT)
                .expect("the worker fires after the pointer rests");
            if fired_at >= last_deadline {
                break fired_at;
            }
        };
        assert!(fired_at >= last_deadline);
        assert!(
            fired_rx.recv_timeout(Duration::from_millis(120)).is_err(),
            "one rest fires one reconciliation"
        );

        // A second rest wakes the idle worker again.
        schedule.arm(now() + 1_000);
        fired_rx
            .recv_timeout(WAIT)
            .expect("an idle worker is woken");

        // Stop ends the thread even with a far deadline armed.
        schedule.arm(now() + 3_600_000_000);
        schedule.stop();
        assert!(schedule.wait_exited(WAIT), "the worker thread must exit");
        thread.join().expect("idle cursor worker");
        assert!(schedule.is_stopped());
        assert_eq!(schedule.deadline_us(), 0);
    }

    fn test_session(name: &'static str) -> SessionHandle {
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

    #[test]
    fn local_pointer_arms_the_idle_cursor_deadline_of_the_harness_session() {
        let schedule = Arc::new(IdleCursorSchedule::default());
        let session =
            test_session("idle-cursor-arm-test").with_harness_idle_cursor(Arc::clone(&schedule));
        let mut s = ViewerState {
            session: Some(session.clone()),
            ..ViewerState::scene_viewer_live()
        };
        assert_eq!(schedule.deadline_us(), 0);

        let t0 = 3_000_000;
        s.apply_local_pointer(0.30, 0.30, t0);
        assert_eq!(schedule.deadline_us(), t0 + LOCAL_CURSOR_AUTHORITY_US);
        // The pointer keeps moving: the deadline moves with it.
        s.apply_local_pointer(0.32, 0.31, t0 + 60_000);
        assert_eq!(
            schedule.deadline_us(),
            t0 + 60_000 + LOCAL_CURSOR_AUTHORITY_US
        );

        // Exit teardown stops the schedule and drops what was armed.
        let _ = session.teardown();
        assert!(schedule.is_stopped());
        assert_eq!(schedule.deadline_us(), 0);
    }

    #[test]
    fn manual_reconnect_asks_the_signalling_owner_and_keeps_nothing_to_replay() {
        const WAIT: Duration = Duration::from_secs(5);
        let session = test_session("manual-reconnect-owner-test");
        assert!(matches!(
            session.reconnect_route(),
            ReconnectRoute::Standalone
        ));
        let (asked_tx, asked_rx) = std::sync::mpsc::channel::<ReconnectRequest>();
        let asked_tx = Mutex::new(asked_tx);
        session.set_reconnect_handler(Arc::new(
            move |request: &ReconnectRequest| -> Result<(), String> {
                let _ = lock_or_recover(&asked_tx).send(request.clone());
                Err("the host refused a new screen session".into())
            },
        ));
        assert!(matches!(
            session.reconnect_route(),
            ReconnectRoute::Owner(_)
        ));

        let peer: SocketAddr = "192.168.0.65:24940".parse().expect("addr");
        let mut s = ViewerState {
            session: Some(session.clone()),
            ..ViewerState::scene_viewer_live()
        };
        s.note_disconnected(
            "QUIC transport idle timeout".into(),
            Some("maybe".into()),
            Some(peer),
        );
        s.notice = Some("Screen session with maybe disconnected".into());
        assert_eq!(s.status, ConnectionStatus::Disconnected);

        // The click marks the request in flight and clears the stale banner.
        s.request_manual_reconnect();
        assert_eq!(s.status, ConnectionStatus::Reconnecting);
        assert!(s.reconnect.in_flight);
        assert!(s.notice.is_none());
        assert!(s.shows_disconnect_card(), "Dismiss stays reachable");
        // A second click while it is in flight sends nothing.
        s.request_manual_reconnect();

        // The owner is asked once, off this thread, and is told only which session was lost.
        // This destructuring names every field: a grant or a binding token added to the
        // request would stop it compiling.
        let request = asked_rx.recv_timeout(WAIT).expect("the owner is asked");
        let ReconnectRequest {
            request_seq,
            peer_label,
            peer_addr,
            reason,
        } = request;
        assert_eq!(request_seq, s.reconnect.request_seq());
        assert_eq!(peer_label.as_deref(), Some("maybe"));
        assert_eq!(peer_addr, Some(peer));
        assert_eq!(reason.as_deref(), Some("QUIC transport idle timeout"));
        assert!(
            asked_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "one request while one is in flight"
        );
        // Asking is all that happened: no viewer was attached from anything this app kept.
        assert!(session.active_pinned_viewer().is_none());
        assert!(s.seat_viewer.is_none());

        // The owner failed. The viewer says so and offers another try. It never shows Live.
        assert!(s.finish_manual_reconnect(
            request_seq,
            ReconnectOutcome::Refused(
                "Reconnect failed: the host refused a new screen session".into()
            ),
        ));
        assert_eq!(s.status, ConnectionStatus::Disconnected);
        assert!(!s.reconnect.in_flight && s.reconnect.can_manual_reconnect);
        assert_eq!(
            s.reconnect.reason.as_deref(),
            Some("Reconnect failed: the host refused a new screen session")
        );
        assert_eq!(s.reconnect.last_peer_label.as_deref(), Some("maybe"));
        assert!(!s.video_peer_connected);

        // The same result again changes nothing.
        assert!(!s.finish_manual_reconnect(request_seq, ReconnectOutcome::Started));
        assert_eq!(s.status, ConnectionStatus::Disconnected);
    }

    /// A lost session with manual reconnect `seq` in flight.
    fn reconnect_in_flight(seq: u64) -> ViewerState {
        let mut s = ViewerState::scene_viewer_live();
        s.note_disconnected("peer went away".into(), Some("maybe".into()), None);
        s.status = ConnectionStatus::Reconnecting;
        s.reconnect.in_flight = true;
        s.reconnect.request_seq = seq;
        s
    }

    #[test]
    fn manual_reconnect_results_apply_only_to_the_request_in_flight() {
        // A start hands over to the new session. It reports its own progress: the result
        // itself never shows Live.
        let mut s = reconnect_in_flight(4);
        assert!(s.finish_manual_reconnect(4, ReconnectOutcome::Started));
        assert_eq!(s.status, ConnectionStatus::Waiting);
        assert!(!s.reconnect.in_flight);
        assert!(!s.shows_disconnect_card());

        // The result of another request is dropped.
        let mut s = reconnect_in_flight(4);
        assert!(!s.finish_manual_reconnect(3, ReconnectOutcome::Refused("old".into())));
        assert!(s.reconnect.in_flight);
        assert_eq!(s.status, ConnectionStatus::Reconnecting);

        // A stream that connected in the meantime is never put back to Disconnected.
        let mut s = reconnect_in_flight(4);
        s.status = ConnectionStatus::Live;
        s.video_peer_connected = true;
        s.note_connected();
        assert!(!s.finish_manual_reconnect(4, ReconnectOutcome::Refused("late".into())));
        assert_eq!(s.status, ConnectionStatus::Live);
        assert_eq!(s.reconnect.reason, None);

        // A viewer start resets the stream state while the request is in flight. The request
        // stays in flight, and its failure is still reported.
        let mut s = reconnect_in_flight(4);
        s.reset_viewer();
        assert_eq!(s.status, ConnectionStatus::Waiting);
        assert!(s.reconnect.in_flight);
        assert_eq!(s.reconnect.last_peer_label.as_deref(), Some("maybe"));
        assert!(s.finish_manual_reconnect(
            4,
            ReconnectOutcome::Refused("Reconnect failed: commit refused".into())
        ));
        assert_eq!(s.status, ConnectionStatus::Disconnected);
        assert_eq!(
            s.reconnect.reason.as_deref(),
            Some("Reconnect failed: commit refused")
        );

        // With no request in flight a viewer start forgets the lost session.
        let mut s = ViewerState::scene_viewer_live();
        s.note_disconnected("peer went away".into(), Some("maybe".into()), None);
        s.reset_viewer();
        assert_eq!(s.status, ConnectionStatus::Waiting);
        assert_eq!(s.reconnect.reason, None);
        assert_eq!(s.reconnect.last_peer_label, None);
        assert!(!s.reconnect.can_manual_reconnect);
    }

    #[test]
    fn manual_reconnect_in_fixture_mode_refuses_and_never_fakes_a_connection() {
        let mut s = ViewerState::scene_viewer_live();
        s.note_disconnected("peer went away".into(), Some("maybe".into()), None);
        s.notice = Some("stale banner".into());
        s.request_manual_reconnect();
        assert_eq!(s.status, ConnectionStatus::Disconnected);
        assert!(!s.reconnect.in_flight);
        assert!(s.notice.is_none());
        assert!(!s.video_peer_connected);
        assert!(
            s.reconnect
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("fixture mode")),
            "{:?}",
            s.reconnect.reason
        );

        // With no card to act on, the button's handler does nothing.
        let mut live = ViewerState::scene_viewer_live();
        live.request_manual_reconnect();
        assert_eq!(live.status, ConnectionStatus::Live);
        assert!(!live.reconnect.in_flight);
    }

    #[test]
    fn explicit_stop_and_dismiss_clear_the_reconnect_state() {
        let assert_cleared = |s: &ViewerState, what: &str| {
            assert_eq!(s.status, ConnectionStatus::Waiting, "{what}");
            assert!(!s.shows_disconnect_card(), "{what}");
            let r = &s.reconnect;
            assert!(!r.in_flight && !r.can_manual_reconnect, "{what}");
            assert_eq!(r.reason, None, "{what}");
            assert_eq!(r.last_peer_label, None, "{what}");
            assert_eq!(r.last_peer_addr, None, "{what}");
            assert_eq!((r.attempt, r.max_attempts, r.next_retry_ms), (0, 0, None));
        };
        let lost = || {
            let mut s = ViewerState::scene_viewer_live();
            s.note_disconnected(
                "QUIC transport idle timeout".into(),
                Some("maybe".into()),
                "192.168.0.65:24940".parse().ok(),
            );
            s.notice = Some("Screen session with maybe disconnected".into());
            assert!(s.shows_disconnect_card());
            s
        };

        let mut s = lost();
        s.stop_seat_screen_session();
        assert_cleared(&s, "Stop Screen Share");

        let mut s = lost();
        s.stop_seat_session();
        assert_cleared(&s, "Stop Session");

        let mut s = lost();
        s.dismiss_disconnect();
        assert_cleared(&s, "Dismiss");
        assert!(
            s.notice.is_none(),
            "Dismiss also clears the disconnect banner"
        );
        // What the dismissed session still delivers is ignored, until a new one begins.
        assert!(s.reconnect.is_dismissed());
        s.note_viewer_started();
        assert!(!s.reconnect.is_dismissed());

        // Stopping or dismissing while a reconnect is in flight: its result is dropped when
        // it comes back, so no failure card follows a stop the user asked for.
        for stop in [
            ViewerState::stop_seat_screen_session as fn(&mut ViewerState),
            ViewerState::stop_seat_session,
            ViewerState::dismiss_disconnect,
        ] {
            let mut s = reconnect_in_flight(9);
            stop(&mut s);
            assert_cleared(&s, "in flight");
            assert!(!s.finish_manual_reconnect(
                9,
                ReconnectOutcome::Refused("Reconnect failed: too late".into())
            ));
            assert_cleared(&s, "late result");
        }

        // A stop with nothing lost leaves a live stream alone, and its later disconnect is
        // reported.
        let mut live = ViewerState::scene_viewer_live();
        live.clear_reconnect();
        assert_eq!(live.status, ConnectionStatus::Live);
        assert!(!live.reconnect.is_dismissed());
    }

    #[test]
    fn reconnect_attach_window_admits_only_the_request_in_flight() {
        let session = test_session("reconnect-window-test");
        let generation = || session.viewer_generation.load(Ordering::Acquire);
        let refused = |request_seq: u64| {
            let before = generation();
            let err = session
                .detach_viewer_for_reconnect(request_seq)
                .expect_err("a request that is not in flight detaches nothing");
            assert_eq!(err, OBSOLETE_RECONNECT_REASON);
            assert_eq!(generation(), before, "a refused request moves nothing");
        };

        // No request is with the signalling owner.
        refused(1);

        // Request 4 is. Another request is not admitted in its place.
        let _window = session.open_reconnect_window(4);
        refused(3);
        // Dismiss, a stop or a connected stream revokes it.
        session.revoke_reconnect();
        refused(4);

        // A viewer that starts in any other way overtakes the request.
        let _window = session.open_reconnect_window(5);
        let _ = session.detach_viewer();
        refused(5);

        // The owner returned: what it presents afterwards is refused.
        let window = session.open_reconnect_window(6);
        window.close();
        refused(6);

        // The window of an earlier request does not close a later one.
        let earlier = session.open_reconnect_window(7);
        let _later = session.open_reconnect_window(8);
        earlier.close();
        refused(7);
        let before = generation();
        let admitted = session
            .detach_viewer_for_reconnect(8)
            .expect("the request in flight is admitted");
        assert_eq!(admitted, before + 1);
        assert_eq!(generation(), admitted);

        // Through the viewer state: Dismiss, a stop and a connected stream each revoke the
        // request that is in flight.
        type StateAction = fn(&mut ViewerState);
        let ends: [(&str, StateAction); 3] = [
            ("Dismiss", ViewerState::dismiss_disconnect),
            ("Stop Screen Share", ViewerState::stop_seat_screen_session),
            ("a connected stream", ViewerState::note_connected),
        ];
        for (what, end) in ends {
            let mut s = reconnect_in_flight(20);
            s.session = Some(session.clone());
            let _window = session.open_reconnect_window(20);
            end(&mut s);
            assert!(!s.reconnect.in_flight, "{what}");
            let err = session
                .detach_viewer_for_reconnect(20)
                .expect_err("the request was revoked");
            assert_eq!(err, OBSOLETE_RECONNECT_REASON, "{what}");
        }
        let _ = session.teardown();
    }

    #[test]
    fn manual_reconnect_command_carries_no_host_target() {
        // Outgoing sharing to another machine is configured. The reconnect of the incoming
        // session is told nothing about it.
        let session = test_session("manual-reconnect-no-host-target-test");
        let mut s = ViewerState {
            session: Some(session.clone()),
            host_target: Some("10.0.0.9:24940".into()),
            host_streaming: true,
            ..ViewerState::scene_viewer_live()
        };
        s.note_disconnected(
            "QUIC transport idle timeout".into(),
            Some("maybe".into()),
            "192.168.0.65:51820".parse().ok(),
        );
        s.request_manual_reconnect();
        assert!(s.reconnect.in_flight);
        assert!(
            session.dispatch_notes().is_empty(),
            "a reconnect starts no outgoing sharing: {:?}",
            session.dispatch_notes()
        );
        assert_eq!(s.host_target.as_deref(), Some("10.0.0.9:24940"));
        assert!(s.host_streaming);
        let _ = session.teardown();
    }

    #[test]
    fn quality_preset_cycles_and_records_session_state() {
        let session = test_session("quality-preset-cycle-test");
        let mut s = ViewerState {
            session: Some(session.clone()),
            ..ViewerState::scene_viewer_live()
        };
        assert_eq!(s.quality_preset(), QualityPreset::Auto);
        assert_eq!(
            QualityPreset::from_u8(session.quality_preset.load(Ordering::Acquire)),
            QualityPreset::Auto
        );

        s.cycle_quality_preset();
        assert_eq!(s.quality_preset(), QualityPreset::CrispText);
        assert_eq!(
            QualityPreset::from_u8(session.quality_preset.load(Ordering::Acquire)),
            QualityPreset::CrispText
        );

        s.cycle_quality_preset();
        assert_eq!(s.quality_preset(), QualityPreset::LowLatencyMotion);
        assert_eq!(
            QualityPreset::from_u8(session.quality_preset.load(Ordering::Acquire)),
            QualityPreset::LowLatencyMotion
        );

        s.cycle_quality_preset();
        assert_eq!(s.quality_preset(), QualityPreset::Auto);
        assert_eq!(
            QualityPreset::from_u8(session.quality_preset.load(Ordering::Acquire)),
            QualityPreset::Auto
        );

        assert_eq!(
            session.dispatch_notes(),
            [
                DispatchNote::SetQualityPreset(QualityPreset::CrispText),
                DispatchNote::SetQualityPreset(QualityPreset::LowLatencyMotion),
                DispatchNote::SetQualityPreset(QualityPreset::Auto),
            ]
        );
        let _ = session.teardown();
    }

    #[test]
    fn nothing_is_forwarded_while_reconnecting_or_disconnected() {
        for status in [
            ConnectionStatus::Reconnecting,
            ConnectionStatus::Disconnected,
        ] {
            assert!(status.blocks_input() && !status.has_stream());
            let mut s = ViewerState::scene_viewer_live();
            assert!(s.input_gate_open());
            s.status = status;
            assert!(!s.input_gate_open(), "{status:?}");
            assert!(!s.forward_key(0x04, true), "{status:?}");
            assert!(!s.forward_button(true), "{status:?}");
            s.send_input_kind(InputKind::MouseAbs, 0, 100, 100);
            s.send_input_kind(InputKind::ScrollDiscrete, 0, 0, 120);
            assert!(s.wire_log.is_empty(), "{status:?}: {:?}", s.wire_log);
            assert!(!s.remote_held.any(), "{status:?}");
            assert_eq!(s.live_input_events_sent(), 1_240, "{status:?}");

            // The safety release is never gated.
            s.release_all_remote();
            assert_eq!(s.wire_log, [WireInput::ReleaseAll], "{status:?}");
        }
        for status in [
            ConnectionStatus::Live,
            ConnectionStatus::IdleSkipping,
            ConnectionStatus::Degraded,
        ] {
            assert!(!status.blocks_input() && status.has_stream());
        }
        assert_eq!(ConnectionStatus::Reconnecting.label(), "Reconnecting");
        assert_eq!(ConnectionStatus::Disconnected.label(), "Disconnected");
    }

    #[test]
    fn second_stop_while_waiting_preserves_dismissed_flag_against_late_disconnect() {
        let mut s = ViewerState::scene_viewer_live();
        s.note_disconnected("recovery failed".into(), Some("Studio Mac".into()), None);
        assert_eq!(s.status, ConnectionStatus::Disconnected);

        // First stop/dismiss sets dismissed = true and transitions to Waiting.
        s.clear_reconnect();
        assert_eq!(s.status, ConnectionStatus::Waiting);
        assert!(s.reconnect.is_dismissed());

        // Second stop while already Waiting must preserve dismissed = true so a late
        // disconnect from the retiring session still cannot resurrect the card.
        s.clear_reconnect();
        assert_eq!(s.status, ConnectionStatus::Waiting);
        assert!(s.reconnect.is_dismissed());
    }

    #[test]
    fn early_peer_connected_from_starting_reconnect_viewer_does_not_revoke_its_own_window() {
        let session = test_session("early-peer-connect-reconnect-window");

        let window = session.open_reconnect_window(7);
        let starting_gen = session
            .detach_viewer_for_reconnect(7)
            .expect("open reconnect window admits detach");

        // An early on_peer_connected from `starting_gen` itself must NOT revoke request 7.
        session.revoke_reconnect_unless_generation(Some(starting_gen));
        assert_eq!(
            lock_or_recover(&session.viewer_lifecycle).reconnect_request,
            Some(7)
        );

        // A peer connect from a DIFFERENT generation DOES revoke request 7.
        session.revoke_reconnect_unless_generation(Some(starting_gen.wrapping_add(1)));
        assert_eq!(
            lock_or_recover(&session.viewer_lifecycle).reconnect_request,
            None
        );

        window.close();
        let _ = session.teardown();
    }

    #[test]
    fn self_loopback_share_target_is_rejected_up_front() {
        let mut s = ViewerState {
            listen_addr: Some("127.0.0.1:24940".into()),
            peer_addr_input: TextEdit::new("127.0.0.1:24940"),
            ..ViewerState::default()
        };
        s.start_sharing_from_input();
        assert!(!s.host_streaming);
        assert!(
            s.notice
                .as_deref()
                .is_some_and(|n| n.contains("own listen address"))
        );

        // Wildcard listener port also blocks loopback share to the same port.
        s.listen_addr = Some("0.0.0.0:24940".into());
        s.notice = None;
        s.start_sharing_from_input();
        assert!(!s.host_streaming);
        assert!(s.notice.is_some());

        // A different port is permitted.
        s.peer_addr_input = TextEdit::new("127.0.0.1:24941");
        s.start_sharing_from_input();
        assert!(s.host_streaming);
    }

    #[test]
    fn virtual_display_toggle_never_flips_state_in_live_production_seat_mode() {
        let session = test_session("vd-prod-seat-mode");
        let mut s = ViewerState {
            session: Some(session.clone()),
            ..ViewerState::default()
        };
        s.topology.virtual_display_active = false;
        s.toggle_virtual_display();
        assert!(!s.topology.virtual_display_active);
        assert!(
            s.notice
                .as_deref()
                .is_some_and(|n| n.contains("production seat mode"))
        );
        let _ = session.teardown();
    }

    #[test]
    fn linux_permission_probe_refines_headless_x11_accessibility_honestly() {
        let report = fixture_permission_report(
            PermissionStatus::Granted,
            PermissionStatus::Granted,
            PermissionStatus::NotApplicable,
        );
        let headless = refine_linux_accessibility_status(report.clone(), false, false);
        assert!(headless.is_missing(PermissionKind::Accessibility));
        assert!(
            !refine_linux_accessibility_status(report.clone(), true, false)
                .is_missing(PermissionKind::Accessibility)
        );
        assert!(
            !refine_linux_accessibility_status(report, false, true)
                .is_missing(PermissionKind::Accessibility)
        );
    }

    #[test]
    fn live_topology_starts_empty_without_fixture_dimensions() {
        let live = TopologyState::live();
        assert!(live.local_topology.displays.is_empty());
        assert!(live.remote_topology.displays.is_empty());
        assert_eq!(live.local_name, "Local seat");
        assert_eq!(live.remote_name, "No remote peer");
    }

    #[test]
    fn clean_error_text_strips_os_error_suffix_only() {
        assert_eq!(
            clean_error_text("No such file or directory (os error 2)"),
            "No such file or directory"
        );
        assert_eq!(
            clean_error_text("Connection refused (os error 111)"),
            "Connection refused"
        );
        assert_eq!(
            clean_error_text("Plain error message"),
            "Plain error message"
        );
    }

    #[test]
    fn pending_file_drops_cleared_and_generation_bumped_on_viewer_lifecycle_transitions() {
        type LifecycleAction = fn(&mut ViewerState);
        let transitions: [(&str, LifecycleAction); 5] = [
            ("reset_viewer", ViewerState::reset_viewer),
            ("note_viewer_started", ViewerState::note_viewer_started),
            ("note_disconnected", |s| {
                s.note_disconnected("peer reset".into(), Some("Studio Mac".into()), None);
            }),
            (
                "stop_seat_screen_session",
                ViewerState::stop_seat_screen_session,
            ),
            ("teardown_for_exit", |s| {
                let _ = s.teardown_for_exit();
            }),
        ];

        for (label, action) in transitions {
            let mut s = ViewerState::scene_viewer_live();
            let before_gen = s.viewer_generation;
            s.set_file_drop_sink(Arc::new(|_| Ok(())));
            let file = PathBuf::from("/tmp/pending.txt");
            let pt = Some((s.viewport_size[0] * 0.5, s.viewport_size[1] * 0.5));
            let decision = s.submit_file_drop(std::slice::from_ref(&file), pt);
            assert!(
                matches!(decision, FileDropDecision::Allowed { .. }),
                "{label}: expected Allowed decision"
            );
            assert!(s.file_drop.queued().is_empty(), "{label}");
            s.file_drop.queue.push(PendingFileDrop {
                viewer_generation: before_gen,
                paths: vec![file],
                x_norm: 32768,
                y_norm: 32768,
            });
            s.file_drop.hover = Some(FileDropHover {
                decision,
                file_count: 1,
            });

            action(&mut s);

            assert!(
                s.viewer_generation > before_gen,
                "{label}: expected viewer_generation to advance from {before_gen}, got {}",
                s.viewer_generation
            );
            assert!(
                s.file_drop.queued().is_empty(),
                "{label}: pending drops must be cleared"
            );
            assert!(s.file_drop.hover.is_none(), "{label}: hover must clear");
            assert!(
                s.file_drop.last_decision.is_none(),
                "{label}: last_decision must clear"
            );
            assert!(!s.file_drop.has_sink(), "{label}: sink must clear");
        }
    }

    #[test]
    fn stale_pending_file_drop_is_never_drained_or_dispatched_to_newer_session() {
        let mut s = ViewerState::scene_viewer_live();
        let gen0 = s.viewer_generation;
        let stale_files = vec![PathBuf::from("/tmp/old-session.pdf")];
        let stale_drop = PendingFileDrop {
            viewer_generation: gen0,
            paths: stale_files,
            x_norm: 32768,
            y_norm: 32768,
        };
        assert_eq!(stale_drop.viewer_generation, gen0);

        s.note_viewer_started();
        let gen1 = s.viewer_generation;
        assert!(gen1 > gen0);
        assert!(s.file_drop.queued().is_empty());

        let fresh_drop = PendingFileDrop {
            viewer_generation: gen1,
            paths: vec![PathBuf::from("/tmp/new-session.pdf")],
            x_norm: 1000,
            y_norm: 2000,
        };
        s.file_drop.queue.push(stale_drop.clone());
        s.file_drop.queue.push(fresh_drop.clone());

        let drained = s.take_pending_file_drops();
        assert_eq!(drained, vec![fresh_drop.clone()]);
        assert!(s.file_drop.queued().is_empty());

        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        s.set_file_drop_sink(Arc::new(move |drop| {
            log.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(drop.clone());
            Ok(())
        }));

        assert_eq!(s.dispatch_pending_file_drop(&stale_drop), None);
        assert_eq!(s.dispatch_pending_file_drop(&fresh_drop), Some(Ok(())));
        let sent = received.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.as_slice(), &[fresh_drop]);
    }

    #[test]
    fn stale_sink_from_prior_generation_is_cleared_and_not_invoked() {
        let mut s = ViewerState::scene_viewer_live();
        let called = Arc::new(AtomicBool::new(false));
        let called_flag = Arc::clone(&called);
        s.set_file_drop_sink(Arc::new(move |_| {
            called_flag.store(true, Ordering::Release);
            Ok(())
        }));

        // Simulate a generation advance where a stale sink remained attached.
        s.viewer_generation = s.viewer_generation.wrapping_add(1);
        let pt = Some((s.viewport_size[0] * 0.5, s.viewport_size[1] * 0.5));
        let decision = s.submit_file_drop(&[PathBuf::from("/tmp/fresh.txt")], pt);
        assert_eq!(decision, FileDropDecision::Blocked(FILE_DROP_BLOCK_NO_SINK));
        assert!(!called.load(Ordering::Acquire));
        assert!(!s.file_drop.has_sink());
        assert!(s.file_drop.queued().is_empty());
        assert!(matches!(
            s.file_drop.last_status,
            Some(FileDropStatus::Unsupported { ref message })
                if message == FILE_DROP_BLOCK_NO_SINK
        ));
        assert!(
            s.notice
                .as_deref()
                .is_some_and(|n| n.contains(FILE_DROP_BLOCK_NO_SINK) && !n.contains("Queued"))
        );
    }

    #[test]
    fn file_drop_without_sink_fails_closed_without_queueing() {
        let mut s = ViewerState::scene_viewer_live();
        assert!(!s.file_drop.has_sink());
        let files = vec![PathBuf::from("/tmp/orphan.txt")];
        let pt = Some((s.viewport_size[0] * 0.5, s.viewport_size[1] * 0.5));

        assert_eq!(
            s.evaluate_file_drop(&files, pt),
            FileDropDecision::Blocked(FILE_DROP_BLOCK_NO_SINK)
        );
        assert!(s.update_file_drop_hover(&files, pt));
        assert_eq!(
            s.file_drop.hover.map(|h| h.decision),
            Some(FileDropDecision::Blocked(FILE_DROP_BLOCK_NO_SINK))
        );

        let decision = s.submit_file_drop(&files, pt);
        assert_eq!(decision, FileDropDecision::Blocked(FILE_DROP_BLOCK_NO_SINK));
        assert!(s.file_drop.hover.is_none());
        assert!(s.file_drop.queued().is_empty());
        assert_eq!(
            s.file_drop.last_decision,
            Some(FileDropDecision::Blocked(FILE_DROP_BLOCK_NO_SINK))
        );
        assert_eq!(
            s.file_drop.last_status,
            Some(FileDropStatus::Unsupported {
                message: FILE_DROP_BLOCK_NO_SINK.to_owned(),
            })
        );
        assert!(
            s.notice
                .as_deref()
                .is_some_and(|n| n.contains(FILE_DROP_BLOCK_NO_SINK) && !n.contains("Queued")),
            "unexpected notice: {:?}",
            s.notice
        );
    }

    #[test]
    fn file_drop_status_reports_delivery_lazy_lifecycle_errors_and_ignores_stale_outcomes() {
        let mut s = ViewerState::scene_viewer_live();
        let peer = s.file_drop_peer_label().to_owned();
        let drop_gen = s.viewer_generation;

        assert!(s.apply_file_drop_status(
            drop_gen,
            FileDropStatus::EagerCompleted {
                transfer_id: 1,
                total_entries: 1,
                total_bytes: 2048,
            },
        ));
        assert_eq!(
            s.notice.as_deref(),
            Some(format!("Sent 1 file (2.0 KB) to {peer}").as_str())
        );
        assert_eq!(s.file_drop.active_lazy_mounts, 0);

        assert!(s.apply_file_drop_status(
            drop_gen,
            FileDropStatus::LazyMountActive {
                transfer_id: 2,
                total_entries: 3,
                total_bytes: 512,
                mount_confirmed: false,
                mount_label: None,
            },
        ));
        assert_eq!(
            s.notice.as_deref(),
            Some(format!("Sharing 3 files (512 B) on demand with {peer}").as_str())
        );
        assert_eq!(s.file_drop.active_lazy_mounts, 1);
        assert!(s.file_drop.confirmed_lazy_mount_ids.is_empty());

        assert!(s.apply_file_drop_status(
            drop_gen,
            FileDropStatus::LazyMountClosed {
                transfer_id: 2,
                closure: LazyOfferClosure::HostClosed,
            },
        ));
        assert_eq!(
            s.notice.as_deref(),
            Some(format!("Stopped sharing on demand with {peer}").as_str())
        );
        assert!(
            !s.notice.as_deref().unwrap_or_default().starts_with("Sent ")
                && !s
                    .notice
                    .as_deref()
                    .unwrap_or_default()
                    .contains("Transferred"),
            "on-demand share closure must not be reported as transfer success"
        );
        assert_eq!(s.file_drop.active_lazy_mounts, 0);
        assert!(s.file_drop.confirmed_lazy_mount_ids.is_empty());

        assert!(s.apply_file_drop_status(
            drop_gen,
            FileDropStatus::LazyMountActive {
                transfer_id: 3,
                total_entries: 2,
                total_bytes: 1024,
                mount_confirmed: true,
                mount_label: Some("Plugged-In Share".into()),
            },
        ));
        assert_eq!(
            s.notice.as_deref(),
            Some(format!("Mounted 2 files (1.0 KB) on {peer}").as_str())
        );
        assert_eq!(s.file_drop.active_lazy_mounts, 1);
        assert_eq!(s.file_drop.confirmed_lazy_mount_ids.len(), 1);

        assert!(s.apply_file_drop_status(
            drop_gen,
            FileDropStatus::LazyMountActive {
                transfer_id: 4,
                total_entries: 1,
                total_bytes: 256,
                mount_confirmed: true,
                mount_label: Some("Project Assets".into()),
            },
        ));
        assert_eq!(
            s.notice.as_deref(),
            Some(format!("Mounted 1 file (256 B) on {peer} (Project Assets)").as_str())
        );
        assert_eq!(s.file_drop.active_lazy_mounts, 2);
        assert_eq!(s.file_drop.confirmed_lazy_mount_ids.len(), 2);

        assert!(s.apply_file_drop_status(
            drop_gen,
            FileDropStatus::LazyMountClosed {
                transfer_id: 3,
                closure: LazyOfferClosure::HostClosed,
            },
        ));
        assert_eq!(s.file_drop.active_lazy_mounts, 1);
        assert_eq!(s.file_drop.confirmed_lazy_mount_ids.len(), 1);
        assert!(s.file_drop.confirmed_lazy_mount_ids.contains(&4));

        assert!(s.apply_file_drop_status(
            drop_gen,
            FileDropStatus::LazyMountClosed {
                transfer_id: 4,
                closure: LazyOfferClosure::Revoked,
            },
        ));
        assert_eq!(s.notice.as_deref(), Some("On-demand share revoked"));
        assert_eq!(s.file_drop.active_lazy_mounts, 0);
        assert!(s.file_drop.confirmed_lazy_mount_ids.is_empty());

        assert!(s.apply_file_drop_status(
            drop_gen,
            FileDropStatus::Rejected {
                reason: "view-only session".into(),
            },
        ));
        assert_eq!(
            s.notice.as_deref(),
            Some("File drop rejected: view-only session")
        );

        assert!(s.apply_file_drop_status(
            drop_gen,
            FileDropStatus::Unsupported {
                message: "peer does not support PIFS file transfers".into(),
            },
        ));
        assert_eq!(
            s.notice.as_deref(),
            Some("File drop unsupported: peer does not support PIFS file transfers")
        );

        assert!(s.apply_file_drop_status(
            drop_gen,
            FileDropStatus::Failed {
                error: "stream reset".into(),
            },
        ));
        assert_eq!(s.notice.as_deref(), Some("File drop failed: stream reset"));

        // Advance generation and ensure stale outcome is ignored.
        s.reset_viewer();
        s.notice = Some("Fresh session".into());
        assert!(!s.apply_file_drop_status(
            drop_gen,
            FileDropStatus::EagerCompleted {
                transfer_id: 99,
                total_entries: 1,
                total_bytes: 100,
            },
        ));
        assert_eq!(s.notice.as_deref(), Some("Fresh session"));
        assert!(s.file_drop.last_status.is_none());
    }

    #[test]
    fn incoming_pifs_event_updates_notice_and_ignores_stale_generation() {
        use plugged_in_session::StagedFile;

        let mut s = ViewerState::scene_viewer_live();
        let peer = s.file_drop_peer_label().to_owned();
        let viewer_gen = s.viewer_generation;

        assert!(s.apply_incoming_pifs_event(
            viewer_gen,
            IncomingPifsEvent::EagerReceived {
                transfer_id: 1,
                files: vec![
                    StagedFile {
                        handle: 1,
                        name: "a.txt".into(),
                        rel_path: "a.txt".into(),
                        staged_path: PathBuf::from("/tmp/a.txt"),
                        size_bytes: 1024,
                        is_dir: false,
                        mtime_unix_s: 0,
                    },
                    StagedFile {
                        handle: 2,
                        name: "b.txt".into(),
                        rel_path: "b.txt".into(),
                        staged_path: PathBuf::from("/tmp/b.txt"),
                        size_bytes: 2048,
                        is_dir: false,
                        mtime_unix_s: 0,
                    },
                ],
                total_bytes: 3072,
            },
        ));
        assert_eq!(
            s.notice.as_deref(),
            Some(format!("Received 2 files (3.0 KB) from {peer}").as_str())
        );

        assert!(s.apply_incoming_pifs_event(
            viewer_gen,
            IncomingPifsEvent::LazyMounted {
                transfer_id: 2,
                mount_dir: PathBuf::from("/tmp/mount"),
                mount_label: "Host Clips".into(),
            },
        ));
        assert_eq!(
            s.notice.as_deref(),
            Some(format!("Mounted remote share (Host Clips) from {peer}").as_str())
        );

        assert!(s.apply_incoming_pifs_event(
            viewer_gen,
            IncomingPifsEvent::LazyUnmounted { transfer_id: 2 },
        ));
        assert_eq!(s.notice.as_deref(), Some("Remote share closed"));

        assert!(s.apply_incoming_pifs_event(
            viewer_gen,
            IncomingPifsEvent::Failed {
                transfer_id: 3,
                error: "quota exceeded".into(),
            },
        ));
        assert_eq!(
            s.notice.as_deref(),
            Some("Incoming file drop failed: quota exceeded")
        );

        // Stale viewer_generation must be ignored without altering the notice.
        s.reset_viewer();
        s.notice = Some("Fresh viewer".into());
        assert!(!s.apply_incoming_pifs_event(
            viewer_gen,
            IncomingPifsEvent::LazyUnmounted { transfer_id: 2 },
        ));
        assert_eq!(s.notice.as_deref(), Some("Fresh viewer"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_pifs_file_drop_sink_transfers_exact_bytes_and_reports_completion() {
        use plugged_in_platform::{BufferProfile, TrafficClass};
        use plugged_in_protocol::{PifsCapabilities, RelayFallbackPolicy, TransferMode};
        use plugged_in_session::{
            BindLegRole, HostPifsManager, HostPifsManagerConfig, PinnedHostStats,
            PinnedViewerConfig, RelayClampGovernor, dial_pinned_leg,
            generate_session_binding_token, run_host_pifs_acceptor, spawn_pinned_viewer,
        };
        use plugged_in_transport::{PathKind, QuicPeer, SessionRole};
        use std::net::Ipv4Addr;

        #[derive(Debug)]
        struct NoopHost;
        impl ScreenShareHost for NoopHost {
            fn on_video_frame(
                &self,
                _frame: &plugged_in_media::VideoFrame,
                _is_warmup: bool,
            ) -> plugged_in_session::FramePresentation {
                plugged_in_session::FramePresentation::default()
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let src_dir = temp.path().join("src");
        let stage_dir = temp.path().join("stage");
        let mount_dir = temp.path().join("mount");
        std::fs::create_dir_all(&src_dir).expect("create src");
        std::fs::create_dir_all(&stage_dir).expect("create stage");
        std::fs::create_dir_all(&mount_dir).expect("create mount");
        let payload: Vec<u8> = (0..4096).map(|i| ((i * 31 + 7) % 251) as u8).collect();
        let file_name = "drop-payload.bin";
        let src_file = src_dir.join(file_name);
        std::fs::write(&src_file, &payload).expect("write source file");

        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (transport, advert) = PinnedViewerTransport::bind_for_direction(
            loopback,
            ScreenDialDirection::HostDialsViewer,
        )
        .expect("bind viewer transport");
        let host_ctrl = QuicPeer::bind_client_only(
            SocketAddr::new(loopback, 0),
            TrafficClass::InteractiveVoice,
            BufferProfile::Input,
        )
        .expect("bind host ctrl");
        let host_media = QuicPeer::bind_client_only(
            SocketAddr::new(loopback, 0),
            TrafficClass::InteractiveVideo,
            BufferProfile::Media,
        )
        .expect("bind host media");
        let token = generate_session_binding_token().expect("generate binding token");
        let session_id = "pifs-e2e-drop".to_owned();

        let grant = ViewerSessionGrant {
            session_id: session_id.clone(),
            host_label: "loopback-host".into(),
            host_node_id: host_ctrl.node_id().to_hex(),
            host_media_node_id: Some(host_media.node_id().to_hex()),
            pin_scheme: plugged_in_protocol::PinScheme::SpkiDerSha256V2,
            direction: ScreenDialDirection::HostDialsViewer,
            permissions: ScreenPermission::Interactive,
            session_binding_token: token.clone(),
            expires_at_unix_s: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() + 300)
                .unwrap_or(0),
            ..ViewerSessionGrant::default()
        };
        let cfg = PinnedViewerConfig::from_grant(&grant, transport).expect("viewer config");
        let viewer_handle = Arc::new(spawn_pinned_viewer(cfg, Arc::new(NoopHost)));
        viewer_handle.set_pifs_capabilities(PifsCapabilities::eager_and_lazy());

        let deadline = Duration::from_secs(5);
        let ctrl_cands = [(advert.control_addr, PathKind::DirectLan)];
        let media_cands = [(advert.media_addr, PathKind::DirectLan)];
        let ((host_ctrl_session, _, _), (_host_media_session, _, _)) = tokio::try_join!(
            dial_pinned_leg(
                &host_ctrl,
                &ctrl_cands,
                SessionRole::Input,
                advert.control_node_id,
                &session_id,
                BindLegRole::Control,
                &token,
                deadline,
            ),
            dial_pinned_leg(
                &host_media,
                &media_cands,
                SessionRole::Media,
                advert.media_node_id,
                &session_id,
                BindLegRole::Media,
                &token,
                deadline,
            ),
        )
        .expect("dial host ctrl+media legs");

        let stats = Arc::new(PinnedHostStats::new());
        let clamp = Arc::new(RelayClampGovernor::new(RelayFallbackPolicy::CappedRecovery));
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let mgr = Arc::new(HostPifsManager::new(
            HostPifsManagerConfig {
                staging_root: stage_dir.clone(),
                mount_root: mount_dir,
                max_quota_bytes: PIFS_DEFAULT_MAX_QUOTA_BYTES,
                mode_pref: TransferMode::EagerStream,
                publish_to_clipboard: false,
                rpc_timeout: Duration::from_secs(5),
                allowed_capabilities: None,
            },
            Arc::clone(&stats),
        ));
        let host_cfg = mgr.host_pifs_config(true, false);
        let acceptor = tokio::spawn(run_host_pifs_acceptor(
            host_ctrl_session,
            true,
            clamp,
            host_cfg,
            Arc::clone(&stats),
            stop_rx,
        ));

        let (status_tx, status_rx) = std::sync::mpsc::channel();
        let mut s = ViewerState::scene_viewer_live();
        s.set_file_drop_sink(make_pinned_viewer_file_drop_sink_with_callback(
            Arc::downgrade(&viewer_handle),
            Arc::new(move |drop_gen, status| {
                let _ = status_tx.send((drop_gen, status));
            }),
        ));
        let active_gen = s.viewer_generation;
        let pt = Some((s.viewport_size[0] * 0.5, s.viewport_size[1] * 0.5));
        let decision = s.submit_file_drop(&[src_file], pt);
        assert!(matches!(decision, FileDropDecision::Allowed { .. }));

        let (received_gen, received_status) = tokio::task::spawn_blocking(move || {
            status_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("PIFS outcome delivered")
        })
        .await
        .expect("join recv");
        assert_eq!(received_gen, active_gen);
        assert!(
            matches!(
                received_status,
                FileDropStatus::EagerCompleted {
                    total_entries: 1,
                    total_bytes: 4096,
                    ..
                }
            ),
            "expected EagerCompleted, got {received_status:?}"
        );
        assert!(s.apply_file_drop_status(received_gen, received_status));
        assert_eq!(
            s.notice.as_deref(),
            Some(format!("Sent 1 file (4.0 KB) to {}", s.file_drop_peer_label()).as_str())
        );

        let mut found = None;
        let mut stack = vec![stage_dir];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read staging dir") {
                let entry = entry.expect("dir entry");
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.file_name().and_then(|n| n.to_str()) == Some(file_name) {
                    found = Some(path);
                }
            }
        }
        let staged_path = found.expect("staged file must exist under staging_root");
        let staged_bytes = std::fs::read(&staged_path).expect("read staged file");
        assert_eq!(staged_bytes, payload);

        // Stale outcome from an earlier viewer_generation must be ignored after reset.
        s.reset_viewer();
        s.notice = Some("New viewer".into());
        assert!(!s.apply_file_drop_status(
            active_gen,
            FileDropStatus::EagerCompleted {
                transfer_id: 999,
                total_entries: 1,
                total_bytes: 4096,
            },
        ));
        assert_eq!(s.notice.as_deref(), Some("New viewer"));

        let _ = stop_tx.send(true);
        viewer_handle.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(2), acceptor).await;
    }

    fn io_fabric_test_state(
        focus_remote: bool,
    ) -> (
        ViewerState,
        plugged_in_desktop_io_fabric::PeerId,
        plugged_in_desktop_io_fabric::PeerId,
    ) {
        let mut s = ViewerState {
            io_fabric: IoFabricPanelState::sample_desk(),
            ..ViewerState::default()
        };
        let status = s.io_fabric.status.as_ref().expect("sample desk status");
        let local_id = status.local_manifest.peer_id.clone();
        let remote_id = status
            .peers
            .first()
            .expect("sample desk remote peer")
            .peer_id
            .clone();
        let permissions = fixture_permission_report(
            PermissionStatus::Granted,
            PermissionStatus::Granted,
            PermissionStatus::Granted,
        );
        let active = ActiveSeatSession {
            session_id: "sess-io-fabric-test".into(),
            peer_daemon_id: Some(remote_id.as_str().to_owned()),
            peer_label: remote_id.as_str().to_owned(),
            role: "sender".into(),
            edge: Edge::Right,
            local_addr: "192.168.0.12:51842".into(),
            peer_addr: Some("192.168.0.65:49210".into()),
            connected: true,
            focus_remote,
            events_forwarded: 0,
            events_injected: 0,
            clipboard_offers: 0,
            wakeup_send_p50_us: 0,
            wakeup_send_p99_us: 0,
            return_dead_p50_us: 0,
        };
        s.seat_descriptor = Some(fixture_seat_descriptor(permissions, Some(active)));
        s.io_fabric
            .apply_preview_action(&IoFabricAction::FocusPeer(local_id.clone()));
        (s, local_id, remote_id)
    }

    #[test]
    fn dispatch_io_fabric_local_toggle_does_not_set_busy_and_syncs_focus() {
        let (mut s, local_id, remote_id) = io_fabric_test_state(true);
        assert!(!s.io_fabric.follow_mouse_focus);
        assert_eq!(
            s.io_fabric.status.as_ref().expect("status").focused_peer,
            local_id
        );

        s.dispatch_io_fabric_action(IoFabricAction::ToggleFollowMouseFocus);
        assert!(s.io_fabric.follow_mouse_focus);
        assert!(!s.io_fabric.busy);
        assert_eq!(
            s.io_fabric.status.as_ref().expect("status").focused_peer,
            remote_id
        );
        assert_eq!(
            s.io_fabric_last_synced_focus,
            Some((true, remote_id.as_str().to_owned()))
        );

        s.dispatch_io_fabric_action(IoFabricAction::ToggleFollowMouseFocus);
        assert!(!s.io_fabric.follow_mouse_focus);
        assert!(!s.io_fabric.busy);
        assert_eq!(s.io_fabric_last_synced_focus, None);
    }

    #[test]
    fn toggle_seat_focus_syncs_only_when_follow_mouse_focus_enabled() {
        let (mut s, local_id, remote_id) = io_fabric_test_state(false);

        // With follow_mouse_focus OFF, seat focus toggles do not propagate.
        s.toggle_seat_focus();
        assert!(s.focus_is_remote());
        assert_eq!(
            s.io_fabric.status.as_ref().expect("status").focused_peer,
            local_id
        );
        assert_eq!(s.io_fabric_last_synced_focus, None);

        // Enabling follow_mouse_focus immediately syncs to the active remote seat target.
        s.dispatch_io_fabric_action(IoFabricAction::ToggleFollowMouseFocus);
        assert_eq!(
            s.io_fabric.status.as_ref().expect("status").focused_peer,
            remote_id
        );

        // Toggling focus back to local and then remote propagates both transitions.
        s.toggle_seat_focus();
        assert!(!s.focus_is_remote());
        assert_eq!(
            s.io_fabric.status.as_ref().expect("status").focused_peer,
            local_id
        );
        assert_eq!(
            s.io_fabric_last_synced_focus,
            Some((false, remote_id.as_str().to_owned()))
        );

        s.toggle_seat_focus();
        assert!(s.focus_is_remote());
        assert_eq!(
            s.io_fabric.status.as_ref().expect("status").focused_peer,
            remote_id
        );
        assert_eq!(
            s.io_fabric_last_synced_focus,
            Some((true, remote_id.as_str().to_owned()))
        );
    }

    #[test]
    fn apply_seat_descriptor_syncs_and_deduplicates_io_fabric_focus() {
        let (mut s, local_id, remote_id) = io_fabric_test_state(true);
        s.io_fabric.follow_mouse_focus = true;
        let mut desc = s.seat_descriptor.clone().expect("seat descriptor");

        crate::receiver::apply_seat_descriptor(&mut s, desc.clone());
        assert_eq!(
            s.io_fabric.status.as_ref().expect("status").focused_peer,
            remote_id
        );
        assert_eq!(
            s.io_fabric_last_synced_focus,
            Some((true, remote_id.as_str().to_owned()))
        );

        // Override focused peer in preview state; re-applying the identical descriptor
        // must be deduplicated and leave focused_peer untouched.
        s.io_fabric
            .apply_preview_action(&IoFabricAction::FocusPeer(local_id.clone()));
        crate::receiver::apply_seat_descriptor(&mut s, desc.clone());
        assert_eq!(
            s.io_fabric.status.as_ref().expect("status").focused_peer,
            local_id
        );

        // A changed focus target propagates through deduplication.
        s.io_fabric
            .apply_preview_action(&IoFabricAction::FocusPeer(remote_id.clone()));
        desc.active_session
            .as_mut()
            .expect("active session")
            .focus_remote = false;
        crate::receiver::apply_seat_descriptor(&mut s, desc.clone());
        assert_eq!(
            s.io_fabric.status.as_ref().expect("status").focused_peer,
            local_id
        );
        assert_eq!(
            s.io_fabric_last_synced_focus,
            Some((false, remote_id.as_str().to_owned()))
        );

        // Incompatible protocol version clears the cached focus transition.
        desc.protocol_version = 0;
        crate::receiver::apply_seat_descriptor(&mut s, desc);
        assert_eq!(s.io_fabric_last_synced_focus, None);
    }
}
