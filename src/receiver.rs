//! Background QUIC Control+Media session runtime for `plugged-in-desktop`:
//! - Viewer RX (`--listen`): zero-copy `FrameReassembler::push_datagram_bytes`, 120 Hz `PICR`
//!   hardware cursor demux, real-AU frame #0 `RDY0` warm-up, periodic/immediate `VideoAck`
//!   feedback (`VACK`), bounded pairing timeout + peer IP verification, and viewer-to-host
//!   32-byte `InputEvent` forwarding with ungated 3x redundant `ReleaseAll`.
//! - Host TX (`--host <peer> --source display|virtual|synthetic`): dedicated blocking capture &
//!   hardware HEVC encode OS thread feeding a bounded channel into the async QUIC sender
//!   (unified backpressure on macOS and Linux), `LiveVideoAbr` (`VirtualAbrV4`) live bitrate &
//!   recovery IDR, real 120 Hz cursor sampling (`PICR`), and host-side `InputEvent` injection
//!   with guaranteed `release_all()` on disconnect/exit.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use plugged_in_desktop_surface::RuneVideoBridge;
use plugged_in_media::{
    ColorMatrix, CursorDatagram, CursorDatagramFilter, EncodedFrame, FrameReassembler,
    LiveVideoAbr, PixelFormat, SliceConfig, now_monotonic_us, slice_encoded_frame_cb,
};
use plugged_in_platform::{BufferProfile, InputInjector, ModifierPolicy, NoopInjector};
use plugged_in_protocol::{
    ControlMessage, INPUT_EVENT_WIRE_LEN, InputEvent, InputKind, ReceiverKeyState, VideoAckData,
};
use plugged_in_transport::{
    PathKind, PeerSession, QuicPeer, SessionRole, TrafficClass, discover_tailscale,
};
use rune::{AppHandle, NativeSurface};

use crate::state::{
    ConnectionStatus, HostSourceMode, OnboardingState, SessionCommand, SessionHandle,
    TransportBadge, ViewerState,
};

const MAGIC_CLKP: [u8; 4] = *b"CLKP";
const MAGIC_CLKR: [u8; 4] = *b"CLKR";
const MAGIC_SYNC: [u8; 4] = *b"SYNC";
const MAGIC_RDY0: [u8; 4] = *b"RDY0";
const MAGIC_VACK: [u8; 4] = *b"VACK";
const MAX_HOLD_US: u32 = 10_000_000;

/// Configuration for the background `plugged-in-desktop` session runtime.
#[derive(Debug, Clone)]
pub(crate) struct SessionConfig {
    pub(crate) listen_addr: SocketAddr,
    pub(crate) host_target: Option<SocketAddr>,
    pub(crate) host_source: HostSourceMode,
}

/// Spawn the background session thread so QUIC, hardware decode/encode, Tailscale discovery,
/// and permission checks never touch the Rune UI thread.
pub(crate) fn spawn_session(
    cfg: SessionConfig,
    surface: NativeSurface,
    handle: AppHandle<ViewerState>,
) -> SessionHandle {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<SessionCommand>();
    let sess_handle = SessionHandle::new(cmd_tx);

    let spawn_res = std::thread::Builder::new()
        .name("plugged-in-desktop-session".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            else {
                handle.update(|st, _tx| {
                    st.telemetry.peer_label = "error: failed to start Tokio runtime".into();
                });
                return;
            };
            rt.block_on(run_session(cfg, surface, handle, cmd_rx));
        });
    if let Err(e) = spawn_res {
        let msg = format!("error: failed to spawn session thread: {e}");
        // SessionHandle still works as a no-op channel if spawn fails.
        eprintln!("{msg}");
    }

    sess_handle
}

