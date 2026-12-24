use crate::quality;
use crate::recovery::{Rebind, Request};
use crate::steady;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use plugged_in_media::{decode_barcode_rgba, now_monotonic_us};
use plugged_in_platform::{
    MockNetworkBackend, MockPowerBackend, NetworkChangeKind, NetworkCoordinator, PowerCoordinator,
    SeatAuthPolicy, SeatLease,
};
use plugged_in_protocol::{
    ActiveScreenSession, CarrierTier, InputEvent, InputKind, PinScheme, ScreenDialDirection,
    ScreenPermission, SeatRequest, SeatResponse,
};
use plugged_in_seat::{IrohTierOptions, SeatOptions, SeatService};
use plugged_in_session::{
    FramePresentation, PinnedViewerConfig, PinnedViewerHandle, PinnedViewerTransport,
    ScreenShareHost, SessionTransportKind, VideoFrame, spawn_pinned_viewer,
};
use plugged_in_wgpu::HeadlessVideoRenderer;
use tokio::time::{sleep, timeout};

const SID: &str = "desktop-synthetic-v2";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn route() -> Result<IrohTierOptions> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--direct" => Ok(IrohTierOptions::default()),
        [flag, url] if flag == "--require-relay" => {
            // Accept only a literal loopback socket. No credentials, DNS, paths or query.
            let (scheme, address) = url.split_once("://").ok_or("missing relay scheme")?;
            let addr: SocketAddr = address.trim_end_matches('/').parse()?;
            if !matches!(scheme, "http" | "https") || !addr.ip().is_loopback() || addr.port() == 0 {
                return Err("expected a loopback relay with an explicit port".into());
            }
            Ok(IrohTierOptions {
                enabled: true,
                relay_urls: vec![format!("{scheme}://{addr}")],
                ..Default::default()
            })
        }
        _ => Err("expected --direct or --require-relay http://127.0.0.1:PORT".into()),
    }
}

#[derive(Default)]
struct Sink {
    renderer: Mutex<Option<HeadlessVideoRenderer>>,
    first: AtomicU64,
    recovery: AtomicU64,
    bad_readback: AtomicBool,
    decoded: AtomicU64,
    metadata: AtomicU64,
    injected: AtomicU64,
    connected: AtomicBool,
    disconnected: AtomicBool,
    initial_relay: AtomicBool,
    rebound: OnceLock<Rebind>,
    failed_rebind: AtomicBool,
    last_frame: AtomicU64,
    request: OnceLock<Request>,
    change: OnceLock<u64>,
    verified_us: OnceLock<u64>,
    first_pixels: Mutex<Option<quality::Readback>>,
    sample: Mutex<Option<quality::Sample>>,
    steady: OnceLock<Mutex<steady::Window>>,
}

impl ScreenShareHost for Sink {
    fn on_video_frame(&self, frame: &VideoFrame, warmup: bool) -> FramePresentation {
        if !warmup && frame.width > 0 && frame.height > 0 {
            self.decoded.fetch_add(1, SeqCst);
            let first = self.first.load(SeqCst);
            let id = u64::from(frame.frame_id);
            self.last_frame.fetch_max(id, SeqCst);
            if let Some(window) = self.steady.get() {
                window.lock().expect("steady window").frame(
                    id,
                    frame.capture_ts_us,
                    frame.decode_done_us,
                    now_monotonic_us(),
                );
            }
            if id == 0
                || (first != 0
                    && (self.recovery.load(SeqCst) != 0
                        || !self.request.get().is_some_and(|request| {
                            request.accepts(
                                id,
                                frame.is_keyframe,
                                frame.capture_ts_us,
                                frame.decode_done_us,
                                now_monotonic_us(),
                            )
                        })))
            {
                return FramePresentation::default();
            }
            // Read only the first test card and the next keyframe after a recovery request.
            let mut slot = self.renderer.lock().expect("renderer poisoned");
            let renderer = slot.as_mut().expect("renderer missing");
            let result = renderer
                .render_frame(frame)
                .and_then(|_| renderer.readback_rgba());
            let Ok(rgba) = result else {
                self.bad_readback.store(true, SeqCst);
                return FramePresentation::default();
            };
            if decode_barcode_rgba(&rgba, frame.width, frame.height)
                != Some(frame.frame_id & 0xffff)
            {
                self.bad_readback.store(true, SeqCst);
                return FramePresentation::default();
            }
            if first == 0 {
                *self.first_pixels.lock().expect("first pixels") =
                    Some(quality::Readback::capture(frame, rgba));
                self.first.store(id, SeqCst);
            } else {
                self.verified_us
                    .set(now_monotonic_us())
                    .expect("one recovery readback");
                *self.sample.lock().expect("quality sample") =
                    Some(quality::Sample::capture(frame, rgba));
                self.recovery.store(id, SeqCst);
            }
            return FramePresentation {
                presented: true,
                used_nv12_renderer: true,
                ..Default::default()
            };
        }
        FramePresentation::default()
    }

