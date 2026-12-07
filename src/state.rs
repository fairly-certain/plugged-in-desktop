//! Application state for the full daily-driver `plugged-in-desktop` Rune shell:
//! - Live Video Viewer with hardware cursor overlay & input-over-video forwarding
//! - Multi-Monitor Topology Canvas with seam selector & Virtual Display toggle
//! - Embedded `plugged-in-core` Peer Mesh & ABR/FEC controls
//! - Progressive macOS TCC & Linux Wayland Portal Permissions Onboarding
//! - Deterministic `--snap` headless scenes for every major view.

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use plugged_in_core::{EngineSnapshot, FocusOwner, KvmController, KvmRole};
use plugged_in_desktop_surface::RuneVideoBridge;
use plugged_in_protocol::{
    DisplayRect, DisplayTopology, Edge, InputEvent, PermissionEntry, PermissionKind,
    PermissionReport, PermissionStatus,
};
pub(crate) use plugged_in_session::HostSourceMode;
use plugged_in_session::ScreenShareHandle;
use rune::{AppHandle, ColorScheme, NativeSurface, TextEdit};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportBadge {
    DirectLan,
    TailscaleDirect,
    DerpRelay,
}

impl TransportBadge {
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::DirectLan => "DIRECT LAN",
            Self::TailscaleDirect => "TAILSCALE P2P",
            Self::DerpRelay => "DERP RELAY",
        }
    }
}

/// Hardware cursor overlay state updated by 120 Hz `PICR` Media datagrams and immediate
/// local pointer prediction.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CursorOverlayState {
    pub(crate) visible: bool,
    pub(crate) norm_x: f32,
    pub(crate) norm_y: f32,
    pub(crate) shape_id: u32,
    pub(crate) seq: u32,
}

impl Default for CursorOverlayState {
    fn default() -> Self {
        Self {
            visible: false,
            norm_x: 0.5,
            norm_y: 0.5,
            shape_id: 1,
            seq: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct StreamTelemetry {
    pub(crate) peer_label: String,
    pub(crate) transport_label: String,
    pub(crate) transport_badge: TransportBadge,
    pub(crate) codec_label: String,
    pub(crate) gpu_label: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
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
            peer_label: "listening on 0.0.0.0:24940".into(),
            transport_label: "QUIC Split Control+Media (WMM VI/VO)".into(),
            transport_badge: TransportBadge::DirectLan,
            codec_label: "HEVC HW".into(),
            gpu_label: "Rune NativeSurface + plugged-in-wgpu".into(),
            width: 1920,
            height: 1080,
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
            fec_group_size: 8,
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
        app_bundle_path: Some("/Applications/Plugged-In.app".into()),
        responsible_app: "Plugged-In.app".into(),
        entries: vec![
            PermissionEntry::new(
                PermissionKind::Accessibility,
                accessibility,
                if accessibility.is_granted() {
                    "Granted via Privacy & Security -> Device Control and Data Access (CGEventTap / CGEventPost ready)."
                } else {
                    "Toggle Plugged-In.app ON in System Settings -> Privacy & Security -> Device Control and Data Access (takes effect immediately)."
                },
            )
            .with_title("Device Control and Data Access (Accessibility)"),
            PermissionEntry::new(
                PermissionKind::ScreenRecording,
                screen_recording,
                if screen_recording.is_granted() {
                    "Granted via Privacy & Security -> Screen & System Audio Recording (ScreenCaptureKit ready)."
                } else {
                    "Enable Plugged-In.app in Privacy & Security -> Screen & System Audio Recording, then click Relaunch App."
                },
            ),
            PermissionEntry::new(
                PermissionKind::FullDiskAccess,
                full_disk,
                if full_disk.is_granted() {
                    "Granted via Privacy & Security -> Full Disk Access."
                } else {
                    "Optional now — prepared for VM disk images & backups. Click Reveal in Finder and drag Plugged-In.app into Privacy & Security -> Full Disk Access."
                },
            ),
        ],
    }
}

/// Commands dispatched from Rune UI callbacks to the session adapter.
#[derive(Debug, Clone)]
pub(crate) enum SessionCommand {
    ForwardInput(InputEvent),
    /// Ungated redundant `ReleaseAll` burst (used on `FocusLost`, forwarding-off, disconnect, quit).
    ReleaseAllNow,
    RequestFocus(FocusOwner),
    ForceKeyframe,
    StartHost {
        target: SocketAddr,
        source: HostSourceMode,
    },
    StopHost,
    StartKvm {
        role: KvmRole,
        addr: SocketAddr,
        edge: Edge,
    },
    /// Open OS privacy settings for `kind`, poll live every 500 ms, and auto-start KVM when granted.
    WatchPermissionForKvm {
        kind: PermissionKind,
        role: KvmRole,
        addr: SocketAddr,
        edge: Edge,
    },
    StopKvm,
    SetVirtualDisplay(bool),
    RequestPermission(PermissionKind),
    RevealAppInFinder,
    RelaunchApp,
    RefreshPermissions,
}

/// Cloneable UI-to-session command handle (`Debug + Clone`).
#[derive(Clone)]
pub(crate) struct SessionHandle {
    session: ScreenShareHandle,
    kvm: KvmController,
    app: AppHandle<ViewerState>,
    watch_gen: Arc<AtomicU64>,
}

impl fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHandle").finish_non_exhaustive()
    }
}