async fn run_session(
    cfg: SessionConfig,
    surface: NativeSurface,
    handle: AppHandle<ViewerState>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
) {
    let stop = Arc::new(AtomicBool::new(false));
    let shutdown_notify = Arc::new(tokio::sync::Notify::new());

    // Probe Tailscale transport status off the UI thread.
    let ts_handle = handle.clone();
    tokio::spawn(async move {
        let (badge, label) = match discover_tailscale().await {
            Ok(ts) => {
                if let Some(first_peer) = ts.peers.first() {
                    if matches!(
                        first_peer.path,
                        plugged_in_transport::TailscalePath::Relayed { .. }
                    ) {
                        (
                            TransportBadge::DerpRelay,
                            format!("Tailscale DERP Relay ({})", first_peer.host_name),
                        )
                    } else {
                        (
                            TransportBadge::TailscaleDirect,
                            format!("Tailscale Direct P2P ({})", first_peer.host_name),
                        )
                    }
                } else {
                    (
                        TransportBadge::DirectLan,
                        "QUIC Direct LAN (WMM VI/VO)".to_owned(),
                    )
                }
            }
            Err(_) => (
                TransportBadge::DirectLan,
                "QUIC Direct LAN (WMM VI/VO)".to_owned(),
            ),
        };
        ts_handle.update(move |st, _tx| {
            st.telemetry.transport_badge = badge;
            st.telemetry.transport_label = label;
        });
    });

    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel::<InputEvent>();
    let (release_all_tx, release_all_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (force_kf_tx, force_kf_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (host_kf_tx, host_kf_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    // Optional live host stream (`--host <peer> --source display|virtual|synthetic`).
    // QUIC I/O runs async on this multi-thread runtime; blocking capture/encode runs on its own
    // dedicated OS thread feeding a bounded channel so QUIC drivers and VACK handling never stall.
    if let Some(target) = cfg.host_target {
        let host_handle = handle.clone();
        let source = cfg.host_source;
        let host_stop = Arc::clone(&stop);
        tokio::spawn(async move {
            run_host_streamer(target, source, host_handle, host_kf_rx, host_stop).await;
        });
    } else {
        drop(host_kf_rx);
    }

    // Dispatch UI commands off the UI thread.
    let cmd_handle = handle.clone();
    let cmd_stop = Arc::clone(&stop);
    let cmd_shutdown = Arc::clone(&shutdown_notify);
    tokio::spawn(async move {
        #[cfg(target_os = "macos")]
        let mut active_vd: Option<plugged_in_media::macos::MacVirtualDisplay> = None;

        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::ForwardInput(ev) => {
                    let _ = input_tx.send(ev);
                }
                SessionCommand::ReleaseAllNow => {
                    let _ = release_all_tx.send(());
                }
                SessionCommand::ForceKeyframe => {
                    let _ = force_kf_tx.send(());
                    let _ = host_kf_tx.send(());
                }
                SessionCommand::RequestFocus(owner) => {
                    cmd_handle.update(move |st, _tx| {
                        let mut snap = (*st.engine_snapshot).clone();
                        snap.focus = owner;
                        st.engine_snapshot = Arc::new(snap);
                    });
                }
                SessionCommand::SetVirtualDisplay(active) => {
                    #[cfg(target_os = "macos")]
                    {
                        if active {
                            if active_vd.is_none() {
                                match plugged_in_media::macos::MacVirtualDisplay::new(
                                    plugged_in_media::macos::VirtualDisplayConfig {
                                        width: 1920,
                                        height: 1080,
                                        refresh_hz: 60.0,
                                        hi_dpi: false,
                                        name: "Plugged-In Virtual Display".into(),
                                        serial_num: 1,
                                    },
                                ) {
                                    Ok(vd) => {
                                        active_vd = Some(vd);
                                        cmd_handle.update(|st, _tx| {
                                            st.topology.virtual_display_active = true;
                                            st.notice = Some(
                                                "macOS CGVirtualDisplay attached (1920x1080@60)".into(),
                                            );
                                        });
                                    }
                                    Err(e) => {
                                        let msg = format!("Virtual display error: {e}");
                                        cmd_handle.update(move |st, _tx| {
                                            st.topology.virtual_display_active = false;
                                            st.notice = Some(msg);
                                        });
                                    }
                                }
                            }
                        } else {
                            active_vd = None;
                            cmd_handle.update(|st, _tx| {
                                st.topology.virtual_display_active = false;
                                st.notice = Some("Virtual display detached".into());
                            });
                        }
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        cmd_handle.update(move |st, _tx| {
                            st.topology.virtual_display_active = active;
                            st.notice = Some(if active {
                                "Launch with --source virtual to request a Linux Wayland virtual display"
                                    .into()
                            } else {
                                "Virtual display detached".into()
                            });
                        });
                    }
                }
                SessionCommand::SetHostSource(mode) => {
                    cmd_handle.update(move |st, _tx| {
                        st.host_source = mode;
                        if st.host_streaming {
                            st.notice = Some(format!(
                                "Source set to {}; restart --host session to rebind capturer",
                                mode.label()
                            ));
                        }
                    });
                }
                SessionCommand::RequestScreenCapturePrompt => {
                    #[cfg(target_os = "macos")]
                    {
                        let _ = plugged_in_media::macos::preflight_screen_capture(
                            plugged_in_media::macos::MacCaptureConfig::default(),
                        );
                    }
                    let fresh = OnboardingState::probe_live();
                    cmd_handle.update(move |st, _tx| {
                        st.onboarding = fresh;
                    });
                }
                SessionCommand::RefreshPermissions => {
                    let fresh = OnboardingState::probe_live();
                    cmd_handle.update(move |st, _tx| {
                        st.onboarding = fresh;
                    });
                }
                SessionCommand::Shutdown => {
                    let _ = release_all_tx.send(());
                    cmd_stop.store(true, Ordering::SeqCst);
                    cmd_shutdown.notify_waiters();
                    break;
                }
            }
        }
    });

    run_receiver_loop(
        cfg.listen_addr,
        surface,
        handle,
        input_rx,
        release_all_rx,
        force_kf_rx,
        stop,
        shutdown_notify,
    )
    .await;
}

fn encode_vack_datagram(ack: &VideoAckData) -> Option<Bytes> {
    let payload = ControlMessage::VideoAck(*ack).to_bytes().ok()?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&MAGIC_VACK);
    out.extend_from_slice(&payload);
    Some(Bytes::from(out))
}

fn send_redundant_release_all(ctrl: &PeerSession) {
    let ts = now_monotonic_us();
    for i in 0..3u64 {
        let ev = InputEvent::new(i, ts, InputKind::ReleaseAll, 0, 0, 0);
        let mut wire = [0u8; INPUT_EVENT_WIRE_LEN];
        ev.encode(&mut wire);
        let _ = ctrl.send_raw_datagram(Bytes::copy_from_slice(&wire));
    }
}

