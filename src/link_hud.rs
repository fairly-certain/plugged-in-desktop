//! Carrier tier badge, `Relayed · Low-Bandwidth` capped-recovery pill, the toggleable
//! 10 Hz Waterfall Diagnostics / Stress HUD and the flight-recorder bundle export (ADR-006).
//!
//! Thin state over the canonical `plugged-in` Wave 6 types: [`CarrierTier`] /
//! [`is_https_relayed`] from `plugged-in-protocol`, and [`WaterfallRecorder`] /
//! [`StressController`] / [`export_flight_recorder_bundle_json`] from `plugged-in-session`.
//! No I/O and no clocks: the viewer loop feeds it the live pinned viewer's
//! `(carrier_tier, network_path)` plus a monotonic timestamp every 100 ms.

use std::sync::Arc;

use plugged_in_protocol::{
    CarrierTier, NetworkPath, RELAYED_LOW_BANDWIDTH_LABEL, RELAYED_MAX_BITRATE_BPS,
    RELAYED_MAX_FPS, RelayFallbackPolicy, StressDirective, StressPreset,
    is_capped_recovery_relayed,
};
use plugged_in_session::telemetry::TraceEvent;
use plugged_in_session::{
    FlightBundleInput, SessionTransportKind, StressController, StressSnapshot, StressStage,
    WaterfallRecorder, WaterfallSnapshot, export_flight_recorder_bundle_json,
};

/// `CappedRecovery` video bitrate ceiling while media is relayed over HTTPS/TCP.
pub(crate) const CAPPED_RECOVERY_MAX_MBPS: f64 = RELAYED_MAX_BITRATE_BPS as f64 / 1_000_000.0;
/// `CappedRecovery` frame-rate ceiling while media is relayed over HTTPS/TCP.
pub(crate) const CAPPED_RECOVERY_MAX_FPS: f64 = RELAYED_MAX_FPS as f64;
/// Waterfall bars drawn in the HUD: the last 5 s at 10 Hz. The recorder itself keeps 60 s
/// (`plugged_in_session::stress::WATERFALL_CAPACITY`) for the bundle export.
pub(crate) const WATERFALL_VIEW_BINS: usize = 50;
/// Slack (kbps) when checking a sample against the bitrate cap.
const CAP_KBPS_EPSILON: u32 = 50;
/// Slack (fps) when checking a sample against the frame-rate cap.
const CAP_FPS_EPSILON: f32 = 0.05;
/// Relay fallback policy this viewer runs (Locked Decision 3 default).
const RELAY_POLICY: RelayFallbackPolicy = RelayFallbackPolicy::CappedRecovery;

/// Live media route: carrier tier, canonical network path, and whether `CappedRecovery`
/// (`Relayed · Low-Bandwidth`) is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkRoute {
    pub(crate) tier: CarrierTier,
    pub(crate) path: NetworkPath,
    pub(crate) relayed_low_bandwidth: bool,
}

impl Default for LinkRoute {
    fn default() -> Self {
        Self::live(CarrierTier::Unavailable, NetworkPath::Unavailable)
    }
}

impl LinkRoute {
    /// Route reported by the live pinned viewer (`PinnedViewerHandle::carrier_tier` +
    /// `network_path`). `IrohRelay` carries `capped_recovery` while clamped.
    #[must_use]
    pub(crate) fn live(tier: CarrierTier, path: NetworkPath) -> Self {
        let relayed_low_bandwidth = RELAY_POLICY == RelayFallbackPolicy::CappedRecovery
            && (tier.is_capped_recovery() || is_capped_recovery_relayed(tier, &path));
        Self {
            tier: tier.with_capped_recovery(relayed_low_bandwidth),
            path,
            relayed_low_bandwidth,
        }
    }

    /// Fallback for the CLI harness session, which only reports a [`SessionTransportKind`].
    #[must_use]
    pub(crate) fn from_session_kind(kind: SessionTransportKind) -> Self {
        let path = match kind {
            SessionTransportKind::DirectLan => NetworkPath::DirectLan,
            SessionTransportKind::TailscaleDirect => NetworkPath::TailscaleDirect,
            SessionTransportKind::DerpRelay => NetworkPath::TailscaleDerp {
                region: String::new(),
            },
        };
        Self::live(CarrierTier::from_network_path(&path), path)
    }