impl SessionHandle {
    #[must_use]
    pub(crate) fn new(
        session: ScreenShareHandle,
        kvm: KvmController,
        app: AppHandle<ViewerState>,
    ) -> Self {
        Self {
            session,
            kvm,
            app,
            watch_gen: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn send(&self, cmd: SessionCommand) {
        crate::receiver::dispatch_command(&self.session, &self.kvm, &self.app, &self.watch_gen, cmd);
    }
}

#[derive(Debug)]
pub(crate) struct ViewerState {
    pub(crate) tab: ShellTab,
    pub(crate) surface: NativeSurface,
    pub(crate) status: ConnectionStatus,
    pub(crate) telemetry: StreamTelemetry,
    pub(crate) cursor: CursorOverlayState,
    pub(crate) viewport_size: [f32; 2],
    pub(crate) show_hud: bool,
    pub(crate) input_forwarding: bool,
    pub(crate) input_events_sent: u64,
    pub(crate) input_seq: u64,
    pub(crate) host_source: HostSourceMode,
    pub(crate) host_target: Option<String>,
    pub(crate) peer_addr_input: TextEdit,
    pub(crate) host_streaming: bool,
    pub(crate) host_status: Option<String>,
    pub(crate) kvm_role: KvmRole,
    pub(crate) kvm_addr_input: TextEdit,
    pub(crate) kvm_edge: Edge,
    pub(crate) kvm_enabled: bool,
    pub(crate) kvm_logs: Vec<String>,
    pub(crate) topology: TopologyState,
    pub(crate) permissions: PermissionReport,
    pub(crate) waiting_for_permission: Option<PermissionKind>,
    pub(crate) engine_snapshot: Arc<EngineSnapshot>,
    pub(crate) appearance: ColorScheme,
    pub(crate) listen_addr: String,
    pub(crate) notice: Option<String>,
    pub(crate) session: Option<SessionHandle>,
}

impl Default for ViewerState {
    fn default() -> Self {
        Self {
            tab: ShellTab::Viewer,
            surface: NativeSurface::new(),
            status: ConnectionStatus::Waiting,
            telemetry: StreamTelemetry::default(),
            cursor: CursorOverlayState::default(),
            viewport_size: [1280.0, 720.0],
            show_hud: true,
            input_forwarding: true,
            input_events_sent: 0,
            input_seq: 0,
            host_source: HostSourceMode::Display,
            host_target: None,
            peer_addr_input: TextEdit::new("192.168.0.65:24940"),
            host_streaming: false,
            host_status: None,
            kvm_role: KvmRole::Sender,
            kvm_addr_input: TextEdit::new("192.168.0.65:24910"),
            kvm_edge: Edge::Right,
            kvm_enabled: false,
            kvm_logs: Vec::new(),
            topology: TopologyState::default(),
            permissions: fixture_permission_report(
                PermissionStatus::Granted,
                PermissionStatus::Granted,
                PermissionStatus::Missing,
            ),
            waiting_for_permission: None,
            engine_snapshot: Arc::new(EngineSnapshot::default()),
            appearance: ColorScheme::Dark,
            listen_addr: "0.0.0.0:24940".into(),
            notice: None,
            session: None,
        }
    }
}

impl ViewerState {
    #[must_use]
    pub(crate) fn live(
        surface: NativeSurface,
        listen_addr: String,
        host_target: Option<String>,
        host_source: HostSourceMode,
        session: SessionHandle,
    ) -> Self {
        let mut s = Self {
            surface,
            listen_addr: listen_addr.clone(),
            host_target: host_target.clone(),
            peer_addr_input: TextEdit::new(
                host_target.as_deref().unwrap_or("192.168.0.65:24940"),
            ),
            host_source,
            host_streaming: host_target.is_some(),
            permissions: plugged_in_platform::probe_permissions(),
            waiting_for_permission: None,
            session: Some(session),
            ..Self::default()
        };
        s.telemetry.peer_label = format!("listening on {listen_addr}");
        s
    }

    /// Validate `peer_addr_input` (`<ip:port>` with port `< 65535`) and start live outgoing sharing.
    pub(crate) fn start_sharing_from_input(&mut self) {
        let raw = self.peer_addr_input.text.trim().to_owned();
        match raw.parse::<SocketAddr>() {
            Ok(addr) if addr.port() < u16::MAX => {
                if cfg!(target_os = "macos")
                    && self.session.is_some()
                    && self.host_source != HostSourceMode::Synthetic
                    && self.permissions.is_missing(PermissionKind::ScreenRecording)
                {
                    let msg = format!(
                        "Screen Recording permission required for {} — opening System Settings; enable it and click Relaunch App.",
                        self.permissions.responsible_app
                    );
                    self.host_streaming = false;
                    self.host_status = Some(msg.clone());
                    self.notice = Some(msg);
                    if let Some(sess) = &self.session {
                        sess.send(SessionCommand::RequestPermission(
                            PermissionKind::ScreenRecording,
                        ));
                    }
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
                self.notice = Some("Port must be < 65535 (media uses port + 1)".into());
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

    /// Switch standalone KVM role (`Sender` vs `Receiver`), updating default port-24910 address
    /// if the user has not entered a custom endpoint.
    pub(crate) fn set_kvm_role(&mut self, role: KvmRole) {
        self.kvm_role = role;
        let current = self.kvm_addr_input.text.trim();
        if matches!(
            current,
            "" | "192.168.0.65:24910" | "0.0.0.0:24910" | "192.168.0.12:24910"
        ) {
            self.kvm_addr_input = TextEdit::new(match role {
                KvmRole::Sender => "192.168.0.65:24910",
                KvmRole::Receiver => "0.0.0.0:24910",
            });
        }
        if self.kvm_enabled {
            self.start_kvm_from_input();
        }
    }

    /// Validate `kvm_addr_input` and enable standalone mouse & keyboard sharing (`plugged-in-core`).
    pub(crate) fn start_kvm_from_input(&mut self) {
        let raw = self.kvm_addr_input.text.trim().to_owned();
        match raw.parse::<SocketAddr>() {
            Ok(addr) => {
                if cfg!(target_os = "macos")
                    && self.permissions.is_missing(PermissionKind::Accessibility)
                {
                    let perm_name = self
                        .permissions
                        .display_title(PermissionKind::Accessibility)
                        .to_owned();
                    self.kvm_enabled = false;
                    self.waiting_for_permission = Some(PermissionKind::Accessibility);
                    self.notice = Some(format!(
                        "{perm_name} needed for {} — opening System Settings -> Privacy & Security; Mouse Sharing will start automatically once toggled ON.",
                        self.permissions.responsible_app
                    ));
                    if let Some(sess) = &self.session {
                        sess.send(SessionCommand::WatchPermissionForKvm {
                            kind: PermissionKind::Accessibility,
                            role: self.kvm_role,
                            addr,
                            edge: self.kvm_edge,
                        });
                    }
                    return;
                }
                self.waiting_for_permission = None;
                self.kvm_enabled = true;
                self.notice = Some(match self.kvm_role {
                    KvmRole::Sender => format!(
                        "Mouse & Keyboard Sharing (KVM) ON -> {addr} (cross {:?} edge)",
                        self.kvm_edge
                    ),
                    KvmRole::Receiver => format!(
                        "Mouse & Keyboard Sharing (KVM) listening on {addr} (return {:?} edge)",
                        self.kvm_edge
                    ),
                });
                if let Some(sess) = &self.session {
                    sess.send(SessionCommand::StartKvm {
                        role: self.kvm_role,
                        addr,
                        edge: self.kvm_edge,
                    });
                } else {
                    let mut snap = (*self.engine_snapshot).clone();
                    snap.running = true;
                    match self.kvm_role {
                        KvmRole::Sender => snap.peer_addr = Some(addr),
                        KvmRole::Receiver => snap.local_addr = Some(addr),
                    }
                    self.engine_snapshot = Arc::new(snap);
                }
            }
            Err(_) => {
                self.kvm_enabled = false;
                self.waiting_for_permission = None;
                self.notice = Some(format!(
                    "Invalid KVM address {raw:?} (expected <ip>:<port>, e.g. 192.168.0.65:24910)"
                ));
            }
        }
    }

    /// Disable standalone KVM mouse & keyboard sharing cleanly.
    pub(crate) fn stop_kvm(&mut self) {
        self.kvm_enabled = false;
        self.waiting_for_permission = None;
        self.notice = Some("Mouse & Keyboard Sharing (KVM) turned OFF".into());
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::StopKvm);
        } else {
            self.engine_snapshot = Arc::new(EngineSnapshot::default());
        }
    }

    /// 1-click toggle for standalone Mouse & Keyboard Sharing (KVM).
    pub(crate) fn toggle_kvm(&mut self) {
        if self.kvm_enabled || self.engine_snapshot.running || self.waiting_for_permission.is_some()
        {
            self.stop_kvm();
        } else {
            self.start_kvm_from_input();
        }
    }

    /// Request OS permission & open the corresponding System Settings pane (or simulate grant in headless scenes).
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
            if self.waiting_for_permission == Some(kind) {
                self.waiting_for_permission = None;
            }
            self.notice = Some(format!("{perm_name} granted (fixture mode)"));
        }
    }

    /// Reveal the running `.app` bundle in Finder.
    pub(crate) fn reveal_app_in_finder(&mut self) {
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::RevealAppInFinder);
        } else {
            self.notice = Some("Revealed /Applications/Plugged-In.app in Finder (fixture mode)".into());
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

    /// Re-probe live OS permission statuses.
    pub(crate) fn refresh_permissions(&mut self) {
        if let Some(sess) = &self.session {
            sess.send(SessionCommand::RefreshPermissions);
        } else {
            self.notice = Some("Refreshed permission statuses (fixture mode)".into());
        }
    }

    pub(crate) fn next_input_seq(&mut self) -> u64 {
        self.input_seq = self.input_seq.wrapping_add(1);
        self.input_seq
    }

    /// Forward an input event when `input_forwarding` is enabled (only incrementing `input_seq`
    /// for events actually dispatched).
    pub(crate) fn send_input_kind(&mut self, kind: plugged_in_protocol::InputKind, code: u16, val_a: i32, val_b: i32) {
        if !self.input_forwarding {
            return;
        }
        let seq = self.next_input_seq();
        let ts = plugged_in_media::now_monotonic_us();
        let ev = InputEvent::new(seq, ts, kind, code, val_a, val_b);
        self.input_events_sent = self.input_events_sent.saturating_add(1);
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

    #[must_use]
    pub(crate) fn scene_viewer_live() -> Self {
        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();
        let _ = bridge.push_test_card(&surface, 1280, 720, 42);
        Self {
            tab: ShellTab::Viewer,
            surface,
            status: ConnectionStatus::Live,
            telemetry: StreamTelemetry {
                peer_label: "maybe (192.168.0.65)".into(),
                transport_label: "Wi-Fi 6 Direct LAN (QUIC Media)".into(),
                transport_badge: TransportBadge::DirectLan,
                codec_label: "HEVC 4:2:0 HW".into(),
                gpu_label: "Zero-Copy IOSurface / DMA-BUF + Nv12Renderer".into(),
                width: 1920,
                height: 1080,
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
            },
            engine_snapshot: Arc::new(EngineSnapshot {
                running: true,
                peer_connected: true,
                focus: FocusOwner::Remote {
                    edge_normalized: 0.5,
                },
                events_forwarded: 12_480,
                events_injected: 3_110,
                wakeup_send_p50_us: 180,
                wakeup_send_p99_us: 390,
                ..EngineSnapshot::default()
            }),
            show_hud: true,
            input_forwarding: true,
            input_events_sent: 1_240,
            appearance: ColorScheme::Dark,
            listen_addr: "0.0.0.0:24940".into(),
            ..Self::default()
        }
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
        s.telemetry.transport_badge = TransportBadge::TailscaleDirect;
        s.telemetry.transport_label = "Tailscale Direct P2P (FEC 12.5%)".into();
        s.telemetry.fps = 60.0;
        s.telemetry.bitrate_mbps = 9.2;
        s.telemetry.abr_target_kbps = 9_500;
        s.telemetry.rtt_ms = 24.5;
        s.telemetry.fec_recovered = 14;
        s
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
        s.permissions = fixture_permission_report(
            PermissionStatus::Granted,
            PermissionStatus::Missing,
            PermissionStatus::Missing,
        );
        s
    }

    #[must_use]
    pub(crate) fn scene_connect() -> Self {
        Self::default()
    }
}