    fn presented_frame_count(&self) -> Option<u64> {
        Some(u64::from(self.first.load(SeqCst) != 0) + u64::from(self.recovery.load(SeqCst) != 0))
    }

    fn on_clock_sync(&self, sent: u64, _: u64, _: u64, received: u64) {
        // Only the viewer's own CLKP send and CLKR receive timestamps.
        if let Some(window) = self.steady.get() {
            window.lock().expect("steady window").ping(sent, received);
        }
    }

    fn on_frame_meta(&self, _: u32, _: u64, _: u64, last_injected: u64) {
        self.injected.fetch_max(last_injected, SeqCst);
        self.metadata.fetch_add(1, SeqCst);
    }

    fn on_notice(&self, notice: String) {
        if notice.starts_with("network rebind #") {
            let now = now_monotonic_us();
            if self.change.get().is_none()
                || Rebind::parse(&notice, now).is_none_or(|event| self.rebound.set(event).is_err())
            {
                self.failed_rebind.store(true, SeqCst);
            }
        }
    }

    fn on_transport_discovered(&self, kind: SessionTransportKind, _: String) {
        self.initial_relay
            .store(kind == SessionTransportKind::DerpRelay, SeqCst);
    }

    fn on_peer_connected(&self, _: SocketAddr) {
        self.connected.store(true, SeqCst);
    }

    fn on_peer_disconnected(&self, _: SocketAddr) {
        self.disconnected.store(true, SeqCst);
    }
}