/// Shared backpressured frame slicer + QUIC datagram sender used by BOTH macOS and Linux hosts.
async fn send_encoded_frame_backpressured(
    media_session: &PeerSession,
    frame: &EncodedFrame,
    max_dgram: usize,
    fec_group_size: usize,
) -> Result<(), ()> {
    let mut pending = Vec::new();
    let mut send_failed = false;
    slice_encoded_frame_cb(frame, max_dgram, SliceConfig { fec_group_size }, |slice| {
        if send_failed {
            return;
        }
        if pending.is_empty()
            && media_session.datagram_send_buffer_space() >= slice.len() + 4096
        {
            if media_session.send_raw_datagram(slice).is_err() {
                send_failed = true;
            }
        } else {
            pending.push(slice);
        }
    });
    if send_failed {
        return Err(());
    }
    for slice in pending {
        let wait_deadline = Instant::now() + Duration::from_millis(50);
        while media_session.datagram_send_buffer_space() < slice.len() + 4096 {
            if Instant::now() >= wait_deadline {
                return Err(());
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        if media_session.send_raw_datagram(slice).is_err() {
            return Err(());
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_receiver_loop(
    bind_addr: SocketAddr,
    surface: NativeSurface,
    handle: AppHandle<ViewerState>,
    mut input_rx: tokio::sync::mpsc::UnboundedReceiver<InputEvent>,
    mut release_all_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    mut force_kf_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    stop: Arc<AtomicBool>,
    shutdown_notify: Arc<tokio::sync::Notify>,
) {
    if bind_addr.port() == u16::MAX {
        handle.update(|st, _tx| {
            st.telemetry.peer_label = "error: listen port 65535 cannot allocate media port +1".into();
        });
        return;
    }
    let media_addr = SocketAddr::new(bind_addr.ip(), bind_addr.port() + 1);

    #[cfg(target_os = "linux")]
    let mut bridge = RuneVideoBridge::new()
        .await
        .unwrap_or_else(|_| RuneVideoBridge::without_wgpu());
    #[cfg(not(target_os = "linux"))]
    let mut bridge = RuneVideoBridge::without_wgpu();

    let gpu_label = bridge.gpu_adapter_label();
    handle.update({
        let gpu_label = gpu_label.clone();
        move |st, _tx| {
            st.telemetry.gpu_label = gpu_label;
        }
    });

    let ctrl_peer = match QuicPeer::bind_with_options(
        bind_addr,
        PathKind::DirectLan,
        TrafficClass::InteractiveVoice,
        BufferProfile::Input,
    ) {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("bind error ({bind_addr}): {e}");
            handle.update(move |st, _tx| st.telemetry.peer_label = msg);
            return;
        }
    };
    let media_peer = match QuicPeer::bind_with_options(
        media_addr,
        PathKind::DirectLan,
        TrafficClass::InteractiveVideo,
        BufferProfile::Media,
    ) {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("media bind error ({media_addr}): {e}");
            handle.update(move |st, _tx| st.telemetry.peer_label = msg);
            return;
        }
    };

    while !stop.load(Ordering::Relaxed) {
        let ctrl_session = tokio::select! {
            _ = shutdown_notify.notified() => break,
            res = ctrl_peer.accept() => match res {
                Ok(Some(s)) => s,
                Ok(None) => break,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            }
        };

        // Bound media pairing wait to 5s and verify matching peer IP so a stray control-only
        // client cannot wedge the viewer or cross-pair with another peer.
        let expected_ip = ctrl_session.remote_addr().ip();
        let media_session = tokio::select! {
            _ = shutdown_notify.notified() => break,
            res = tokio::time::timeout(Duration::from_secs(5), media_peer.accept()) => match res {
                Ok(Ok(Some(s))) if s.remote_addr().ip() == expected_ip => s,
                Ok(Ok(Some(_))) => {
                    continue;
                }
                Ok(Ok(None)) => break,
                Ok(Err(_)) | Err(_) => {
                    continue;
                }
            }
        };

        let peer_addr = media_session.remote_addr().to_string();
        handle.update({
            let peer_addr = peer_addr.clone();
            move |st, _tx| {
                st.status = ConnectionStatus::Live;
                st.telemetry.peer_label = peer_addr;
                let mut snap = (*st.engine_snapshot).clone();
                snap.running = true;
                snap.peer_connected = true;
                st.engine_snapshot = Arc::new(snap);
            }
        });

        let ctrl_for_ack = ctrl_session.clone();
        let ctrl_for_input = ctrl_session.clone();
        let rtt_handle = handle.clone();
        let ctrl_task = tokio::spawn(async move {
            while let Ok(dgram) = ctrl_session.recv_raw_datagram().await {
                if dgram.len() >= 12 && dgram[0..4] == MAGIC_CLKP {
                    let t_rx = now_monotonic_us();
                    let mut reply = [0u8; 20];
                    reply[0..4].copy_from_slice(&MAGIC_CLKR);
                    reply[4..12].copy_from_slice(&dgram[4..12]);
                    reply[12..20].copy_from_slice(&t_rx.to_le_bytes());
                    let _ = ctrl_session.send_raw_datagram(Bytes::copy_from_slice(&reply));
                } else if dgram.len() >= 20 && dgram[0..4] == MAGIC_CLKR {
                    let t_sent = u64::from_le_bytes(dgram[4..12].try_into().unwrap_or([0; 8]));
                    let rtt_ms = now_monotonic_us().saturating_sub(t_sent) as f64 / 1000.0;
                    if rtt_ms.is_finite() && rtt_ms < 5_000.0 {
                        rtt_handle.update(move |st, _tx| {
                            st.telemetry.rtt_ms = rtt_ms;
                        });
                    }
                } else if dgram.len() >= 16 && dgram[0..4] == MAGIC_SYNC {
                    let _ = ctrl_session.send_raw_datagram(Bytes::copy_from_slice(&MAGIC_SYNC));
                }
            }
        });

        let mut reassembler = FrameReassembler::new(6);
        let mut cursor_filter = CursorDatagramFilter::default();
        #[cfg(target_os = "macos")]
        let mut decoder = plugged_in_media::macos::MacHevcDecoder::with_format(
            PixelFormat::Nv12,
            ColorMatrix::Bt709Full,
        );
        #[cfg(target_os = "linux")]
        let dec_notify = Arc::new(tokio::sync::Notify::new());
        #[cfg(target_os = "linux")]
        let mut decoder: Option<plugged_in_media::linux::LinuxVaapiHevcDecoder> = None;
        #[cfg(target_os = "linux")]
        let mut decoder_dims: Option<(u32, u32)> = None;
        #[cfg(target_os = "linux")]
        let mut decoder_error: Option<String> = None;

        let mut frames_rendered: u64 = 0;
        let mut win_frames: u64 = 0;
        let mut win_bytes: u64 = 0;
        let mut prev_fec_recovered: u64 = 0;
        let mut prev_presented: u64 = surface.counts().1;
        let mut last_hud = Instant::now();
        let mut hud_tick = tokio::time::interval(Duration::from_millis(250));
        let mut ack_tick = tokio::time::interval(Duration::from_millis(50));
        let mut ack_seq: u32 = 0;
        let mut last_decoded_frame: u32 = 0;
        let mut last_presented_frame: u32 = 0;
        let mut last_probe_ts_us: u64 = 0;
        let mut last_probe_rx_us: u64 = 0;
        let mut last_dec_ms = 0.0f64;
        let mut last_gpu_ms = 0.0f64;
        let mut last_zero_copy = false;
        let mut last_nv12_renderer = false;
        let mut last_dims = (1920u32, 1080u32);
        let mut manual_keyframe_req = false;
        let mut pending_cursor: Option<CursorDatagram> = None;

        loop {
            #[cfg(target_os = "linux")]
            {
                tokio::select! {
                    _ = shutdown_notify.notified() => {
                        send_redundant_release_all(&ctrl_for_input);
                        break;
                    }
                    Some(()) = release_all_rx.recv() => {
                        send_redundant_release_all(&ctrl_for_input);
                    }
                    Some(ev) = input_rx.recv() => {
                        let mut wire = [0u8; INPUT_EVENT_WIRE_LEN];
                        ev.encode(&mut wire);
                        let _ = ctrl_for_input.send_raw_datagram(Bytes::copy_from_slice(&wire));
                    }
                    Some(()) = force_kf_rx.recv() => {
                        manual_keyframe_req = true;
                        reassembler.mark_decode_error();
                    }
                    _ = ack_tick.tick() => {
                        if let Some(pkt) = pending_cursor.take() {
                            handle.update(move |st, _tx| {
                                st.cursor.visible = pkt.visible;
                                st.cursor.norm_x = pkt.norm_x();
                                st.cursor.norm_y = pkt.norm_y();
                                st.cursor.shape_id = pkt.shape_id;
                                st.cursor.seq = pkt.seq;
                            });
                        }
                        let stats = reassembler.stats();
                        let needs_kf = reassembler.needs_keyframe() || manual_keyframe_req;
                        manual_keyframe_req = false;
                        if last_probe_rx_us == 0 && !needs_kf {
                            continue;
                        }
                        ack_seq = ack_seq.wrapping_add(1);
                        let hold_us = if last_probe_rx_us > 0 {
                            now_monotonic_us()
                                .saturating_sub(last_probe_rx_us)
                                .min(u64::from(MAX_HOLD_US)) as u32
                        } else {
                            0
                        };
                        let ack = VideoAckData {
                            stream_gen: 1,
                            ack_seq,
                            last_decoded_frame,
                            last_presented_frame,
                            frames_fec_recovered: stats.frames_fec_recovered as u32,
                            frames_dropped: stats.frames_dropped_incomplete as u32,
                            needs_keyframe: needs_kf,
                            echo_probe_us: last_probe_ts_us,
                            receiver_hold_us: hold_us,
                            active_bitrate_kbps: ((win_bytes as f64 * 8.0) / last_hud.elapsed().as_secs_f64().max(0.05) / 1000.0) as u32,
                        };
                        if let Some(pkt) = encode_vack_datagram(&ack) {
                            let _ = ctrl_for_ack.send_raw_datagram(pkt);
                        }
                    }
                    _ = hud_tick.tick() => {
                        let mut ping = [0u8; 12];
                        ping[0..4].copy_from_slice(&MAGIC_CLKP);
                        ping[4..12].copy_from_slice(&now_monotonic_us().to_le_bytes());
                        let _ = ctrl_for_ack.send_raw_datagram(Bytes::copy_from_slice(&ping));

                        let dt = last_hud.elapsed().as_secs_f64().max(1e-3);
                        let presented_now = surface.counts().1;
                        let presented_delta = presented_now.saturating_sub(prev_presented);
                        prev_presented = presented_now;
                        let fps = if presented_delta > 0 {
                            presented_delta as f64 / dt
                        } else {
                            win_frames as f64 / dt
                        };
                        let mbps = (win_bytes as f64 * 8.0) / (dt * 1_000_000.0);
                        let stats = reassembler.stats();
                        let needs_kf = reassembler.needs_keyframe();
                        let fec_delta = stats.frames_fec_recovered.saturating_sub(prev_fec_recovered);
                        prev_fec_recovered = stats.frames_fec_recovered;
                        let dec_err = decoder_error.clone();
                        let status = if dec_err.is_some() {
                            ConnectionStatus::Degraded
                        } else if win_frames == 0 && win_bytes == 0 {
                            ConnectionStatus::IdleSkipping
                        } else if fec_delta > 0 || needs_kf {
                            ConnectionStatus::Degraded
                        } else {
                            ConnectionStatus::Live
                        };
                        handle.update(move |st, _tx| {
                            st.status = status;
                            if let Some(err) = dec_err {
                                st.notice = Some(err);
                            }
                            st.telemetry.width = last_dims.0;
                            st.telemetry.height = last_dims.1;
                            st.telemetry.fps = fps;
                            st.telemetry.bitrate_mbps = mbps;
                            st.telemetry.decode_ms = last_dec_ms;
                            st.telemetry.gpu_ms = last_gpu_ms;
                            st.telemetry.zero_copy = last_zero_copy;
                            st.telemetry.used_nv12_renderer = last_nv12_renderer;
                            st.telemetry.frames_rendered = frames_rendered;
                            st.telemetry.fec_recovered = stats.frames_fec_recovered;
                            st.telemetry.needs_keyframe = needs_kf;
                        });
                        win_frames = 0;
                        win_bytes = 0;
                        last_hud = Instant::now();
                    }
                    _ = dec_notify.notified() => {
                        if let Some(ref dec) = decoder {
                            while let Some(Ok(decoded)) = dec.try_recv() {
                                let vf = decoded.frame;
                                if vf.frame_id == 0 {
                                    let _ = bridge.push_frame(&surface, &vf);
                                    let _ = ctrl_for_ack.send_raw_datagram(Bytes::copy_from_slice(&MAGIC_RDY0));
                                    dec.recycle_frame(vf);
                                    continue;
                                }
                                last_decoded_frame = vf.frame_id;
                                last_dec_ms = vf.decode_done_us.saturating_sub(decoded.reasm_done_us) as f64 / 1000.0;
                                last_dims = (vf.width, vf.height);
                                if let Ok(push_res) = bridge.push_frame(&surface, &vf) {
                                    last_presented_frame = vf.frame_id;
                                    frames_rendered += 1;
                                    win_frames += 1;
                                    last_zero_copy = push_res.used_zero_copy;
                                    last_nv12_renderer = push_res.used_nv12_renderer;
                                    if let Some(gt) = push_res.gpu_timing {
                                        last_gpu_ms = gt.gpu_done_us as f64 / 1000.0;
                                    }
                                }
                                dec.recycle_frame(vf);
                            }
                        }
                    }
                    res = media_session.recv_raw_datagram() => {
                        let Ok(dgram) = res else { break };
                        if let Some(pkt) = CursorDatagram::decode(&dgram) {
                            if cursor_filter.accept(pkt) {
                                pending_cursor = Some(pkt);
                            }
                            continue;
                        }
                        win_bytes += dgram.len() as u64;
                        if let Ok(Some(encoded)) = reassembler.push_datagram_bytes(dgram) {
                            last_probe_ts_us = encoded.capture_ts_us;
                            last_probe_rx_us = now_monotonic_us();
                            let dims = (encoded.width.max(16), encoded.height.max(16));
                            if decoder_dims != Some(dims) {
                                let cb = Arc::clone(&dec_notify);
                                match plugged_in_media::linux::LinuxVaapiHevcDecoder::new(
                                    dims.0,
                                    dims.1,
                                    ColorMatrix::Bt709Full,
                                ) {
                                    Ok(d) => {
                                        decoder = Some(d.with_on_frame(Arc::new(move || cb.notify_one())));
                                        decoder_dims = Some(dims);
                                        decoder_error = None;
                                    }
                                    Err(e) => {
                                        decoder = None;
                                        decoder_dims = None;
                                        decoder_error = Some(format!(
                                            "VA-API HEVC decoder failed ({}x{}): {e}",
                                            dims.0, dims.1
                                        ));
                                    }
                                }
                            }
                            if let Some(ref mut dec) = decoder
                                && dec.submit(&encoded, last_probe_rx_us).is_err()
                            {
                                reassembler.mark_decode_error();
                            }
                        }
                    }
                }
            }

            #[cfg(not(target_os = "linux"))]
            {
                tokio::select! {
                    _ = shutdown_notify.notified() => {
                        send_redundant_release_all(&ctrl_for_input);
                        break;
                    }
                    Some(()) = release_all_rx.recv() => {
                        send_redundant_release_all(&ctrl_for_input);
                    }
                    Some(ev) = input_rx.recv() => {
                        let mut wire = [0u8; INPUT_EVENT_WIRE_LEN];
                        ev.encode(&mut wire);
                        let _ = ctrl_for_input.send_raw_datagram(Bytes::copy_from_slice(&wire));
                    }
                    Some(()) = force_kf_rx.recv() => {
                        manual_keyframe_req = true;
                        reassembler.mark_decode_error();
                    }
                    _ = ack_tick.tick() => {
                        if let Some(pkt) = pending_cursor.take() {
                            handle.update(move |st, _tx| {
                                st.cursor.visible = pkt.visible;
                                st.cursor.norm_x = pkt.norm_x();
                                st.cursor.norm_y = pkt.norm_y();
                                st.cursor.shape_id = pkt.shape_id;
                                st.cursor.seq = pkt.seq;
                            });
                        }
                        let stats = reassembler.stats();
                        let needs_kf = reassembler.needs_keyframe() || manual_keyframe_req;
                        manual_keyframe_req = false;
                        if last_probe_rx_us == 0 && !needs_kf {
                            continue;
                        }
                        ack_seq = ack_seq.wrapping_add(1);
                        let hold_us = if last_probe_rx_us > 0 {
                            now_monotonic_us()
                                .saturating_sub(last_probe_rx_us)
                                .min(u64::from(MAX_HOLD_US)) as u32
                        } else {
                            0
                        };
                        let ack = VideoAckData {
                            stream_gen: 1,
                            ack_seq,
                            last_decoded_frame,
                            last_presented_frame,
                            frames_fec_recovered: stats.frames_fec_recovered as u32,
                            frames_dropped: stats.frames_dropped_incomplete as u32,
                            needs_keyframe: needs_kf,
                            echo_probe_us: last_probe_ts_us,
                            receiver_hold_us: hold_us,
                            active_bitrate_kbps: ((win_bytes as f64 * 8.0) / last_hud.elapsed().as_secs_f64().max(0.05) / 1000.0) as u32,
                        };
                        if let Some(pkt) = encode_vack_datagram(&ack) {
                            let _ = ctrl_for_ack.send_raw_datagram(pkt);
                        }
                    }
                    _ = hud_tick.tick() => {
                        let mut ping = [0u8; 12];
                        ping[0..4].copy_from_slice(&MAGIC_CLKP);
                        ping[4..12].copy_from_slice(&now_monotonic_us().to_le_bytes());
                        let _ = ctrl_for_ack.send_raw_datagram(Bytes::copy_from_slice(&ping));

                        let dt = last_hud.elapsed().as_secs_f64().max(1e-3);
                        let presented_now = surface.counts().1;
                        let presented_delta = presented_now.saturating_sub(prev_presented);
                        prev_presented = presented_now;
                        let fps = if presented_delta > 0 {
                            presented_delta as f64 / dt
                        } else {
                            win_frames as f64 / dt
                        };
                        let mbps = (win_bytes as f64 * 8.0) / (dt * 1_000_000.0);
                        let stats = reassembler.stats();
                        let needs_kf = reassembler.needs_keyframe();
                        let fec_delta = stats.frames_fec_recovered.saturating_sub(prev_fec_recovered);
                        prev_fec_recovered = stats.frames_fec_recovered;
                        let status = if win_frames == 0 && win_bytes == 0 {
                            ConnectionStatus::IdleSkipping
                        } else if fec_delta > 0 || needs_kf {
                            ConnectionStatus::Degraded
                        } else {
                            ConnectionStatus::Live
                        };
                        handle.update(move |st, _tx| {
                            st.status = status;
                            st.telemetry.width = last_dims.0;
                            st.telemetry.height = last_dims.1;
                            st.telemetry.fps = fps;
                            st.telemetry.bitrate_mbps = mbps;
                            st.telemetry.decode_ms = last_dec_ms;
                            st.telemetry.gpu_ms = last_gpu_ms;
                            st.telemetry.zero_copy = last_zero_copy;
                            st.telemetry.used_nv12_renderer = last_nv12_renderer;
                            st.telemetry.frames_rendered = frames_rendered;
                            st.telemetry.fec_recovered = stats.frames_fec_recovered;
                            st.telemetry.needs_keyframe = needs_kf;
                        });
                        win_frames = 0;
                        win_bytes = 0;
                        last_hud = Instant::now();
                    }
                    res = media_session.recv_raw_datagram() => {
                        let Ok(dgram) = res else { break };
                        if let Some(pkt) = CursorDatagram::decode(&dgram) {
                            if cursor_filter.accept(pkt) {
                                pending_cursor = Some(pkt);
                            }
                            continue;
                        }
                        win_bytes += dgram.len() as u64;
                        let Ok(Some(encoded)) = reassembler.push_datagram_bytes(dgram) else {
                            continue;
                        };
                        let reasm_us = now_monotonic_us();
                        last_probe_ts_us = encoded.capture_ts_us;
                        last_probe_rx_us = reasm_us;
                        #[cfg(target_os = "macos")]
                        match decoder.decode(&encoded) {
                            Ok(vf) => {
                                if vf.frame_id == 0 {
                                    let _ = bridge.push_frame(&surface, &vf);
                                    let _ = ctrl_for_ack.send_raw_datagram(Bytes::copy_from_slice(&MAGIC_RDY0));
                                    continue;
                                }
                                last_decoded_frame = vf.frame_id;
                                last_dec_ms = vf.decode_done_us.saturating_sub(reasm_us) as f64 / 1000.0;
                                last_dims = (vf.width, vf.height);
                                if let Ok(push_res) = bridge.push_frame(&surface, &vf) {
                                    last_presented_frame = vf.frame_id;
                                    frames_rendered += 1;
                                    win_frames += 1;
                                    last_zero_copy = push_res.used_zero_copy;
                                    last_nv12_renderer = push_res.used_nv12_renderer;
                                    if let Some(gt) = push_res.gpu_timing {
                                        last_gpu_ms = gt.gpu_done_us as f64 / 1000.0;
                                    }
                                }
                            }
                            Err(_) => {
                                reassembler.mark_decode_error();
                            }
                        }
                    }
                }
            }
        }

        send_redundant_release_all(&ctrl_for_input);
        ctrl_task.abort();
        handle.update(move |st, _tx| {
            st.status = ConnectionStatus::Waiting;
            st.cursor.visible = false;
            st.telemetry.fps = 0.0;
            st.telemetry.bitrate_mbps = 0.0;
            st.telemetry.rtt_ms = 0.0;
            st.telemetry.peer_label = format!("listening on {bind_addr}");
            let mut snap = (*st.engine_snapshot).clone();
            snap.peer_connected = false;
            snap.focus = plugged_in_core::FocusOwner::Local;
            st.engine_snapshot = Arc::new(snap);
        });
    }
}

fn report_host_exit(handle: &AppHandle<ViewerState>, msg: String) {
    handle.update(move |st, _tx| {
        st.host_streaming = false;
        st.host_status = Some(msg.clone());
        st.notice = Some(msg);
    });
}

/// Live host streamer (`--host <peer> --source display|virtual|synthetic`):
/// - Runs QUIC I/O, VACK ABR feedback, host-side `InputEvent` injection, and 120 Hz real cursor
///   sampling asynchronously on the multi-thread runtime.
/// - Offloads blocking screen capture & hardware HEVC encoding to a dedicated OS thread feeding
///   a bounded channel (`cap = 2`) into `send_encoded_frame_backpressured`.
async fn run_host_streamer(
    target_ctrl: SocketAddr,
    source: HostSourceMode,
    handle: AppHandle<ViewerState>,
    mut host_kf_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    stop: Arc<AtomicBool>,
) {
    if target_ctrl.port() == u16::MAX {
        report_host_exit(
            &handle,
            "Host stopped: --host port 65535 cannot allocate media port +1".into(),
        );
        return;
    }
    let target_media = SocketAddr::new(target_ctrl.ip(), target_ctrl.port() + 1);
    let Ok(bind_any) = "0.0.0.0:0".parse::<SocketAddr>() else {
        report_host_exit(&handle, "Host stopped: failed to parse local bind address".into());
        return;
    };
    let ctrl_peer = match QuicPeer::bind_with_options(
        bind_any,
        PathKind::DirectLan,
        TrafficClass::InteractiveVoice,
        BufferProfile::Input,
    ) {
        Ok(p) => p,
        Err(e) => {
            report_host_exit(&handle, format!("Host stopped: control bind failed ({e})"));
            return;
        }
    };
    let media_peer = match QuicPeer::bind_with_options(
        bind_any,
        PathKind::DirectLan,
        TrafficClass::InteractiveVideo,
        BufferProfile::Media,
    ) {
        Ok(p) => p,
        Err(e) => {
            report_host_exit(&handle, format!("Host stopped: media bind failed ({e})"));
            return;
        }
    };

    let ctrl_session = match ctrl_peer
        .connect_with_role(target_ctrl, PathKind::DirectLan, SessionRole::Input)
        .await
    {
        Ok(s) => s,
        Err(e) => {
            report_host_exit(
                &handle,
                format!("Host stopped: control connect to {target_ctrl} failed ({e})"),
            );
            return;
        }
    };
    let media_session = match media_peer
        .connect_with_role(target_media, PathKind::DirectLan, SessionRole::Media)
        .await
    {
        Ok(s) => s,
        Err(e) => {
            report_host_exit(
                &handle,
                format!("Host stopped: media connect to {target_media} failed ({e})"),
            );
            return;
        }
    };
    let max_dgram = media_session.max_datagram_size().unwrap_or(1162);

    handle.update({
        let src_label = source.label().to_owned();
        move |st, _tx| {
            st.host_streaming = true;
            st.host_status = Some(format!("Host streamer active -> {target_ctrl} ({src_label})"));
        }
    });

    let abr = Arc::new(std::sync::Mutex::new(LiveVideoAbr::new(
        1, 20_000, 750, 35_000,
    )));
    let manual_kf_flag = Arc::new(AtomicBool::new(false));
    let host_stop = Arc::new(AtomicBool::new(false));

    // Forward manual keyframe requests from UI into the capture/encode thread.
    let kf_flag_fwd = Arc::clone(&manual_kf_flag);
    let kf_task = tokio::spawn(async move {
        while host_kf_rx.recv().await.is_some() {
            kf_flag_fwd.store(true, Ordering::SeqCst);
        }
    });

    // Host control receiver: handles VACK ABR feedback, CLKP RTT replies, AND real 32-byte
    // InputEvent injection with guaranteed `release_all()` on disconnect/exit.
    let abr_rx = Arc::clone(&abr);
    let ctrl_watch = ctrl_session.clone();
    let ctrl_ui_handle = handle.clone();
    let ack_task = tokio::spawn(async move {
        let mut injector: Box<dyn InputInjector> =
            match plugged_in_platform::native_injector(ModifierPolicy::Physical) {
                Ok(inj) => inj,
                Err(e) => {
                    let msg = format!(
                        "Host input injection unavailable ({e}); continuing video-only with NoopInjector"
                    );
                    ctrl_ui_handle.update(move |st, _tx| {
                        st.notice = Some(msg);
                    });
                    Box::new(NoopInjector)
                }
            };
        let mut key_state = ReceiverKeyState::default();
        let mut injected_count: u64 = 0;

        while let Ok(dgram) = ctrl_watch.recv_raw_datagram().await {
            if dgram.len() >= 12 && dgram[0..4] == MAGIC_CLKP {
                let t_rx = now_monotonic_us();
                let mut reply = [0u8; 20];
                reply[0..4].copy_from_slice(&MAGIC_CLKR);
                reply[4..12].copy_from_slice(&dgram[4..12]);
                reply[12..20].copy_from_slice(&t_rx.to_le_bytes());
                let _ = ctrl_watch.send_raw_datagram(Bytes::copy_from_slice(&reply));
            } else if dgram.len() > 4
                && dgram[0..4] == MAGIC_VACK
                && let Ok(ControlMessage::VideoAck(ack)) = ControlMessage::from_bytes(&dgram[4..])
                && let Ok(mut a) = abr_rx.lock()
            {
                let _ = a.on_video_ack(
                    now_monotonic_us(),
                    ack.stream_gen,
                    ack.ack_seq,
                    ack.last_decoded_frame,
                    ack.frames_fec_recovered,
                    ack.frames_dropped,
                    ack.needs_keyframe,
                    ack.echo_probe_us,
                    ack.receiver_hold_us,
                );
            } else if dgram.len() == INPUT_EVENT_WIRE_LEN
                && let Some(ev) = InputEvent::decode(&dgram)
            {
                if ev.kind == InputKind::ReleaseAll {
                    let _ = injector.release_all(&mut key_state);
                } else {
                    let rx_us = now_monotonic_us();
                    let should_inject = match ev.kind {
                        InputKind::KeyDown => {
                            key_state.on_key_down(ev.code as u8, rx_us).is_some()
                        }
                        InputKind::KeyUp => key_state.on_key_up(ev.code as u8, rx_us).is_some(),
                        InputKind::MouseButton => {
                            key_state.on_button(ev.code as u8, ev.val_a != 0, rx_us).is_some()
                        }
                        _ => true,
                    };
                    if should_inject {
                        let _ = injector.inject(&ev);
                        injected_count = injected_count.saturating_add(1);
                    }
                    if injected_count.is_multiple_of(32) {
                        let count = injected_count;
                        ctrl_ui_handle.update(move |st, _tx| {
                            let mut snap = (*st.engine_snapshot).clone();
                            snap.events_injected = count;
                            st.engine_snapshot = Arc::new(snap);
                        });
                    }
                }
            }
        }
        // Safety invariant: always release all held keys/buttons when control link closes!
        let _ = injector.release_all(&mut key_state);
    });

    // Real 120 Hz hardware cursor sampler on macOS (independent of video frame rate/idle).
    #[cfg(target_os = "macos")]
    let cursor_task = {
        let cur_media = media_session.clone();
        let cur_stop = Arc::clone(&host_stop);
        let global_stop = Arc::clone(&stop);
        tokio::spawn(async move {
            let mut cursor_seq: u32 = 0;
            let mut last_sent: Option<(u16, u16, bool)> = None;
            let mut tick = tokio::time::interval(Duration::from_micros(8_333));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while !cur_stop.load(Ordering::Relaxed) && !global_stop.load(Ordering::Relaxed) {
                tick.tick().await;
                let bounds = plugged_in_platform::macos::main_display_bounds();
                let Some((cx, cy)) = plugged_in_platform::macos::current_cursor_pos() else {
                    continue;
                };
                if bounds.width <= 1.0 || bounds.height <= 1.0 {
                    continue;
                }
                let nx = ((cx - bounds.x) / bounds.width).clamp(0.0, 1.0) as f32;
                let ny = ((cy - bounds.y) / bounds.height).clamp(0.0, 1.0) as f32;
                let visible = plugged_in_platform::macos::is_cursor_visible();
                let qx = (nx * 65535.0).round() as u16;
                let qy = (ny * 65535.0).round() as u16;
                if last_sent == Some((qx, qy, visible)) {
                    continue;
                }
                last_sent = Some((qx, qy, visible));
                cursor_seq = cursor_seq.wrapping_add(1);
                let pkt =
                    CursorDatagram::from_norm(1, 1, cursor_seq, 1, visible, nx, ny).encode();
                if cur_media
                    .send_raw_datagram(Bytes::copy_from_slice(&pkt))
                    .is_err()
                {
                    break;
                }
            }
        })
    };

    // Bounded channel decoupling blocking capture+encode thread from async QUIC media sender.
    let (frame_tx, mut frame_rx) = tokio::sync::mpsc::channel::<(EncodedFrame, usize)>(2);
    let enc_abr = Arc::clone(&abr);
    let enc_kf = Arc::clone(&manual_kf_flag);
    let enc_stop = Arc::clone(&host_stop);
    let enc_global_stop = Arc::clone(&stop);
    let enc_handle = handle.clone();

    let enc_thread = std::thread::Builder::new()
        .name("plugged-in-host-encode".into())
        .spawn(move || {
            run_blocking_host_encoder(
                source,
                frame_tx,
                enc_abr,
                enc_kf,
                enc_stop,
                enc_global_stop,
                enc_handle,
            );
        });

    if let Err(e) = enc_thread {
        host_stop.store(true, Ordering::SeqCst);
        ack_task.abort();
        kf_task.abort();
        #[cfg(target_os = "macos")]
        cursor_task.abort();
        report_host_exit(
            &handle,
            format!("Host stopped: failed to spawn encoder thread ({e})"),
        );
        return;
    }

    let mut exit_reason = "Host stream stopped".to_owned();
    while !stop.load(Ordering::Relaxed) {
        if ack_task.is_finished() {
            exit_reason = "Host control channel closed; stopping stream".into();
            break;
        }
        match tokio::time::timeout(Duration::from_millis(100), frame_rx.recv()).await {
            Ok(Some((ef, fec_group))) => {
                let send_us = now_monotonic_us();
                if let Ok(mut a) = abr.lock() {
                    a.note_frame_sent(send_us);
                    if ef.is_keyframe {
                        a.note_keyframe_sent(send_us, ef.frame_id);
                    }
                }
                if send_encoded_frame_backpressured(&media_session, &ef, max_dgram, fec_group)
                    .await
                    .is_err()
                {
                    exit_reason = "Host media send backpressure timeout or disconnect".into();
                    break;
                }
            }
            Ok(None) => {
                exit_reason = "Host encoder thread exited".into();
                break;
            }
            Err(_) => {}
        }
    }

    host_stop.store(true, Ordering::SeqCst);
    ack_task.abort();
    kf_task.abort();
    #[cfg(target_os = "macos")]
    cursor_task.abort();
    report_host_exit(&handle, exit_reason);
}

fn run_blocking_host_encoder(
    source: HostSourceMode,
    frame_tx: tokio::sync::mpsc::Sender<(EncodedFrame, usize)>,
    abr: Arc<std::sync::Mutex<LiveVideoAbr>>,
    manual_kf_flag: Arc<AtomicBool>,
    host_stop: Arc<AtomicBool>,
    global_stop: Arc<AtomicBool>,
    handle: AppHandle<ViewerState>,
) {
    #[cfg(target_os = "macos")]
    {
        use plugged_in_media::macos::{
            MacCaptureConfig, MacHevcEncoder, MacPixelBuffer, MacScreenCapturer, MacVirtualDisplay,
            VirtualDisplayConfig,
        };
        use plugged_in_media::{EncoderConfig, VideoCodec, generate_test_card_with_format};

        let width = 1920u32;
        let height = 1080u32;
        let fps = 60u32;
        let enc_cfg = EncoderConfig {
            width,
            height,
            fps,
            target_bitrate_bps: 20_000_000,
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12,
            matrix: ColorMatrix::Bt709Full,
        };
        let mut encoder = match MacHevcEncoder::new(enc_cfg) {
            Ok(enc) => enc,
            Err(e) => {
                report_host_exit(&handle, format!("macOS VT encoder init failed: {e}"));
                return;
            }
        };

        let _virtual_display = if source == HostSourceMode::Virtual {
            match MacVirtualDisplay::new(VirtualDisplayConfig {
                width,
                height,
                refresh_hz: fps as f64,
                hi_dpi: false,
                name: "Plugged-In Virtual Display".into(),
                serial_num: 1,
            }) {
                Ok(vd) => Some(vd),
                Err(e) => {
                    report_host_exit(&handle, format!("macOS virtual display failed: {e}"));
                    return;
                }
            }
        } else {
            None
        };

        let capturer = if source != HostSourceMode::Synthetic {
            let cap_cfg = MacCaptureConfig {
                display_id: _virtual_display
                    .as_ref()
                    .map(MacVirtualDisplay::display_id),
                width,
                height,
                fps,
                pixel_format: PixelFormat::Nv12,
                matrix: ColorMatrix::Bt709Full,
                shows_cursor: false,
                queue_depth: 4,
            };
            match MacScreenCapturer::start(cap_cfg, None) {
                Ok(cap) => Some(cap),
                Err(e) => {
                    report_host_exit(&handle, format!("macOS ScreenCaptureKit failed: {e}"));
                    return;
                }
            }
        } else {
            None
        };

        // Emit synthetic frame #0 real-AU warm-up so viewer initializes VT session before frame #1.
        let (warm_yuv, _) = generate_test_card_with_format(width, height, 0, PixelFormat::Nv12);
        if let Ok(mut pb) = MacPixelBuffer::new_with_format(
            width,
            height,
            PixelFormat::Nv12,
            ColorMatrix::Bt709Full,
        ) && pb.copy_from_nv12(warm_yuv.planes()).is_ok()
            && let Ok(warm) = encoder.encode_pixel_buffer(&pb, 0, now_monotonic_us(), true)
            && frame_tx.blocking_send((warm, 8)).is_err()
        {
            return;
        }

        let mut frame_id: u32 = 1;
        let frame_period = Duration::from_micros(16_667);

        while !host_stop.load(Ordering::Relaxed) && !global_stop.load(Ordering::Relaxed) {
            let loop_start = Instant::now();
            let manual_kf = manual_kf_flag.swap(false, Ordering::SeqCst);
            let captured_frame = if let Some(ref cap) = capturer {
                cap.recv_timeout(Duration::from_millis(20))
            } else {
                None
            };
            let now_us = now_monotonic_us();
            let is_idle = capturer.is_some() && captured_frame.is_none();
            let action = abr.lock().map(|mut a| a.poll_action(now_us, is_idle)).ok();
            if let Some(act) = action
                && let Some(kbps) = act.set_bitrate_kbps
            {
                let _ = encoder.set_bitrate_kbps(kbps);
                handle.update(move |st, _tx| {
                    st.telemetry.abr_target_kbps = kbps;
                    st.telemetry.fec_group_size = act.fec_group_size;
                });
            }
            let force_kf = frame_id == 1 || manual_kf || action.is_some_and(|a| a.force_keyframe);
            let fec_group = action.map_or(8, |a| a.fec_group_size);

            let encoded = if let Some(captured) = captured_frame {
                encoder
                    .encode_pixel_buffer(&captured.pixel_buffer, frame_id, now_us, force_kf)
                    .ok()
            } else if capturer.is_some() {
                if force_kf
                    && let Some(ref cap) = capturer
                    && let Some(last_pb) = cap.last_complete_frame()
                {
                    encoder
                        .encode_pixel_buffer(&last_pb, frame_id, now_us, true)
                        .ok()
                } else {
                    None
                }
            } else {
                let (yuv, _) =
                    generate_test_card_with_format(width, height, frame_id, PixelFormat::Nv12);
                if let Ok(mut pb) = MacPixelBuffer::new_with_format(
                    width,
                    height,
                    PixelFormat::Nv12,
                    ColorMatrix::Bt709Full,
                ) && pb.copy_from_nv12(yuv.planes()).is_ok()
                {
                    encoder
                        .encode_pixel_buffer(&pb, frame_id, now_us, force_kf)
                        .ok()
                } else {
                    None
                }
            };

            if let Some(ef) = encoded {
                if frame_tx.blocking_send((ef, fec_group)).is_err() {
                    break;
                }
                frame_id = frame_id.wrapping_add(1).max(1);
            }
            if capturer.is_none() {
                let elapsed = loop_start.elapsed();
                if let Some(rem) = frame_period.checked_sub(elapsed) {
                    std::thread::sleep(rem);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        use plugged_in_media::linux::{LinuxEncoderSource, LinuxVaapiHevcEncoder};
        use plugged_in_media::{EncoderConfig, VideoCodec, generate_test_card_with_format};
        use plugged_in_platform::linux::{LinuxScreenCastSession, ScreenCastMode};

        let mut _sc_guard: Option<LinuxScreenCastSession> = None;
        let (width, height, enc_source) = if source != HostSourceMode::Synthetic {
            let mode = if source == HostSourceMode::Virtual {
                ScreenCastMode::Virtual
            } else {
                ScreenCastMode::Monitor
            };
            match LinuxScreenCastSession::start_with_mode(mode, true) {
                Ok(mut sc) => {
                    let (sw, sh) = sc.size();
                    let node_id = sc.node_id();
                    if let Some(fd) = sc.take_pipewire_fd() {
                        _sc_guard = Some(sc);
                        (sw, sh, LinuxEncoderSource::PipeWire { fd, node_id })
                    } else {
                        report_host_exit(&handle, "Linux ScreenCast missing PipeWire FD".into());
                        return;
                    }
                }
                Err(e) => {
                    report_host_exit(&handle, format!("Linux ScreenCast failed: {e}"));
                    return;
                }
            }
        } else {
            (1920, 1080, LinuxEncoderSource::AppSrcNv12)
        };

        let is_pipewire = matches!(enc_source, LinuxEncoderSource::PipeWire { .. });
        let enc_cfg = EncoderConfig {
            width,
            height,
            fps: 60,
            target_bitrate_bps: 20_000_000,
            codec: VideoCodec::Hevc,
            pixel_format: PixelFormat::Nv12,
            matrix: ColorMatrix::Bt709Full,
        };
        let mut encoder = match LinuxVaapiHevcEncoder::new(enc_cfg, enc_source) {
            Ok(enc) => enc,
            Err(e) => {
                report_host_exit(&handle, format!("Linux VA-API encoder init failed: {e}"));
                return;
            }
        };
        if let Ok(Some(warm)) = encoder.prewarm()
            && frame_tx.blocking_send((warm, 8)).is_err()
        {
            return;
        }

        let mut frame_id: u32 = 1;
        let frame_period = Duration::from_micros(16_667);

        while !host_stop.load(Ordering::Relaxed) && !global_stop.load(Ordering::Relaxed) {
            let loop_start = Instant::now();
            let manual_kf = manual_kf_flag.swap(false, Ordering::SeqCst);
            let encoded = if is_pipewire {
                encoder.recv_timeout(Duration::from_millis(20)).and_then(Result::ok)
            } else {
                let (yuv, _) =
                    generate_test_card_with_format(width, height, frame_id, PixelFormat::Nv12);
                encoder
                    .encode_nv12(
                        yuv.planes(),
                        frame_id,
                        now_monotonic_us(),
                        frame_id == 1 || manual_kf,
                    )
                    .ok()
            };
            let now_us = now_monotonic_us();
            let is_idle = is_pipewire && encoded.is_none();
            let action = abr.lock().map(|mut a| a.poll_action(now_us, is_idle)).ok();
            if let Some(act) = action {
                if let Some(kbps) = act.set_bitrate_kbps {
                    let _ = encoder.set_bitrate_kbps(kbps);
                    handle.update(move |st, _tx| {
                        st.telemetry.abr_target_kbps = kbps;
                        st.telemetry.fec_group_size = act.fec_group_size;
                    });
                }
                if act.force_keyframe || manual_kf {
                    let _ = encoder.force_keyframe();
                }
            } else if manual_kf {
                let _ = encoder.force_keyframe();
            }
            let fec_group = action.map_or(8, |a| a.fec_group_size);

            if let Some(ef) = encoded {
                if frame_tx.blocking_send((ef, fec_group)).is_err() {
                    break;
                }
                frame_id = frame_id.wrapping_add(1).max(1);
            }
            if !is_pipewire {
                let elapsed = loop_start.elapsed();
                if let Some(rem) = frame_period.checked_sub(elapsed) {
                    std::thread::sleep(rem);
                }
            }
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (source, frame_tx, abr, manual_kf_flag, host_stop, global_stop);
        report_host_exit(&handle, "Host streaming requires macOS or Linux".into());
    }
}
