//! Background QUIC Control+Media receiver feeding decoded hardware `VideoFrame`s straight
//! into Rune's `NativeSurface` (via `RuneVideoBridge` + `plugged-in-wgpu::Nv12Renderer`) while
//! pushing 4 Hz telemetry snapshots to `AppHandle<ViewerState>`.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::Bytes;
use plugged_in_desktop_surface::RuneVideoBridge;
use plugged_in_media::{ColorMatrix, FrameReassembler, PixelFormat, now_monotonic_us};
use plugged_in_platform::BufferProfile;
use plugged_in_transport::{PathKind, QuicPeer, TrafficClass};
use rune::{AppHandle, NativeSurface};

use crate::state::{ConnectionStatus, ViewerState};

const MAGIC_CLKP: [u8; 4] = *b"CLKP";
const MAGIC_CLKR: [u8; 4] = *b"CLKR";
const MAGIC_SYNC: [u8; 4] = *b"SYNC";

/// Spawn the background QUIC receiver thread so video decoding & `NativeSurface` pushes never
/// block the Rune UI thread.
pub(crate) fn spawn_receiver(
    bind_addr: SocketAddr,
    surface: NativeSurface,
    handle: AppHandle<ViewerState>,
) {
    let _ = std::thread::Builder::new()
        .name("plugged-in-viewer-rx".into())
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
            rt.block_on(run_receiver_loop(bind_addr, surface, handle));
        });
}