async fn negotiate(
    viewer: &SeatService,
    host: &SeatService,
    tier: &IrohTierOptions,
) -> Result<PinnedViewerConfig> {
    let direction = ScreenDialDirection::ViewerDialsHost;
    let (transport, advert) =
        PinnedViewerTransport::bind_for_direction(Ipv4Addr::LOCALHOST.into(), direction)?;
    let control = advert.control_node_id.to_hex();
    let media = advert.media_node_id.to_hex();
    let prepare = SeatRequest::PrepareScreenViewer {
        session_id: SID.into(),
        peer_daemon_id: None,
        peer_label: "synthetic-host".into(),
        source_mode: "synthetic".into(),
        // Explicit ViewOnly must override the legacy flag.
        allow_input: true,
        permissions: Some(ScreenPermission::ViewOnly),
        pin_scheme: PinScheme::SpkiDerSha256V2,
        viewer_node_id: Some(control.clone()),
        viewer_media_node_id: Some(media.clone()),
        direction,
        control_candidates: vec![],
        media_candidates: vec![],
        max_fps: None,
        requested_width: None,
        requested_height: None,
        video_chroma: None,
    };
    let SeatResponse::ScreenOffer { offer } = viewer.handle_request(prepare).await else {
        return Err("prepare failed".into());
    };
    assert_eq!(offer.protocol_version, 2);
    assert!(
        control != media
            && offer.viewer_node_id == control
            && offer.viewer_media_node_id == Some(media)
    );
    assert!(!offer.allow_input && offer.permissions == ScreenPermission::ViewOnly);
    let binding = offer.session_binding_token.clone();
    let accept = SeatRequest::AcceptScreenOffer {
        offer,
        peer_daemon_id: None,
    };
    let SeatResponse::ScreenAnswer { mut answer } = host.handle_request(accept).await else {
        return Err("accept failed".into());
    };
    assert_eq!(answer.protocol_version, 2);
    assert!(!answer.allow_input && answer.permissions == ScreenPermission::ViewOnly);
    let host_control = answer.host_node_id.clone();
    let host_media = answer
        .host_media_node_id
        .clone()
        .ok_or("missing media pin")?;
    if tier.enabled {
        // Make Seat validate and issue an iroh-only grant. In-process seeds bypass serde.
        answer.control_candidates.clear();
        answer.media_candidates.clear();
        let endpoints = answer
            .iroh
            .as_mut()
            .ok_or("no iroh endpoints, refusing fallback")?;
        endpoints.vo_direct_addrs.clear();
        endpoints.vi_direct_addrs.clear();
    }
    let commit = SeatRequest::CommitScreenViewer {
        session_id: SID.into(),
        answer,
    };
    let SeatResponse::ScreenCommitted {
        connected: true,
        viewer_grant: Some(grant),
        ..
    } = viewer.handle_request(commit).await
    else {
        return Err("commit failed".into());
    };
    assert!(grant.session_id == SID && grant.session_binding_token == binding);
    assert!(
        host_control != host_media
            && grant.host_node_id == host_control
            && grant.host_media_node_id == Some(host_media)
    );
    assert_eq!(grant.permissions, ScreenPermission::ViewOnly);
    assert_eq!(grant.pin_scheme, PinScheme::SpkiDerSha256V2);
    if tier.enabled {
        assert!(grant.control_candidates.is_empty() && grant.media_candidates.is_empty());
        let endpoints = grant.iroh.as_ref().ok_or("missing iroh grant")?;
        assert!(endpoints.vo_direct_addrs.is_empty() && endpoints.vi_direct_addrs.is_empty());
        assert!(endpoints.relay_urls == tier.relay_urls && grant.relay == tier.relay_descriptor());
    } else {
        assert!(grant.iroh.is_none() && grant.relay.is_none());
        for leg in [&grant.control_candidates, &grant.media_candidates] {
            assert!(!leg.is_empty() && leg.iter().all(|c| c.addr.ip().is_loopback()));
        }
    }
    Ok(PinnedViewerConfig::from_grant(&grant, transport)?)
}

async fn active(seat: &SeatService) -> Result<Option<ActiveScreenSession>> {
    let SeatResponse::Status { descriptor } = seat.handle_request(SeatRequest::Status).await else {
        return Err("status failed".into());
    };
    Ok(descriptor.active_screen_session)
}

async fn observe(
    host: &SeatService,
    handle: &PinnedViewerHandle,
    sink: &Sink,
    relay: bool,
    net: &MockNetworkBackend,
    power: &MockPowerBackend,
) -> Result<CarrierTier> {
    assert!(!handle.allow_input());
    let mut probe = None;
    loop {
        sleep(Duration::from_millis(20)).await;
        if sink.bad_readback.load(SeqCst) {
            return Err("GPU readback or test-card barcode failed".into());
        }
        if sink.disconnected.load(SeqCst) {
            return Err("viewer disconnected early".into());
        }
        if !sink.connected.load(SeqCst) {
            continue;
        }
        let carrier = handle.carrier_tier();
        let live = active(host).await?.ok_or("host session missing")?;
        assert!(live.session_id == SID && live.role == "host" && !live.allow_input);
        let mut ready = live.connected && live.frames_sent > 0;
        for actual in [carrier, live.carrier_tier] {
            if probe.is_none() && matches!(actual, CarrierTier::Idle | CarrierTier::Unavailable) {
                ready = false;
                continue;
            }
            if !matches!(
                (relay, actual),
                (true, CarrierTier::IrohRelay { .. }) | (false, CarrierTier::DirectLan)
            ) {
                return Err(format!("unexpected live carrier {}", actual.slug()).into());
            }
        }
        if !ready || sink.first.load(SeqCst) == 0 {
            continue;
        }
        assert_eq!(
            sink.initial_relay.load(SeqCst),
            relay,
            "unexpected initial path"
        );
        let (start, decoded, metadata) = *probe.get_or_insert_with(|| {
            handle.forward_input(InputEvent::new(1, 0, InputKind::MouseAbs, 0, 100, 100));
            (
                Instant::now(),
                sink.decoded.load(SeqCst),
                sink.metadata.load(SeqCst),
            )
        });
        if start.elapsed() >= Duration::from_millis(900) && sink.change.get().is_none() {
            sink.change.set(now_monotonic_us()).expect("one burst");
            if net.emit_change(NetworkChangeKind::RouteChanged) == 0
                || net.emit_change(NetworkChangeKind::RouteChanged) == 0
                || net.emit_change(NetworkChangeKind::InterfaceOrAddressChanged) == 0
                || power.trigger_did_wake() == 0
            {
                return Err("missing network or wake listener".into());
            }
        }
        if sink.failed_rebind.load(SeqCst) {
            return Err("network burst failed or rebound more than once".into());
        }
        if sink.rebound.get().is_some() && sink.request.get().is_none() {
            handle.force_keyframe();
            sink.request
                .set(Request {
                    after_us: now_monotonic_us(),
                    after_id: sink.last_frame.load(SeqCst),
                })
                .expect("one keyframe request");
        }
        let recovery = sink.recovery.load(SeqCst);
        if recovery <= sink.first.load(SeqCst) {
            continue;
        }
        let window = sink
            .steady
            .get_or_init(|| Mutex::new(steady::Window::new(recovery, now_monotonic_us())));
        if window
            .lock()
            .expect("steady window")
            .finished(now_monotonic_us())
            && start.elapsed() >= Duration::from_secs(3)
            && sink.decoded.load(SeqCst) >= decoded + 3
            && sink.metadata.load(SeqCst) >= metadata + 3
        {
            return Ok(carrier);
        }
    }
}