    /// Badge label (`Direct LAN` / `Tailscale Direct` / `Tailscale Relay` / `Iroh Direct` /
    /// `Iroh Relay`). The capped state is shown by the separate pill, not the badge.
    #[must_use]
    pub(crate) const fn label(&self) -> &'static str {
        match self.tier {
            CarrierTier::IrohRelay { .. } => "Iroh Relay",
            other => other.display_label(),
        }
    }

    /// `true` while relayed over HTTPS/TCP and clamped to `<= 1.5 Mbps` / `<= 30 fps`.
    #[must_use]
    pub(crate) const fn is_capped_recovery(&self) -> bool {
        self.relayed_low_bandwidth
    }

    /// Banner text shown on the viewer while capped, `None` otherwise: what the cap is, and
    /// that it lifts by itself.
    #[must_use]
    pub(crate) fn cap_banner(&self) -> Option<String> {
        self.is_capped_recovery().then(|| {
            format!(
                "{RELAYED_LOW_BANDWIDTH_LABEL}: media is relayed and capped at {CAPPED_RECOVERY_MAX_MBPS:.1} Mbps / {CAPPED_RECOVERY_MAX_FPS:.0} fps until a direct path is back."
            )
        })
    }

    /// Pill text shown while capped, `None` otherwise.
    #[must_use]
    pub(crate) const fn recovery_pill(&self) -> Option<&'static str> {
        if self.relayed_low_bandwidth {
            Some(RELAYED_LOW_BANDWIDTH_LABEL)
        } else {
            None
        }
    }
}

/// `true` when `sample` was taken while capped and exceeds a cap.
#[must_use]
pub(crate) fn breaches_cap(sample: &WaterfallSnapshot) -> bool {
    sample.relayed_low_bandwidth
        && (sample.bitrate_kbps > RELAYED_MAX_BITRATE_BPS / 1000 + CAP_KBPS_EPSILON
            || sample.fps > RELAYED_MAX_FPS as f32 + CAP_FPS_EPSILON)
}

/// Aggregates over the visible waterfall window.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct WaterfallSummary {
    pub(crate) samples: usize,
    pub(crate) fps_mean: f64,
    pub(crate) bitrate_peak_mbps: f64,
    pub(crate) rtt_p50_ms: Option<f64>,
    pub(crate) rtt_p99_ms: Option<f64>,
    pub(crate) cap_breaches: usize,
    pub(crate) idle_bins: usize,
}

/// Everything the flight-recorder bundle needs from the UI side, captured at export time.
#[derive(Debug, Clone)]
pub(crate) struct FlightBundleSnapshot {
    pub(crate) session_id: Option<String>,
    pub(crate) route: LinkRoute,
    pub(crate) waterfall: Vec<WaterfallSnapshot>,
    pub(crate) stress: StressSnapshot,
    pub(crate) drop_events: Option<u64>,
    pub(crate) recovery: Option<(u64, bool)>,
    pub(crate) last_gpu_ms: Option<f64>,
}

impl FlightBundleSnapshot {
    /// `SCHEMA.md` `schema_version: 1` bundle JSON with the viewer's trace events attached.
    #[must_use]
    pub(crate) fn to_json(&self, trace_events: &[TraceEvent], ts_unix_s: u64) -> String {
        let raw = export_flight_recorder_bundle_json(&FlightBundleInput {
            experiment_id: "desktop-flight-recorder",
            session_id: self.session_id.as_deref(),
            role: "viewer",
            dial_direction: "viewer_dials_host",
            network_path: self.route.path.clone(),
            carrier_tier: self.route.tier,
            waterfall: &self.waterfall,
            stress: self.stress,
            trace_events,
            stuck_keys: 0,
            ts_unix_s,
        });
        // Core v1 has numeric-only slots and calculates percentiles even for missing
        // samples. Only adapt the desktop export, off the UI thread.
        use serde_json::{Value, json};
        let mut bundle: Value = serde_json::from_str(&raw).expect("core serialised bundle");
        // The local preset mirror has no feedback about the host's actual packet actions.
        bundle["stress"]["source"] = json!("viewer_preset");
        for key in [
            "dropped",
            "delayed",
            "passed",
            "tier_switches",
            "keyframe_requests",
            "refused_directives",
        ] {
            bundle["stress"][key] = Value::Null;
        }
        let metrics = &mut bundle["metrics"];
        // Drop callbacks are events, not a count of unique frames in this ring window.
        for key in [
            "video_to_vsync_p50_ms",
            "video_to_vsync_p95_ms",
            "frame_drop_pct",
            "hot_allocs",
            "stuck_keys",
        ] {
            metrics[key] = Value::Null;
        }
        if !self.waterfall.iter().any(|bin| bin.fps == 0.0) {
            metrics["idle_mbps"] = Value::Null;
        }
        metrics["last_gpu_ms"] = json!(self.last_gpu_ms);
        metrics["viewer_drop_events"] = json!(self.drop_events);
        metrics["fec_recovered_frames"] = json!(self.recovery.map(|r| r.0));
        metrics["needs_keyframe"] = json!(self.recovery.map(|r| r.1));
        if let Some(bins) = bundle["waterfall"].as_array_mut() {
            for bin in bins {
                for key in [
                    "encode_us",
                    "present_to_vsync_us",
                    "total_to_vsync_us",
                    "picr_cursor_hz",
                ] {
                    bin[key] = Value::Null;
                }
                for key in ["wire_rtt_us", "decode_us"] {
                    if bin[key] == 0 {
                        bin[key] = Value::Null;
                    }
                }
                if self.drop_events.is_none() {
                    bin["dropped_frames"] = Value::Null;
                }
            }
        }
        bundle.to_string()
    }
}

