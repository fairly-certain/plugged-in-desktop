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
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::{ArcSwapOption, Guard};
use plugged_in_desktop_surface::RuneVideoBridge;
use plugged_in_protocol::{
    ActiveSeatSession, CursorOwner, CursorShape, DisplayRect, DisplayTopology, Edge, FormFactor,
    InputEvent, InputKind, PermissionEntry, PermissionKind, PermissionReport, PermissionStatus,
    SEAT_PROTOCOL_VERSION, ScreenDialDirection, ScreenPermission, ScreenShareAnswer,
    SeatDescriptor, SeatReadiness, SeatRole, ViewerSessionGrant, cursor_overlay_top_left_px, hid,
};
use plugged_in_protocol::{CarrierTier, NetworkPath, StressDirective, StressPreset};
use plugged_in_seat_client::{SeatClient, UnixSeatClient, default_seat_socket_path};
pub(crate) use plugged_in_session::HostSourceMode;
use plugged_in_session::{
    CursorUpdate, PinnedViewerHandle, PinnedViewerTransport, ScreenShareHandle, ScreenShareHost,
    TelemetryHub, WaterfallSnapshot,
};
use rune::{AppHandle, ColorScheme, Live, Mods, NativeSurface, PhysicalKeyCode, TextEdit};

use crate::link_hud::{FlightBundleSnapshot, LinkRoute, WaterfallHud};
use crate::receiver::{
    EXIT_TEARDOWN_BUDGET, ExitStep, ExitTeardown, PreparedSeatScreenViewer, RuneScreenShareHost,
    ViewerExit, ViewerScope, run_exit_teardown,
};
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
            zero_copy: false,
            used_nv12_renderer: false,
            frames_rendered: 0,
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

    #[cfg(test)]
    #[must_use]
    pub(crate) fn parked(&self, code: u16) -> bool {
        self.parked.contains(&code)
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
        }
    }

    pub(crate) const fn key_up(code: u16) -> Self {
        Self::Event {
            kind: InputKind::KeyUp,
            code,
            val_a: 0,
        }
    }

    pub(crate) const fn button(pressed: bool) -> Self {
        Self::Event {
            kind: InputKind::MouseButton,
            code: 0,
            val_a: pressed as i32,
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
    /// Run the bounded exit teardown ([`SessionHandle::teardown`]): release held inputs, stop
    /// the viewer's `seat.sock` lease, shut down the pinned viewer and the harness session.
    Shutdown,
    RequestPermission(PermissionKind),
    RevealAgentInFinder,
    RelaunchApp,
}

struct SeatPollGuard {
    shutdown: Arc<AtomicBool>,
}

impl SeatPollGuard {
    /// Stop the `seat.sock` poller and the WAN HUD ticker at their next wake.
    fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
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

/// Stop latch for one pinned viewer's 10 Hz WAN HUD ticker thread.
#[derive(Default)]
pub(crate) struct WanHudStop {
    stopped: Mutex<bool>,
    changed: Condvar,
    #[cfg(test)]
    exited: Mutex<bool>,
    #[cfg(test)]
    exited_changed: Condvar,
}

impl WanHudStop {
    pub(crate) fn stop(&self) {
        let mut stopped = lock_or_recover(&self.stopped);
        if !*stopped {
            *stopped = true;
            self.changed.notify_all();
        }
    }

    #[must_use]
    pub(crate) fn is_stopped(&self) -> bool {
        *lock_or_recover(&self.stopped)
    }

    /// Block up to `timeout` waiting for stop; returns `true` if stopped.
    #[must_use]
    pub(crate) fn wait_timeout(&self, timeout: Duration) -> bool {
        let stopped = lock_or_recover(&self.stopped);
        if *stopped {
            return true;
        }
        let (guard, _) = self
            .changed
            .wait_timeout_while(stopped, timeout, |s| !*s)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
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
struct WanHudGuard(Arc<WanHudStop>);

impl Drop for WanHudGuard {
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
        match &mut st.notice {
            Some(existing) if !existing.contains(&suffix) => {
                existing.push_str(&suffix);
                true
            }
            None => {
                st.notice = Some(format!("Screen peer disconnected ({addr}){suffix}"));
                true
            }
            _ => false,
        }
    });
}

impl DisconnectContext {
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

        // Capture any active presentation error before `sink.stop()` clears session state.
        let reason = reason.or_else(|| sink.last_push_error());
        // Outside `viewer_lifecycle`: stopping the sink clears its surface and runs Rune's waker.
        sink.stop();

        // CRITICAL: We are executing on the `plugged-in-pinned-viewer` OS thread!
        // Stop the 10 Hz WAN HUD ticker immediately and hand `active` to `retire_viewer` so the
        // final `Arc<ActiveViewer>` / `PinnedViewerHandle` is NEVER dropped on this thread.
        let lease_session_id = if let Some(active) = taken {
            active.stop_wan_hud();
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
        let update = crate::receiver::disconnect_update(scope, addr, reason, Some(surface));
        self.app.update(move |st, _tx| update(st));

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
}

impl ActiveViewer {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn stop_wan_hud(&self) {
        self.wan_hud.0.stop();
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
}

/// One viewer start that exit has to account for. Held from before the start touches the
/// agent until its viewer is installed, or refused and its lease given back.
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
    /// Serialises rare viewer install/retire/exit transitions against `viewer_generation`
    /// (never locked on the input or telemetry hot paths, and never held across a callback
    /// or a seat request).
    viewer_lifecycle: Arc<Mutex<ViewerLifecycle>>,
    /// Signalled when a viewer start in flight ends (see [`StartupGuard`]).
    startups_settled: Arc<Condvar>,
    viewer_generation: Arc<AtomicU64>,
    pub(crate) seat_client: Option<UnixSeatClient>,
    lease_stopper: Option<ScreenLeaseStopper>,
    pub(crate) app: AppHandle<ViewerState>,
    _poll_guard: Arc<SeatPollGuard>,
    #[cfg(test)]
    before_disconnect_spawn_hook: Option<TestHook>,
    #[cfg(test)]
    fail_disconnect_spawn: Arc<AtomicBool>,
    #[cfg(test)]
    before_install_hook: Option<BeforeInstallHook>,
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
        let lease_stopper = seat_client.clone().map(seat_client_lease_stopper);
        Self {
            host,
            harness_session,
            pinned_viewer: Arc::new(ArcSwapOption::empty()),
            viewer_lifecycle: Arc::default(),
            startups_settled: Arc::default(),
            viewer_generation: Arc::default(),
            seat_client,
            lease_stopper,
            app,
            _poll_guard: Arc::new(SeatPollGuard {
                shutdown: poll_shutdown,
            }),
            #[cfg(test)]
            before_disconnect_spawn_hook: None,
            #[cfg(test)]
            fail_disconnect_spawn: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            before_install_hook: None,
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
        self.commit_viewer_with(client, prepared, answer)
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
        let _startup = self.begin_startup()?;
        let viewer = self.begin_viewer(prepared.session_id.clone());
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
        if let Err(err) = self.install_pinned_viewer(&grant, handle, viewer) {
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
            return Err(err);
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
        let _startup = self.begin_startup()?;
        let viewer = self.begin_viewer(grant.session_id.clone());
        let lease_stop_claimed = Arc::clone(&viewer.lease_stop_claimed);
        let handle = crate::receiver::spawn_seat_pinned_viewer(
            &grant,
            transport,
            viewer.host.clone(),
            Some(viewer.telemetry.clone()),
        )?;
        let installed = self.install_pinned_viewer(&grant, handle, viewer);
        if installed.is_err()
            && self.has_exited()
            && !lease_stop_claimed.swap(true, Ordering::AcqRel)
            && let Some(client) = &self.seat_client
        {
            // Exit stops the lease of a viewer it finds installed. This one it refused, so
            // the lease is given back here, while exit still waits on `_startup`.
            if client
                .stop_screen_session(Some(grant.session_id.clone()))
                .is_err()
            {
                _startup.mark_cleanup_failed();
            }
        }
        installed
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
    fn begin_viewer(&self, session_id: String) -> StartingViewer {
        let generation = self.detach_viewer();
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
            st.reset_viewer();
            st.surface = surface;
            st.viewer_telemetry = Some(trace);
            st.viewer_drops = Some(drops);
        });
        StartingViewer {
            host: Arc::new(host),
            sink,
            telemetry,
            stopped,
            lease_stop_claimed,
        }
    }

    fn install_pinned_viewer(
        &self,
        grant: &ViewerSessionGrant,
        handle: PinnedViewerHandle,
        viewer: StartingViewer,
    ) -> Result<(), String> {
        let StartingViewer {
            host,
            sink,
            stopped,
            ..
        } = viewer;
        let handle = Arc::new(handle);
        let weak = Arc::downgrade(&handle);
        let wan_hud = Arc::new(WanHudStop::default());
        let active = Arc::new(ActiveViewer {
            handle,
            sink: Arc::clone(&sink),
            session_id: grant.session_id.clone(),
            generation: host.generation,
            stopped,
            wan_hud: WanHudGuard(wan_hud),
        });
        let refused = {
            let state = lock_or_recover(&self.viewer_lifecycle);
            let refused = !host.active() || state.exited;
            if !refused {
                self.pinned_viewer.store(Some(Arc::clone(&active)));
            }
            refused
        };
        // `viewer_lifecycle` is free from here on. Stopping a sink clears its surface, which
        // runs Rune's waker, and binding one delivers the presentation confirmations that
        // were buffered before the handle existed. Both are callbacks.
        if refused {
            active.stop_wan_hud();
            sink.stop();
            Self::retire_viewer(active);
            return Err(host
                .last_error_notice()
                .unwrap_or_else(|| "Viewer stopped during startup".into()));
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
        }
        let generation = host.generation;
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
    ///
    /// Returns a [`ViewerScope`] pinned to the retired generation so async manual-stop
    /// completions can verify no successor viewer started while `seat.sock` was in flight.
    pub(crate) fn retire_pinned_viewer(&self) -> ViewerScope {
        let generation = self.detach_viewer();
        let scope = ViewerScope::viewer(Arc::clone(&self.viewer_generation), generation);
        let surface = self.host.surface.clone();
        let update_scope = scope.clone();
        self.app.update(move |st, _tx| {
            if update_scope.is_current() {
                st.surface = surface;
                st.reset_viewer();
            }
        });
        scope
    }

    fn detach_viewer(&self) -> u64 {
        let (generation, previous) = self.take_viewer();
        if let Some(previous) = previous {
            previous.stop_wan_hud();
            // Outside `viewer_lifecycle`: stopping the sink runs Rune's waker.
            previous.sink.stop();
            Self::retire_viewer(previous);
        }
        generation
    }

    /// Advance the generation and take the installed viewer out. Runs no callback: the caller
    /// stops and retires the viewer after the lock is released.
    fn take_viewer(&self) -> (u64, Option<Arc<ActiveViewer>>) {
        let _state = lock_or_recover(&self.viewer_lifecycle);
        let generation = self
            .viewer_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        (generation, self.pinned_viewer.swap(None))
    }

    /// Ask a detached viewer to stop and let it end off the calling thread.
    fn retire_viewer(viewer: Arc<ActiveViewer>) {
        viewer.stop_wan_hud();
        viewer.handle.shutdown();
        // Keep the viewer in a slot so a failed thread spawn leaks the handle instead of
        // dropping it inline (which could leave a decode callback holding the final clone).
        let slot = Arc::new(Mutex::new(Some(viewer)));
        let joiner = Arc::clone(&slot);
        let spawned = std::thread::Builder::new()
            .name("plugged-in-viewer-retire".into())
            .spawn(move || {
                // Keep the handle until the viewer's own threads have ended. A presentation
                // callback on one of them must never be the one that drops the last clone:
                // the drop joins the viewer thread, which is itself joining that thread.
                let viewer = lock_or_recover(&joiner).take();
                if let Some(viewer) = viewer {
                    viewer.stopped.wait();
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
            (
                self.pinned_viewer.swap(None),
                state.pending_startups > 0,
                state.pending_disconnects.clone(),
            )
        };
        self._poll_guard.stop();
        if let Some(viewer) = taken.as_ref() {
            viewer.stop_wan_hud();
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
        // The session these keys were held in is gone. A retired viewer released them on the
        // host when it shut down. A disconnect goes through `release_all_remote` first.
        self.remote_held.clear();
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
        if !self.input_forwarding {
            return;
        }
        let seq = self.next_input_seq();
        let ts = plugged_in_media::now_monotonic_us();
        let ev = InputEvent::new(seq, ts, kind, code, val_a, val_b);
        self.input_events_sent_live.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        self.wire_log.push(WireInput::Event { kind, code, val_a });
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::ForwardInput(ev));
        }
    }

    /// Forward one physical key edge and keep the host's key state symmetric. Returns whether
    /// an event went out.
    ///
    /// A release is sent only for a key the host holds. The release of a key that a local
    /// shortcut took, that went down before the canvas had focus, or that a `ReleaseAll`
    /// already released, is dropped.
    pub(crate) fn forward_key(&mut self, code: u16, pressed: bool) -> bool {
        if pressed {
            if !self.input_forwarding {
                return false;
            }
            if self.remote_held.parked.contains(&code) {
                // Auto-repeat of a parked modifier. It goes down again with the next real key.
                return false;
            }
            self.press_parked_modifiers();
            if !self.remote_held.keys.contains(&code) {
                self.remote_held.keys.push(code);
                self.remote_held.note_key_down(code);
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

    /// Bring held and parked modifiers back in line with a `Modifiers` snapshot. Returns
    /// whether a release went out.
    ///
    /// The `KeyUp` of a modifier can be lost. A held modifier then stays down on the host,
    /// and a parked one goes down again in front of the next key. When a snapshot shows a
    /// family going up, every key of that family is up: a held one is released on the host
    /// and a parked one is forgotten. While the family stays down nothing changes, because
    /// the snapshot does not say which side is still held.
    ///
    /// Keys are forwarded by position, and a local layout can give a modifier key another
    /// family (`altwin:swap_alt_win`). So only a modifier whose own press raised its HID
    /// family in a snapshot is reconciled. A key the layout maps elsewhere keeps waiting for
    /// its own `KeyUp`.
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
        let released: Vec<u16> = held.keys.iter().copied().filter(|c| is_up(*c)).collect();
        for code in &released {
            self.forward_key(*code, false);
        }
        !released.is_empty()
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
            if !self.input_forwarding || self.remote_held.button {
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
        #[cfg(test)]
        self.wire_log.push(WireInput::ReleaseAll);
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::ReleaseAllNow);
        }
    }

    /// Safety invariant: `FocusLost`, leaving the Viewer tab, disabling forwarding, or the
    /// stream going away can NEVER strand held keys, modifiers or buttons on the host. Always
    /// sends, whatever [`RemoteHeld`] believes.
    pub(crate) fn release_all_remote(&mut self) {
        self.remote_held.clear();
        self.send_release_all_ungated();
    }

    /// A local shortcut is about to act and its key never reaches the host. When the host
    /// already holds something (the shortcut's own modifiers), release it first. Returns
    /// whether a `ReleaseAll` went out.
    ///
    /// The canvas keeps the keyboard, so modifiers that are still down are parked: their
    /// release here is dropped, and they go down again in front of the next forwarded key.
    pub(crate) fn release_for_local_shortcut(&mut self) -> bool {
        if !self.remote_held.any() {
            return false;
        }
        self.remote_held.park_modifiers();
        self.send_release_all_ungated();
        true
    }

    /// Switch the workspace tab. Leaving the Viewer unmounts the canvas, which can no longer
    /// hear a release, so everything held on the host is released first.
    pub(crate) fn set_tab(&mut self, tab: ShellTab) {
        if self.tab == ShellTab::Viewer && tab != ShellTab::Viewer {
            self.release_all_remote();
        }
        self.tab = tab;
        self.sync_input_events_sent();
    }

    /// The window gained or lost focus. Losing it releases everything on the host at once,
    /// whichever element had the keyboard.
    pub(crate) fn on_window_focus(&mut self, focused: bool) {
        if !focused {
            self.on_keyboard_lost();
        }
    }

    /// This window, or the canvas in it, lost the keyboard. Everything on the host is
    /// released at once. No key that is down now reports its release here, so the keys a
    /// shortcut took are forgotten too.
    pub(crate) fn on_keyboard_lost(&mut self) {
        self.consumed_keys.clear();
        self.release_all_remote();
    }

    /// Window close or app quit. Runs the session's bounded exit teardown. Both hooks call
    /// this and the second call does nothing (`None`).
    pub(crate) fn teardown_for_exit(&mut self) -> Option<ExitTeardown> {
        self.consumed_keys.clear();
        self.remote_held.clear();
        self.session.as_ref().and_then(SessionHandle::teardown)
    }

    /// Toggle input forwarding; turning forwarding OFF always fires an ungated `ReleaseAll`.
    pub(crate) fn set_input_forwarding(&mut self, enabled: bool) {
        let was_enabled = self.input_forwarding;
        self.input_forwarding = enabled;
        if was_enabled && !enabled {
            self.release_all_remote();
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
                push_frame_errors: 0,
                consecutive_push_frame_errors: 0,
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
        let session =
            SessionHandle::new(host, None, None, handle, Arc::new(AtomicBool::new(false)));
        let starting = session.begin_viewer("scr-no-vsync-misclass".into());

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
}