async fn stop(seat: &SeatService) -> Result<()> {
    let request = SeatRequest::StopScreenSession {
        session_id: Some(SID.into()),
    };
    if !matches!(seat.handle_request(request).await, SeatResponse::Ok { .. })
        || active(seat).await?.is_some()
    {
        return Err("seat stop failed".into());
    }
    Ok(())
}

fn distribution(samples: &mut [u64]) -> serde_json::Value {
    let [p05, p50, p95, p99, max] = steady::percentiles(samples);
    serde_json::json!({
        "count": samples.len(), "p05": p05, "p50": p50, "p95": p95, "p99": p99, "max": max,
    })
}

fn report_steady(sink: &Sink, carrier: CarrierTier) -> Result<()> {
    let mut window = sink
        .steady
        .get()
        .ok_or("no steady window")?
        .lock()
        .expect("steady window");
    if window.overflow {
        return Err("steady sample limit exceeded".into());
    }
    let report = serde_json::json!({
        "schema": "synthetic_steady.v1", "carrier": carrier.slug(),
        "settle_us": steady::SETTLE_US, "window_us": steady::WINDOW_US,
        "fps_bin_us": steady::BIN_US,
        "mean_decoded_fps": window.latency.len() as f64 * 1_000_000.0 / steady::WINDOW_US as f64,
        "decoded_fps": distribution(&mut window.fps),
        "capture_to_decode_us": distribution(&mut window.latency),
        "decode_interval_us": distribution(&mut window.intervals),
        "control_rtt_us": distribution(&mut window.rtt),
        "rejected_frames": window.rejected_frames, "rejected_pings": window.rejected_pings,
    });
    println!("{report}");
    if window.latency.len() < 3 {
        return Err("fewer than three valid steady frames".into());
    }
    Ok(())
}

