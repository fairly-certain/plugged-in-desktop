//! Thin Rune adapter over `plugged-in-session` (video viewer) and `plugged-in-seat-client`
//! (`UnixSeatClient` over `seat.sock`).
//!
//! `Plugged-In.app` is a pure `seat.sock` client for Mouse & Keyboard Sharing (KVM): it NEVER
//! spawns an in-process `KvmController`, `CGEventTap`, or `/dev/uinput` device that could collide
//! with the single-owner `plugged-in-agent`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use plugged_in_desktop_surface::{RuneVideoBridge, install_frame_presented_observer};
use plugged_in_media::VideoFrame;
use plugged_in_protocol::{PermissionKind, PermissionStatus, SeatDescriptor};
use plugged_in_seat_client::{SeatClient, UnixSeatClient};
use plugged_in_session::{
    CursorUpdate, FramePresentation, HostSourceMode, ScreenShareHandle, ScreenShareHost,
    SessionConfig, SessionLinkStatus, SessionStats, SessionTransportKind,
};
use rune::{AppHandle, NativeSurface};

use crate::state::{
    ConnectionStatus, SessionCommand, SessionHandle, TransportBadge, ViewerState,
};

const SEAT_POLL_ACTIVE_INTERVAL: Duration = Duration::from_millis(750);
const SEAT_POLL_IDLE_INTERVAL: Duration = Duration::from_millis(2000);
const SEAT_IO_TIMEOUT: Duration = Duration::from_secs(4);

struct RuneScreenShareHost {
    surface: NativeSurface,
    bridge: Mutex<RuneVideoBridge>,
    handle: AppHandle<ViewerState>,
    /// Latest-wins mailbox + scheduled flag so 120 Hz `PICR` updates coalesce atomically
    /// to at most one pending Rune UI update closure and never queue a relayout backlog.
    pending_cursor: Arc<Mutex<Option<CursorUpdate>>>,
    cursor_update_scheduled: Arc<AtomicBool>,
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
            st.video_peer_connected = true;
            st.telemetry.peer_label = peer_str;
        });
    }

    fn on_peer_disconnected(&self, listen_addr: SocketAddr) {
        self.handle.update(move |st, _tx| {
            st.status = ConnectionStatus::Waiting;
            st.video_peer_connected = false;
            st.cursor.clear_on_disconnect();
            st.telemetry.fps = 0.0;
            st.telemetry.bitrate_mbps = 0.0;
            st.telemetry.rtt_ms = 0.0;
            st.telemetry.peer_label = format!("listening on {listen_addr}");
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
                st.cursor
                    .apply_remote(cursor, plugged_in_media::now_monotonic_us())
            });
        }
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

fn apply_seat_descriptor(st: &mut ViewerState, desc: SeatDescriptor) {
    if desc.protocol_version != plugged_in_protocol::SEAT_PROTOCOL_VERSION {
        st.seat_agent_connected = false;
        st.seat_agent_error = Some(format!(
            "Incompatible plugged-in-agent protocol v{} (expected v{})",
            desc.protocol_version,
            plugged_in_protocol::SEAT_PROTOCOL_VERSION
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

/// Spawn the headless `plugged-in-session` video runtime and pure `seat.sock` poller wired to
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

    let surface_for_observer = surface.clone();
    let host = Arc::new(RuneScreenShareHost {
        surface,
        bridge: Mutex::new(bridge),
        handle: handle.clone(),
        pending_cursor: Arc::new(Mutex::new(None)),
        cursor_update_scheduled: Arc::new(AtomicBool::new(false)),
    });
    let session = Arc::new(ScreenShareHandle::spawn(cfg, host));
    let weak_session = Arc::downgrade(&session);
    install_frame_presented_observer(&surface_for_observer, move |frame_id, present_ts_us| {
        if let Some(sess) = weak_session.upgrade() {
            sess.frame_presented(frame_id, present_ts_us);
        }
    });
    let seat_client = UnixSeatClient::default_user().map(|c| c.with_timeout(SEAT_IO_TIMEOUT));
    let poll_shutdown = Arc::new(AtomicBool::new(false));
    spawn_seat_poller(seat_client.clone(), handle.clone(), Arc::clone(&poll_shutdown));
    SessionHandle::new(session, seat_client, handle, poll_shutdown)
}

/// Dispatch a UI-originated `SessionCommand` into `plugged-in-session` or `plugged-in-agent`
/// over `seat.sock`.
pub(crate) fn dispatch_command(
    session: &ScreenShareHandle,
    seat_client: Option<&UnixSeatClient>,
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
        SessionCommand::SetVirtualDisplay(active) => {
            session.send(plugged_in_session::SessionCommand::SetVirtualDisplay(
                active,
            ));
        }
        SessionCommand::DumpFlightRecorder { path, reason } => {
            session.dump_flight_recorder(path, reason);
        }
        SessionCommand::Shutdown => {
            session.shutdown();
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
