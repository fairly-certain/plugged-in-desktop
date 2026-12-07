//! Thin Rune adapter over the UI-agnostic `plugged-in-session` library.
//!
//! All QUIC transport, hardware capture/encode/decode, `LiveVideoAbr`, `PICR` cursor polling,
//! and host-side `InputInjector` logic lives inside `plugged-in-session` (zero Rune deps).
//! This module only bridges decoded `VideoFrame`s into `RuneVideoBridge` -> `NativeSurface`
//! and folds coalesced session callbacks into `AppHandle<ViewerState>`.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use plugged_in_core::{CoalescingHost, EngineHost, KvmController, KvmRole};
use plugged_in_desktop_surface::RuneVideoBridge;
use plugged_in_media::VideoFrame;
use plugged_in_platform::ModifierPolicy;
use plugged_in_session::{
    CursorUpdate, FramePresentation, HostSourceMode, ScreenShareHandle, ScreenShareHost,
    SessionConfig, SessionLinkStatus, SessionStats, SessionTransportKind,
};
use rune::{AppHandle, NativeSurface};

use crate::state::{
    ConnectionStatus, OnboardingState, SessionCommand, SessionHandle, TransportBadge, ViewerState,
};

struct RuneScreenShareHost {
    surface: NativeSurface,
    bridge: Mutex<RuneVideoBridge>,
    handle: AppHandle<ViewerState>,
}