/// Toggleable 10 Hz waterfall diagnostics and stress HUD.
#[derive(Debug)]
pub(crate) struct WaterfallHud {
    pub(crate) visible: bool,
    recorder: WaterfallRecorder,
    /// Local mirror of the stress run (the host applies the `STRS` directive itself).
    stress: Arc<StressController>,
}

impl Default for WaterfallHud {
    fn default() -> Self {
        Self {
            visible: false,
            recorder: WaterfallRecorder::default(),
            stress: StressController::new_shared(),
        }
    }
}

impl WaterfallHud {
    pub(crate) fn toggle(&mut self) {
        self.visible = !self.visible;
    }

    /// Record a sample (10 Hz gated by the recorder). Advances time-driven stress presets and
    /// stamps the active stress stage. Returns `true` when stored.
    pub(crate) fn record(&mut self, mut sample: WaterfallSnapshot) -> bool {
        self.stress.tick(sample.ts_us);
        sample.active_stress_stage = self.stress_stage();
        self.recorder.record(sample)
    }

    /// The last [`WATERFALL_VIEW_BINS`] samples, oldest first.
    #[must_use]
    pub(crate) fn samples(&self) -> Vec<WaterfallSnapshot> {
        let mut all = self.recorder.to_vec();
        let skip = all.len().saturating_sub(WATERFALL_VIEW_BINS);
        all.drain(..skip);
        all
    }