async fn run_receiver_loop(
    bind_addr: SocketAddr,
    surface: NativeSurface,
    handle: AppHandle<ViewerState>,
) {
    if bind_addr.port() == u16::MAX {
        handle.update(|st, _tx| {
            st.telemetry.peer_label = "error: listen port 65535 cannot allocate media port +1".into();
        });
        return;
    }
    let media_addr = SocketAddr::new(bind_addr.ip(), bind_addr.port() + 1);

    // On macOS, 8-bit NV12 goes zero-copy directly into Rune's Metal `NativeSurface` without a
    // secondary `wgpu` device; on Linux, initialize `plugged-in-wgpu::Nv12Renderer` for DMA-BUF.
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

    loop {
        let ctrl_session = match ctrl_peer.accept().await {
            Ok(Some(s)) => s,
            Ok(None) => break,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let media_session = match media_peer.accept().await {
            Ok(Some(s)) => s,
            Ok(None) => break,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };

        let peer_addr = media_session.remote_addr().to_string();
        handle.update({
            let peer_addr = peer_addr.clone();
            move |st, _tx| {
                st.status = ConnectionStatus::Live;
                st.telemetry.peer_label = peer_addr;
            }
        });

        let ctrl_task = tokio::spawn(async move {
            while let Ok(dgram) = ctrl_session.recv_raw_datagram().await {
                if dgram.len() >= 12 && dgram[0..4] == MAGIC_CLKP {
                    let t_rx = now_monotonic_us();
                    let mut reply = [0u8; 20];
                    reply[0..4].copy_from_slice(&MAGIC_CLKR);
                    reply[4..12].copy_from_slice(&dgram[4..12]);
                    reply[12..20].copy_from_slice(&t_rx.to_le_bytes());
                    let _ = ctrl_session.send_raw_datagram(Bytes::copy_from_slice(&reply));
                } else if dgram.len() >= 16 && dgram[0..4] == MAGIC_SYNC {
                    let _ = ctrl_session.send_raw_datagram(Bytes::copy_from_slice(&MAGIC_SYNC));
                }
            }
        });

        let mut reassembler = FrameReassembler::new(6);
        #[cfg(target_os = "macos")]
        let mut decoder = plugged_in_media::macos::MacHevcDecoder::with_format(
            PixelFormat::Nv12,
            ColorMatrix::Bt709Full,
        );
        #[cfg(target_os = "linux")]
        let dec_notify = std::sync::Arc::new(tokio::sync::Notify::new());
        #[cfg(target_os = "linux")]
        let mut decoder = {
            let cb = std::sync::Arc::clone(&dec_notify);
            plugged_in_media::linux::LinuxVaapiHevcDecoder::new(
                1920,
                1080,
                ColorMatrix::Bt709Full,
            )
            .ok()
            .map(|d| d.with_on_frame(std::sync::Arc::new(move || cb.notify_one())))
        };

        let mut frames_rendered: u64 = 0;
        let mut win_frames: u64 = 0;
        let mut win_bytes: u64 = 0;
        let mut prev_fec_recovered: u64 = 0;
        let mut prev_presented: u64 = surface.counts().1;
        let mut last_hud = Instant::now();
        let mut hud_tick = tokio::time::interval(Duration::from_millis(250));
        let mut last_dec_ms = 0.0f64;
        let mut last_gpu_ms = 0.0f64;
        let mut last_zero_copy = false;
        let mut last_nv12_renderer = false;
        let mut last_dims = (1920u32, 1080u32);

        loop {
            #[cfg(target_os = "linux")]
            {
                tokio::select! {
                    _ = hud_tick.tick() => {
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
                        let fec_delta = stats.frames_fec_recovered.saturating_sub(prev_fec_recovered);
                        prev_fec_recovered = stats.frames_fec_recovered;
                        let status = if win_frames == 0 && win_bytes == 0 {
                            ConnectionStatus::IdleSkipping
                        } else if fec_delta > 0 {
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
                        });
                        win_frames = 0;
                        win_bytes = 0;
                        last_hud = Instant::now();
                    }
                    _ = dec_notify.notified() => {
                        if let Some(ref dec) = decoder {
                            while let Some(Ok(decoded)) = dec.try_recv() {
                                let vf = decoded.frame;
                                last_dec_ms = vf.decode_done_us.saturating_sub(decoded.reasm_done_us) as f64 / 1000.0;
                                last_dims = (vf.width, vf.height);
                                if let Ok(push_res) = bridge.push_frame(&surface, &vf) {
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
                        win_bytes += dgram.len() as u64;
                        if let Ok(Some(encoded)) = reassembler.push_datagram(&dgram)
                            && let Some(ref mut dec) = decoder
                        {
                            let _ = dec.submit(&encoded, now_monotonic_us());
                        }
                    }
                }
            }

            #[cfg(not(target_os = "linux"))]
            {
                tokio::select! {
                    _ = hud_tick.tick() => {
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
                        let fec_delta = stats.frames_fec_recovered.saturating_sub(prev_fec_recovered);
                        prev_fec_recovered = stats.frames_fec_recovered;
                        let status = if win_frames == 0 && win_bytes == 0 {
                            ConnectionStatus::IdleSkipping
                        } else if fec_delta > 0 {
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
                        });
                        win_frames = 0;
                        win_bytes = 0;
                        last_hud = Instant::now();
                    }
                    res = media_session.recv_raw_datagram() => {
                        let Ok(dgram) = res else { break };
                        win_bytes += dgram.len() as u64;
                        let Ok(Some(encoded)) = reassembler.push_datagram(&dgram) else {
                            continue;
                        };
                        let reasm_us = now_monotonic_us();
                        #[cfg(target_os = "macos")]
                        if let Ok(vf) = decoder.decode(&encoded) {
                            last_dec_ms = vf.decode_done_us.saturating_sub(reasm_us) as f64 / 1000.0;
                            last_dims = (vf.width, vf.height);
                            if let Ok(push_res) = bridge.push_frame(&surface, &vf) {
                                frames_rendered += 1;
                                win_frames += 1;
                                last_zero_copy = push_res.used_zero_copy;
                                last_nv12_renderer = push_res.used_nv12_renderer;
                                if let Some(gt) = push_res.gpu_timing {
                                    last_gpu_ms = gt.gpu_done_us as f64 / 1000.0;
                                }
                            }
                        }
                    }
                }
            }
        }

        ctrl_task.abort();
        handle.update(|st, _tx| {
            st.status = ConnectionStatus::Waiting;
        });
    }
}