impl ScreenShareHost for RuneScreenShareHost {
    fn on_video_frame(&self, frame: &VideoFrame, _is_warmup: bool) -> FramePresentation {
        let mut bridge = self
            .bridge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match bridge.push_frame(&self.surface, frame) {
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
        Some(self.surface.counts().1)
    }

    fn on_transport_discovered(&self, kind: SessionTransportKind, label: String) {
        let badge = match kind {
            SessionTransportKind::DirectLan => TransportBadge::DirectLan,
            SessionTransportKind::TailscaleDirect => TransportBadge::TailscaleDirect,
            SessionTransportKind::DerpRelay => TransportBadge::DerpRelay,
        };
        self.handle.update(move |st, _tx| {
            st.telemetry.transport_badge = badge;
            st.telemetry.transport_label = label;
        });
    }

    fn on_peer_connected(&self, peer_addr: SocketAddr) {
        let peer_str = peer_addr.to_string();
        self.handle.update(move |st, _tx| {
            st.status = ConnectionStatus::Live;
            st.telemetry.peer_label = peer_str;
            let mut snap = (*st.engine_snapshot).clone();
            snap.running = true;
            snap.peer_connected = true;
            st.engine_snapshot = Arc::new(snap);
        });
    }

    fn on_peer_disconnected(&self, listen_addr: SocketAddr) {
        self.handle.update(move |st, _tx| {
            st.status = ConnectionStatus::Waiting;
            st.cursor.visible = false;
            st.telemetry.fps = 0.0;
            st.telemetry.bitrate_mbps = 0.0;
            st.telemetry.rtt_ms = 0.0;
            st.telemetry.peer_label = format!("listening on {listen_addr}");
            let mut snap = (*st.engine_snapshot).clone();
            snap.peer_connected = false;
            snap.focus = plugged_in_core::FocusOwner::Local;
            st.engine_snapshot = Arc::new(snap);
        });
    }

    fn on_stats(&self, stats: SessionStats) {
        let status = match stats.status {
            SessionLinkStatus::Waiting => ConnectionStatus::Waiting,
            SessionLinkStatus::Live => ConnectionStatus::Live,
            SessionLinkStatus::IdleSkipping => ConnectionStatus::IdleSkipping,
            SessionLinkStatus::Degraded => ConnectionStatus::Degraded,
        };
        self.handle.update(move |st, _tx| {
            st.status = status;
            if let Some(note) = stats.notice {
                st.notice = Some(note);
            }
            st.telemetry.width = stats.width;
            st.telemetry.height = stats.height;
            st.telemetry.fps = stats.fps;
            st.telemetry.bitrate_mbps = stats.bitrate_mbps;
            st.telemetry.decode_ms = stats.decode_ms;
            st.telemetry.gpu_ms = stats.gpu_ms;
            st.telemetry.zero_copy = stats.zero_copy;
            st.telemetry.used_nv12_renderer = stats.used_nv12_renderer;
            st.telemetry.frames_rendered = stats.frames_rendered;
            st.telemetry.fec_recovered = stats.fec_recovered;
            st.telemetry.needs_keyframe = stats.needs_keyframe;
        });
    }

    fn on_cursor(&self, cursor: CursorUpdate) {
        self.handle.update(move |st, _tx| {
            st.cursor.visible = cursor.visible;
            st.cursor.norm_x = cursor.norm_x;
            st.cursor.norm_y = cursor.norm_y;
            st.cursor.shape_id = cursor.shape_id;
            st.cursor.seq = cursor.seq;
        });
    }

    fn on_rtt_ms(&self, rtt_ms: f64) {
        self.handle.update(move |st, _tx| {
            st.telemetry.rtt_ms = rtt_ms;
        });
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
            let mut snap = (*st.engine_snapshot).clone();
            snap.events_injected = count;
            st.engine_snapshot = Arc::new(snap);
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

type RuneKvmHost = CoalescingHost<Box<dyn Fn() + Send + Sync>>;

fn make_kvm_host(handle: AppHandle<ViewerState>) -> Arc<RuneKvmHost> {
    let slot: Arc<OnceLock<Weak<RuneKvmHost>>> = Arc::new(OnceLock::new());
    let slot_cb = Arc::clone(&slot);
    let notify: Box<dyn Fn() + Send + Sync> = Box::new(move || {
        let Some(host) = slot_cb.get().and_then(Weak::upgrade) else {
            return;
        };
        let pending = host.pending_flag();
        let snap_cell = host.snapshot_cell();
        let log_ring = host.log_ring();
        handle.update(move |st, _tx| {
            let _ = pending.swap(false, Ordering::SeqCst);
            let snap = snap_cell.load_full();
            let logs: Vec<String> = log_ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .cloned()
                .collect();
            if let Some(last) = logs.last()
                && last.contains("failed:")
            {
                st.notice = Some(last.clone());
            }
            st.kvm_enabled = snap.running;
            st.engine_snapshot = snap;
            st.kvm_logs = logs;
        });
    });
    let host = Arc::new(CoalescingHost::new(40, notify));
    let _ = slot.set(Arc::downgrade(&host));
    host
}

/// Spawn the headless `plugged-in-session` + `plugged-in-core::KvmController` runtimes wired to
/// Rune's `NativeSurface` and `AppHandle`.
pub(crate) fn spawn_session(
    cfg: SessionConfig,
    surface: NativeSurface,
    handle: AppHandle<ViewerState>,
) -> SessionHandle {
    #[cfg(target_os = "linux")]
    let bridge = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .and_then(|rt| rt.block_on(RuneVideoBridge::new()).ok())
        .unwrap_or_else(RuneVideoBridge::without_wgpu);
    #[cfg(not(target_os = "linux"))]
    let bridge = RuneVideoBridge::without_wgpu();

    let gpu_label = bridge.gpu_adapter_label();
    handle.update(move |st, _tx| {
        st.telemetry.gpu_label = gpu_label;
    });

    let host = Arc::new(RuneScreenShareHost {
        surface,
        bridge: Mutex::new(bridge),
        handle: handle.clone(),
    });
    let session = ScreenShareHandle::spawn(cfg, host);
    let kvm_host: Arc<dyn EngineHost> = make_kvm_host(handle.clone());
    let kvm = KvmController::spawn(kvm_host);
    SessionHandle::new(session, kvm, handle)
}

/// Dispatch a UI-originated `SessionCommand` into `plugged-in-session` or `KvmController`.
pub(crate) fn dispatch_command(
    session: &ScreenShareHandle,
    kvm: &KvmController,
    handle: &AppHandle<ViewerState>,
    cmd: SessionCommand,
) {
    match cmd {
        SessionCommand::ForwardInput(ev) => {
            session.send(plugged_in_session::SessionCommand::ForwardInput(ev));
        }
        SessionCommand::ReleaseAllNow => {
            session.release_all_now();
        }
        SessionCommand::ForceKeyframe => {
            session.send(plugged_in_session::SessionCommand::ForceKeyframe);
        }
        SessionCommand::StartHost { target, source } => {
            session.start_host(target, source);
        }
        SessionCommand::StopHost => {
            session.stop_host();
        }
        SessionCommand::StartKvm { role, addr, edge } => match role {
            KvmRole::Sender => kvm.start_sender(addr, edge),
            KvmRole::Receiver => kvm.start_receiver(addr, edge, ModifierPolicy::Physical),
        },
        SessionCommand::StopKvm => {
            kvm.stop();
        }
        SessionCommand::SetVirtualDisplay(active) => {
            session.send(plugged_in_session::SessionCommand::SetVirtualDisplay(
                active,
            ));
        }
        SessionCommand::RequestFocus(owner) => {
            kvm.request_focus(owner);
        }
        SessionCommand::RequestScreenCapturePrompt => {
            let h = handle.clone();
            let _ = std::thread::Builder::new()
                .name("plugged-in-perms-probe".into())
                .spawn(move || {
                    #[cfg(target_os = "macos")]
                    {
                        let _ = plugged_in_media::macos::preflight_screen_capture(
                            plugged_in_media::macos::MacCaptureConfig::default(),
                        );
                    }
                    let fresh = OnboardingState::probe_live();
                    h.update(move |st, _tx| {
                        st.onboarding = fresh;
                    });
                });
        }
        SessionCommand::RefreshPermissions => {
            let h = handle.clone();
            let _ = std::thread::Builder::new()
                .name("plugged-in-perms-refresh".into())
                .spawn(move || {
                    let fresh = OnboardingState::probe_live();
                    h.update(move |st, _tx| {
                        st.onboarding = fresh;
                    });
                });
        }
    }
}