    #[cfg(test)]
    /// Total samples held for export (up to 60 s).
    #[must_use]
    pub(crate) fn recorded_len(&self) -> usize {
        self.recorder.len()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn summary(&self) -> WaterfallSummary {
        Self::summarise(&self.samples())
    }

    pub(crate) fn summarise(samples: &[WaterfallSnapshot]) -> WaterfallSummary {
        let n = samples.len();
        if n == 0 {
            return WaterfallSummary::default();
        }
        let mut rtts: Vec<u32> = samples
            .iter()
            .map(|s| s.wire_rtt_us)
            .filter(|&us| us > 0)
            .collect();
        rtts.sort_unstable();
        let pct = |q: f64| -> Option<f64> {
            let idx = (rtts.len().checked_sub(1)? as f64 * q).round() as usize;
            Some(f64::from(rtts[idx]) / 1000.0)
        };
        WaterfallSummary {
            samples: n,
            fps_mean: samples.iter().map(|s| f64::from(s.fps)).sum::<f64>() / n as f64,
            bitrate_peak_mbps: samples
                .iter()
                .map(|s| f64::from(s.bitrate_kbps) / 1000.0)
                .fold(0.0, f64::max),
            rtt_p50_ms: pct(0.50),
            rtt_p99_ms: pct(0.99),
            cap_breaches: samples.iter().filter(|s| breaches_cap(s)).count(),
            idle_bins: samples.iter().filter(|s| s.bitrate_kbps == 0).count(),
        }
    }

    #[must_use]
    pub(crate) fn stress_stage(&self) -> StressStage {
        self.stress.stage()
    }

    #[must_use]
    pub(crate) fn stress_snapshot(&self) -> StressSnapshot {
        self.stress.snapshot()
    }

    /// Arm `preset` locally and return the `STRS` directive to send to the host.
    pub(crate) fn start_stress(&self, preset: StressPreset, now_us: u64) -> StressDirective {
        self.stress.start_preset(preset, now_us);
        StressDirective::Start { preset }
    }

    /// Stop any local stress run and return the `STRS` stop directive for the host.
    pub(crate) fn stop_stress(&self) -> StressDirective {
        self.stress.stop();
        StressDirective::Stop
    }

    /// Capture the bundle inputs (full 60 s waterfall, stress state, live route).
    #[must_use]
    pub(crate) fn bundle_snapshot(
        &self,
        route: &LinkRoute,
        session_id: Option<String>,
    ) -> FlightBundleSnapshot {
        FlightBundleSnapshot {
            session_id,
            route: route.clone(),
            waterfall: self.recorder.to_vec(),
            stress: self.stress.snapshot(),
            drop_events: None,
            recovery: None,
            last_gpu_ms: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(ts_ms: u64, kbps: u32, fps: f32, relayed: bool) -> WaterfallSnapshot {
        WaterfallSnapshot {
            ts_us: ts_ms * 1000,
            wire_rtt_us: u32::try_from(ts_ms * 10).unwrap_or(u32::MAX),
            bitrate_kbps: kbps,
            fps,
            relayed_low_bandwidth: relayed,
            ..WaterfallSnapshot::default()
        }
    }

    #[test]
    fn https_relayed_routes_enter_capped_recovery_with_exact_pill_text() {
        let iroh_relay = LinkRoute::live(
            CarrierTier::IrohRelay {
                capped_recovery: false,
            },
            NetworkPath::Unavailable,
        );
        assert!(iroh_relay.is_capped_recovery());
        let banner = iroh_relay.cap_banner().expect("capped route has a banner");
        assert!(banner.starts_with("Relayed · Low-Bandwidth"), "{banner}");
        assert!(banner.contains("1.5 Mbps / 30 fps"), "{banner}");
        assert_eq!(
            iroh_relay.tier,
            CarrierTier::IrohRelay {
                capped_recovery: true
            }
        );
        assert_eq!(iroh_relay.recovery_pill(), Some("Relayed · Low-Bandwidth"));
        assert_eq!(iroh_relay.label(), "Iroh Relay");

        let derp = LinkRoute::from_session_kind(SessionTransportKind::DerpRelay);
        assert_eq!(derp.tier, CarrierTier::TailscaleRelay);
        assert!(derp.is_capped_recovery());

        let peer_relay =
            LinkRoute::live(CarrierTier::TailscaleRelay, NetworkPath::TailscalePeerRelay);
        assert!(peer_relay.is_capped_recovery());
        assert_eq!(peer_relay.recovery_pill(), Some("Relayed · Low-Bandwidth"));

        // Direct tiers stay uncapped.
        for (tier, path) in [
            (CarrierTier::DirectLan, NetworkPath::DirectLan),
            (CarrierTier::TailscaleDirect, NetworkPath::TailscaleDirect),
            (CarrierTier::IrohDirect, NetworkPath::Unavailable),
        ] {
            let route = LinkRoute::live(tier, path);
            assert!(!route.is_capped_recovery(), "{tier:?}");
            assert_eq!(route.cap_banner(), None, "{tier:?}");
            assert_eq!(route.recovery_pill(), None);
        }
    }

    #[test]
    fn carrier_labels_come_from_protocol() {
        let label = |tier| LinkRoute::live(tier, NetworkPath::Unavailable).label();
        assert_eq!(label(CarrierTier::DirectLan), "Direct LAN");
        assert_eq!(label(CarrierTier::TailscaleDirect), "Tailscale Direct");
        assert_eq!(label(CarrierTier::TailscaleRelay), "Tailscale Relay");
        assert_eq!(label(CarrierTier::IrohDirect), "Iroh Direct");
        assert_eq!(label(CarrierTier::Unavailable), "Unavailable");
    }

    #[test]
    fn waterfall_records_at_10hz_and_shows_last_5s() {
        let mut hud = WaterfallHud::default();
        assert!(hud.record(sample(0, 1000, 30.0, true)));
        assert!(!hud.record(sample(40, 1000, 30.0, true)));
        assert!(hud.record(sample(100, 1000, 30.0, true)));
        for i in 2..(WATERFALL_VIEW_BINS as u64 + 10) {
            hud.record(sample(i * 100, 1000, 30.0, true));
        }
        let view = hud.samples();
        assert_eq!(view.len(), WATERFALL_VIEW_BINS);
        assert_eq!(view.first().map(|s| s.ts_us), Some(1_000_000));
        assert_eq!(hud.recorded_len(), WATERFALL_VIEW_BINS + 10);
    }

    #[test]
    fn waterfall_summary_counts_cap_breaches_and_idle_bins() {
        let mut hud = WaterfallHud::default();
        hud.record(sample(0, 1400, 30.0, true));
        hud.record(sample(100, 2400, 30.0, true));
        hud.record(sample(200, 1000, 60.0, true));
        hud.record(sample(300, 0, 0.0, true));
        hud.record(sample(400, 18_000, 120.0, false));
        let s = hud.summary();
        assert_eq!(s.samples, 5);
        assert_eq!(s.cap_breaches, 2);
        assert_eq!(s.idle_bins, 1);
        assert!((s.bitrate_peak_mbps - 18.0).abs() < f64::EPSILON);
        assert!(s.rtt_p99_ms >= s.rtt_p50_ms);
    }

    #[test]
    fn missing_timings_are_excluded_but_measured_idle_zeroes_survive_export() {
        let mut hud = WaterfallHud::default();
        hud.record(sample(0, 0, 0.0, false));
        assert_eq!(hud.summary().rtt_p50_ms, None);
        hud.record(sample(100, 400, 30.0, false));
        assert_eq!(hud.summary().rtt_p50_ms, Some(1.0));
        let mut snapshot = hud.bundle_snapshot(&LinkRoute::default(), None);
        let export = |s: &FlightBundleSnapshot| -> serde_json::Value {
            serde_json::from_str(&s.to_json(&[], 1)).expect("bundle")
        };
        let v = export(&snapshot);
        let idle = &v["waterfall"][0];
        for field in [
            "wire_rtt_us",
            "decode_us",
            "encode_us",
            "present_to_vsync_us",
            "total_to_vsync_us",
            "dropped_frames",
            "picr_cursor_hz",
        ] {
            assert!(idle[field].is_null(), "{field}");
        }
        assert_eq!(idle["bitrate_kbps"], 0);
        assert_eq!(v["metrics"]["idle_mbps"], 0.0);
        for field in [
            "video_to_vsync_p50_ms",
            "video_to_vsync_p95_ms",
            "frame_drop_pct",
            "viewer_drop_events",
            "needs_keyframe",
        ] {
            assert!(v["metrics"][field].is_null(), "{field}");
        }
        snapshot.drop_events = Some(3);
        snapshot.recovery = Some((2, true));
        snapshot.waterfall[1].dropped_frames = 3;
        let v = export(&snapshot);
        assert_eq!(v["metrics"]["fec_recovered_frames"], 2);
        assert_eq!(v["metrics"]["needs_keyframe"], true);
        assert_eq!(v["metrics"]["viewer_drop_events"], 3);
        assert_eq!(v["waterfall"][1]["dropped_frames"], 3);
        assert_eq!(v["waterfall"][1]["wire_rtt_us"], 1000);
    }

    #[test]
    fn stress_presets_stamp_samples_and_stop() {
        let mut hud = WaterfallHud::default();
        assert_eq!(
            hud.start_stress(StressPreset::NetemLoss2Pct, 0),
            StressDirective::Start {
                preset: StressPreset::NetemLoss2Pct
            }
        );
        assert_eq!(hud.stress_stage(), StressStage::NetemLoss2Pct);
        assert!(hud.record(sample(0, 1000, 60.0, false)));
        assert_eq!(
            hud.samples().last().map(|s| s.active_stress_stage),
            Some(StressStage::NetemLoss2Pct)
        );
        assert_eq!(hud.stop_stress(), StressDirective::Stop);
        assert_eq!(hud.stress_stage(), StressStage::Idle);
        assert!(!hud.stress_snapshot().armed);
    }

    #[test]
    fn bundle_export_is_schema_v1_with_tier_and_waterfall() {
        let mut hud = WaterfallHud::default();
        for i in 0..20 {
            hud.record(sample(i * 100, 1200, 30.0, true));
        }
        let route = LinkRoute::live(
            CarrierTier::IrohRelay {
                capped_recovery: false,
            },
            NetworkPath::Unavailable,
        );
        let json = hud
            .bundle_snapshot(&route, Some("scr-1".into()))
            .to_json(&[], 42);
        let v: serde_json::Value = serde_json::from_str(&json).expect("bundle json");
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["role"], "viewer");
        assert_eq!(v["session_id"], "scr-1");
        assert_eq!(v["carrier_tier_slug"], "iroh_relay");
        assert_eq!(v["carrier_tier"]["capped_recovery"], true);
        assert_eq!(v["waterfall"].as_array().map(Vec::len), Some(20));
        assert_eq!(v["metrics"]["relayed_low_bandwidth_samples"], 20);
    }
}