pub async fn run() -> Result<()> {
    let tier = route()?;
    let root = tempfile::tempdir()?;
    let seat = |role: &str| -> Result<SeatService> {
        let lease = SeatLease::acquire_in(&root.path().join(role), role)?;
        Ok(SeatService::new(
            lease,
            SeatOptions {
                capture_os: false,
                inject_to_os: false,
                loopback_only: true,
                auth_policy: Some(SeatAuthPolicy::DevSameUid),
                iroh_tier: tier.clone(),
                ..Default::default()
            },
        ))
    };
    let host = seat("host")?;
    let viewer = seat("viewer")?;
    let result = timeout(Duration::from_secs(40), async {
        let renderer = HeadlessVideoRenderer::new().await?;
        let net = MockNetworkBackend::new();
        let power = MockPowerBackend::new();
        let config = negotiate(&viewer, &host, &tier)
            .await?
            .with_network(NetworkCoordinator::with_backend(net.clone()))
            .with_power(PowerCoordinator::with_backend(power.clone()));
        let lease = active(&viewer).await?.ok_or("viewer lease missing")?;
        assert!(lease.session_id == SID && lease.role == "viewer" && !lease.allow_input);
        let sink = Arc::new(Sink {
            renderer: Mutex::new(Some(renderer)),
            ..Sink::default()
        });
        let handle = spawn_pinned_viewer(config, sink.clone());
        let carrier = observe(&host, &handle, &sink, tier.enabled, &net, &power).await?;
        stop(&host).await?;
        timeout(Duration::from_secs(5), async {
            while !sink.disconnected.load(SeqCst) {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| "viewer missed host disconnect")?;
        handle.shutdown();
        drop(handle); // Join before checking that even late notifications have no listener.
        assert!(net.monitor_stopped());
        assert_eq!(net.emit_change(NetworkChangeKind::RouteChanged), 0);
        assert_eq!(power.trigger_did_wake(), 0);
        assert!(sink.rebound.get().is_some() && !sink.failed_rebind.load(SeqCst));
        stop(&viewer).await?;
        assert_eq!(sink.injected.load(SeqCst), 0);
        Ok::<_, Box<dyn std::error::Error>>((carrier, sink))
    })
    .await;
    host.shutdown_active().await;
    viewer.shutdown_active().await;
    drop((host, viewer));
    root.close()?;
    let (carrier, sink) = result.map_err(|_| "Seat v2 lifecycle timed out")??;
    let decoded = sink.decoded.load(SeqCst);
    let first = sink.first.load(SeqCst);
    let recovery = sink.recovery.load(SeqCst);
    let change = *sink.change.get().ok_or("no simulated notice")?;
    let rebind = sink.rebound.get().ok_or("no successful rebind")?;
    let request = sink.request.get().ok_or("no keyframe request")?;
    let verified = *sink.verified_us.get().ok_or("no post-rebind frame")?;
    let fresh_ms = (verified - change) / 1000;
    let sample = sink
        .sample
        .lock()
        .expect("quality sample")
        .take()
        .ok_or("no quality sample")?;
    let mut renderer = sink
        .renderer
        .lock()
        .expect("renderer")
        .take()
        .ok_or("no renderer")?;
    let first_pixels = sink
        .first_pixels
        .lock()
        .expect("first pixels")
        .take()
        .ok_or("no first readback")?;
    let (capture, decode) = sample.timestamps_us();
    sample.compare(&mut renderer, first_pixels)?;
    let report = serde_json::json!({
        "schema": "synthetic_recovery.v1", "viewer": SID, "carrier": carrier.slug(),
        "simulated_events": 4, "rebinds": 1,
        "notice_to_rebind_us": rebind.notice_us - change,
        "reported_rebind_ms": rebind.reported_ms,
        "notice_to_request_us": request.after_us - change,
        "request_after_frame": request.after_id, "frame": recovery,
        "notice_to_capture_us": capture - change,
        "notice_to_decoded_keyframe_us": decode - change,
        "notice_to_verified_keyframe_us": verified - change,
    });
    println!("{report}");
    report_steady(&sink, carrier)?;
    println!(
        "seat_v2=ok carrier={} decoded={decoded} session_readbacks=2 first_barcode={first} recovery_barcode={recovery} simulated_events=4 rebinds=1 fresh_keyframe_ms={fresh_ms} view_only=true injected_seq=0 stopped=true",
        carrier.slug()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebind_evidence_is_per_viewer_and_duplicates_fail() {
        let notice = "network rebind #1 (wake_and_network_change, 4 coalesced) in 1.2 ms";
        let a = Sink::default();
        let b = Sink::default();
        a.change.set(now_monotonic_us()).expect("first notice");
        a.on_notice(notice.into());
        assert!(a.rebound.get().is_some() && !a.failed_rebind.load(SeqCst));
        assert!(b.rebound.get().is_none());
        b.on_notice(notice.into());
        assert!(b.failed_rebind.load(SeqCst) && b.rebound.get().is_none());
        a.on_notice(notice.into());
        assert!(a.failed_rebind.load(SeqCst));
    }
}
