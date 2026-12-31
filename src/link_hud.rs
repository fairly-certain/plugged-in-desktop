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
use plugged_in_session::stress::WATERFALL_CAPACITY;
use plugged_in_session::telemetry::TraceEvent;
use plugged_in_session::{
    FlightBundleInput, SessionTransportKind, StressController, StressSnapshot, StressStage,
    WaterfallRecorder, WaterfallSnapshot, export_flight_recorder_bundle_json,
};

/// `CappedRecovery` video bitrate ceiling while media is relayed over HTTPS/TCP.
pub(crate) const CAPPED_RECOVERY_MAX_MBPS: f64 = RELAYED_MAX_BITRATE_BPS as f64 / 1_000_000.0;
/// `CappedRecovery` frame-rate ceiling while media is relayed over HTTPS/TCP.
pub(crate) const CAPPED_RECOVERY_MAX_FPS: f64 = RELAYED_MAX_FPS as f64;
/// Waterfall bars drawn in the HUD: up to the last 5 s at 10 Hz. The recorder itself keeps 60 s
/// (`plugged_in_session::stress::WATERFALL_CAPACITY`) for the bundle export.
pub(crate) const WATERFALL_VIEW_BINS: usize = 50;
/// Time window drawn by the waterfall HUD (5 s), so 1 Hz background samples while the HUD is
/// hidden never stretch the window to 50 s when the user reopens it.
pub(crate) const WATERFALL_VIEW_WINDOW_US: u64 = 5_000_000;
/// Slack (kbps) when checking a sample against the bitrate cap.
const CAP_KBPS_EPSILON: u32 = 50;
/// Slack (fps) when checking a sample against the frame-rate cap.
const CAP_FPS_EPSILON: f32 = 0.05;
/// Relay fallback policy this viewer runs (Locked Decision 3 default).
const RELAY_POLICY: RelayFallbackPolicy = RelayFallbackPolicy::CappedRecovery;
/// Fixed banner text while capped. Kept as a `'static` literal so painting the banner does not
/// allocate a `String` on every frame; the values match [`CAPPED_RECOVERY_MAX_MBPS`] /
/// [`CAPPED_RECOVERY_MAX_FPS`].
const CAP_BANNER_TEXT: &str = "Relayed · Low-Bandwidth: media is relayed and capped at 1.5 Mbps / 30 fps until a direct path is back.";
/// Stack scratch capacity for RTT percentiles: the recorder's full 60 s ring, so even a
/// full-window summary needs no heap allocation.
const RTT_SCRATCH_CAPACITY: usize = WATERFALL_CAPACITY;
/// Samples kept in the HUD's local view ring. The 10 Hz gate allows at most
/// `WATERFALL_VIEW_WINDOW_US / 100 ms + 1 = 51` samples in the 5 s window, which is
/// [`WATERFALL_VIEW_BINS`] plus one boundary sample.
const VIEW_RING_CAPACITY: usize = WATERFALL_VIEW_BINS + 1;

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
    pub(crate) const fn cap_banner(&self) -> Option<&'static str> {
        if self.relayed_low_bandwidth {
            Some(CAP_BANNER_TEXT)
        } else {
            None
        }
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
    pub(crate) last_present_ms: Option<f64>,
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
        metrics["last_present_ms"] = json!(self.last_present_ms);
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

/// Small local mirror of the last visible-window samples so the 10 Hz HUD does not copy the
/// full 60 s recorder ring on every paint tick.
#[derive(Debug)]
struct ViewRing {
    buf: [WaterfallSnapshot; VIEW_RING_CAPACITY],
    head: usize,
    len: usize,
}

impl Default for ViewRing {
    fn default() -> Self {
        Self {
            buf: [WaterfallSnapshot::default(); VIEW_RING_CAPACITY],
            head: 0,
            len: 0,
        }
    }
}

impl ViewRing {
    fn push(&mut self, sample: WaterfallSnapshot) {
        if self.len < VIEW_RING_CAPACITY {
            let idx = (self.head + self.len) % VIEW_RING_CAPACITY;
            self.buf[idx] = sample;
            self.len += 1;
        } else {
            self.buf[self.head] = sample;
            self.head = (self.head + 1) % VIEW_RING_CAPACITY;
        }
    }

    fn get(&self, offset: usize) -> WaterfallSnapshot {
        self.buf[(self.head + offset) % VIEW_RING_CAPACITY]
    }
}

/// Toggleable 10 Hz waterfall diagnostics and stress HUD.
#[derive(Debug)]
pub(crate) struct WaterfallHud {
    pub(crate) visible: bool,
    recorder: WaterfallRecorder,
    /// Last [`VIEW_RING_CAPACITY`] recorded samples, oldest first, for cheap view sampling.
    view_ring: ViewRing,
    /// Local mirror of the stress run (the host applies the `STRS` directive itself).
    stress: Arc<StressController>,
}

impl Default for WaterfallHud {
    fn default() -> Self {
        Self {
            visible: false,
            recorder: WaterfallRecorder::default(),
            view_ring: ViewRing::default(),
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
        let stored = self.recorder.record(sample);
        if stored {
            self.view_ring.push(sample);
        }
        stored
    }

    /// The last [`WATERFALL_VIEW_BINS`] samples within [`WATERFALL_VIEW_WINDOW_US`] of the
    /// newest sample, oldest first.
    #[must_use]
    pub(crate) fn samples(&self) -> Vec<WaterfallSnapshot> {
        let len = self.view_ring.len;
        if len == 0 {
            return Vec::new();
        }
        let latest_ts = self.view_ring.get(len - 1).ts_us;
        let cutoff = latest_ts.saturating_sub(WATERFALL_VIEW_WINDOW_US);
        let mut start = 0;
        while start < len && self.view_ring.get(start).ts_us < cutoff {
            start += 1;
        }
        let start = start.max(len.saturating_sub(WATERFALL_VIEW_BINS));
        let out_len = len - start;
        let mut out = Vec::with_capacity(out_len);
        for offset in start..len {
            out.push(self.view_ring.get(offset));
        }
        out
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
        let mut fps_sum = 0.0_f64;
        let mut bitrate_peak_mbps = 0.0_f64;
        let mut cap_breaches = 0_usize;
        let mut idle_bins = 0_usize;
        let mut rtt_scratch = [0_u32; RTT_SCRATCH_CAPACITY];
        let mut rtt_len = 0_usize;
        let mut rtt_heap: Vec<u32> = Vec::new();
        for sample in samples {
            fps_sum += f64::from(sample.fps);
            let mbps = f64::from(sample.bitrate_kbps) / 1000.0;
            if mbps > bitrate_peak_mbps {
                bitrate_peak_mbps = mbps;
            }
            if breaches_cap(sample) {
                cap_breaches += 1;
            }
            if sample.bitrate_kbps == 0 {
                idle_bins += 1;
            }
            if sample.wire_rtt_us > 0 {
                if rtt_len < RTT_SCRATCH_CAPACITY {
                    rtt_scratch[rtt_len] = sample.wire_rtt_us;
                    rtt_len += 1;
                } else {
                    if rtt_heap.is_empty() {
                        rtt_heap.extend_from_slice(&rtt_scratch[..rtt_len]);
                    }
                    rtt_heap.push(sample.wire_rtt_us);
                }
            }
        }
        let (rtt_p50_ms, rtt_p99_ms) = if rtt_heap.is_empty() {
            select_rtt_percentiles(&mut rtt_scratch[..rtt_len])
        } else {
            select_rtt_percentiles(&mut rtt_heap)
        };
        WaterfallSummary {
            samples: n,
            fps_mean: fps_sum / n as f64,
            bitrate_peak_mbps,
            rtt_p50_ms,
            rtt_p99_ms,
            cap_breaches,
            idle_bins,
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
            last_present_ms: None,
        }
    }
}

/// Returns `(p50, p99)` in ms without fully sorting: only the two order statistics are
/// selected in linear time via `select_nth_unstable`. Uses the same `(len - 1) * q` rounded
/// index as the previous sorted implementation.
fn select_rtt_percentiles(rtts: &mut [u32]) -> (Option<f64>, Option<f64>) {
    let len = rtts.len();
    if len == 0 {
        return (None, None);
    }
    let last = (len - 1) as f64;
    let p50_idx = (last * 0.50).round() as usize;
    let p99_idx = (last * 0.99).round() as usize;
    // `p99_idx >= p50_idx` for every `len >= 1`.
    let (_, p99, _) = rtts.select_nth_unstable(p99_idx);
    let p99 = *p99;
    let p50 = if p50_idx == p99_idx {
        p99
    } else {
        let (_, p50, _) = rtts[..p99_idx].select_nth_unstable(p50_idx);
        *p50
    };
    (Some(f64::from(p50) / 1000.0), Some(f64::from(p99) / 1000.0))
}

/// Tri-state operator answer keeping unknown states explicit rather than defaulting to false.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TriState {
    Yes,
    No,
    Unknown,
}

impl TriState {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Unknown => "unknown",
        }
    }
}

/// Allowlisted runtime version and launch-context environment hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RuntimeMediaProbe {
    pub(crate) os: &'static str,
    pub(crate) app_version: &'static str,
    pub(crate) launch_media_env_hint: &'static str,
    pub(crate) local_trusted_sound_config: &'static str,
}

impl RuntimeMediaProbe {
    /// Captures running version, launch-context media env hints, and local sound config file
    /// presence using strictly allowlisted labels with zero subprocesses or path leaks.
    #[must_use]
    pub(crate) fn detect() -> Self {
        Self {
            os: std::env::consts::OS,
            app_version: env!("CARGO_PKG_VERSION"),
            launch_media_env_hint: detect_launch_media_env_hint(),
            local_trusted_sound_config: detect_local_trusted_sound_config(),
        }
    }
}

#[must_use]
fn detect_launch_media_env_hint() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "macos_videotoolbox"
    }
    #[cfg(target_os = "windows")]
    {
        "windows_dxgi"
    }
    #[cfg(target_os = "linux")]
    {
        let ld = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
        let has_gst_registry = std::env::var("GST_REGISTRY")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
        classify_linux_media_env_hint(
            std::path::Path::new("/opt/amdgpu").is_dir(),
            &ld,
            has_gst_registry,
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        "unknown"
    }
}

#[cfg_attr(
    not(any(test, target_os = "linux")),
    allow(dead_code, reason = "Linux-only helper exercised in tests")
)]
#[must_use]
fn classify_linux_media_env_hint(
    vendor_amdgpu_present: bool,
    ld_library_path: &str,
    has_gst_registry_env: bool,
) -> &'static str {
    let mut system_mesa_idx = None;
    let mut vendor_amdgpu_idx = None;
    for (idx, raw) in ld_library_path.split(':').enumerate() {
        let entry = raw.trim().trim_end_matches('/');
        if entry == "/usr/lib/x86_64-linux-gnu" && system_mesa_idx.is_none() {
            system_mesa_idx = Some(idx);
        } else if (entry == "/opt/amdgpu" || entry.starts_with("/opt/amdgpu/"))
            && vendor_amdgpu_idx.is_none()
        {
            vendor_amdgpu_idx = Some(idx);
        }
    }
    let system_mesa_first = match (system_mesa_idx, vendor_amdgpu_idx) {
        (Some(sys), Some(vendor)) => sys < vendor,
        (Some(_), None) => true,
        (None, _) => false,
    };
    if vendor_amdgpu_present {
        if system_mesa_first && has_gst_registry_env {
            "system_mesa_first_with_gst_registry_env"
        } else if system_mesa_first {
            "system_mesa_first"
        } else {
            "vendor_amdgpu_shadow_risk"
        }
    } else if has_gst_registry_env {
        "default_env_with_gst_registry_env"
    } else {
        "default_env"
    }
}

#[must_use]
fn detect_local_trusted_sound_config() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let path = std::path::PathBuf::from(home).join(".config/plugged-in/trusted-sound");
            if path.is_file() {
                return "present";
            }
            return "absent";
        }
        "unknown"
    }
    #[cfg(not(target_os = "linux"))]
    {
        "unknown"
    }
}

/// Strictly allowlisted inputs for [`format_redacted_attempt_summary`].
#[derive(Debug, Clone)]
pub(crate) struct RedactedAttemptInput {
    pub(crate) runtime: RuntimeMediaProbe,
    pub(crate) is_fixture_scene: bool,
    pub(crate) status_label: &'static str,
    pub(crate) route: LinkRoute,
    pub(crate) video_peer_connected: bool,
    pub(crate) frames_rendered: u64,
    pub(crate) gpu_confirmed_frames: u64,
    pub(crate) recovery_epoch: u64,
    pub(crate) recovery_confirmed_frames: u64,
    pub(crate) zero_copy: bool,
    pub(crate) push_frame_errors: u64,
    pub(crate) drop_events: Option<u64>,
    pub(crate) fec_recovered: Option<u64>,
    pub(crate) needs_keyframe: Option<bool>,
    pub(crate) waterfall: WaterfallSummary,
}

/// Builds a concise, strictly allowlisted attempt summary safe to paste into issues or agent
/// triage without exposing peer names, IPs, session IDs, socket paths, or raw error strings.
#[must_use]
pub(crate) fn format_redacted_attempt_summary(input: &RedactedAttemptInput) -> String {
    let mode = if input.is_fixture_scene {
        "fixture"
    } else {
        "live"
    };
    let (host_media_observed, viewer_presented, fresh_after_recovery) = if input.is_fixture_scene {
        (TriState::Unknown, TriState::Unknown, "n/a")
    } else {
        // Viewer-side absence cannot prove the host produced no media, and empty waterfall
        // ticks do not prove host video arrived.
        let media_seen = input.gpu_confirmed_frames > 0 || input.frames_rendered > 0;
        let host_media = if media_seen {
            TriState::Yes
        } else {
            TriState::Unknown
        };
        // Only real compositor GPU completions count as presented; later push errors do not
        // erase an earlier confirmed presentation.
        let presented = if input.gpu_confirmed_frames > 0 {
            TriState::Yes
        } else if input.video_peer_connected
            || input.frames_rendered > 0
            || input.push_frame_errors > 0
        {
            TriState::No
        } else {
            TriState::Unknown
        };
        let fresh = if input.recovery_epoch == 0 {
            "n/a"
        } else if input.recovery_confirmed_frames > 0 {
            "yes"
        } else {
            "pending"
        };
        (host_media, presented, fresh)
    };
    // Standalone viewer state does not track an independent remote Stop RPC acknowledgement.
    let stop_confirmed = TriState::Unknown;

    let zero_copy = if !input.is_fixture_scene && input.gpu_confirmed_frames > 0 {
        if input.zero_copy { "true" } else { "false" }
    } else {
        "unknown"
    };
    let drops = input
        .drop_events
        .map_or_else(|| "unavailable".into(), |n| n.to_string());
    let fec = input
        .fec_recovered
        .map_or_else(|| "unavailable".into(), |n| n.to_string());
    let keyframe = match input.needs_keyframe {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    };
    let rtt_p50 = input
        .waterfall
        .rtt_p50_ms
        .map_or_else(|| "unavailable".into(), |v| format!("{v:.1}ms"));
    let rtt_p99 = input
        .waterfall
        .rtt_p99_ms
        .map_or_else(|| "unavailable".into(), |v| format!("{v:.1}ms"));

    format!(
        "Plugged-In Desktop attempt summary (redacted)\n\
         Mode: {mode}\n\
         OS: {}\n\
         Desktop version: {}\n\
         Launch media env hint: {}\n\
         Status: {}\n\
         Host media observed by viewer: {}\n\
         Viewer presented source: {} (fresh_after_recovery={fresh_after_recovery})\n\
         Exact attempt Stop confirmed: {}\n\
         Carrier: {} (relayed_capped={})\n\
         Zero-copy: {zero_copy}\n\
         Frames: gpu_confirmed={} submitted={} push_errors={}\n\
         Receiver counters: drops={drops} fec_recovered={fec} needs_keyframe={keyframe}\n\
         Waterfall: samples={} fps_mean={:.1} peak_mbps={:.2} rtt_p50={rtt_p50} rtt_p99={rtt_p99} cap_breaches={}\n\
         Sound: remote_consent=unknown local_trusted_sound_config={}",
        input.runtime.os,
        input.runtime.app_version,
        input.runtime.launch_media_env_hint,
        input.status_label,
        host_media_observed.as_str(),
        viewer_presented.as_str(),
        stop_confirmed.as_str(),
        input.route.label(),
        input.route.is_capped_recovery(),
        input.gpu_confirmed_frames,
        input.frames_rendered,
        input.push_frame_errors,
        input.waterfall.samples,
        input.waterfall.fps_mean,
        input.waterfall.bitrate_peak_mbps,
        input.waterfall.cap_breaches,
        input.runtime.local_trusted_sound_config,
    )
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
    fn waterfall_samples_caps_by_5s_window_even_at_1hz() {
        let mut hud = WaterfallHud::default();
        for s in 0..20u64 {
            assert!(hud.record(sample(s * 1000, 1000, 30.0, false)));
        }
        let view = hud.samples();
        assert_eq!(view.len(), 6); // 14s..=19s inclusive (5s span)
        assert_eq!(view.first().map(|s| s.ts_us), Some(14_000_000));
        assert_eq!(view.last().map(|s| s.ts_us), Some(19_000_000));
        assert_eq!(hud.recorded_len(), 20);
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

    /// Reference implementation of the pre-optimisation summary (full sort + heap `Vec`).
    fn legacy_summarise(samples: &[WaterfallSnapshot]) -> WaterfallSummary {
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

    fn assert_summary_matches_legacy(samples: &[WaterfallSnapshot]) {
        let optimised = WaterfallHud::summarise(samples);
        let legacy = legacy_summarise(samples);
        assert_eq!(optimised.samples, legacy.samples);
        assert_eq!(optimised.fps_mean, legacy.fps_mean);
        assert_eq!(optimised.bitrate_peak_mbps, legacy.bitrate_peak_mbps);
        assert_eq!(optimised.rtt_p50_ms, legacy.rtt_p50_ms);
        assert_eq!(optimised.rtt_p99_ms, legacy.rtt_p99_ms);
        assert_eq!(optimised.cap_breaches, legacy.cap_breaches);
        assert_eq!(optimised.idle_bins, legacy.idle_bins);
    }

    #[test]
    fn summary_matches_legacy_on_empty_single_and_unsorted_samples() {
        assert_summary_matches_legacy(&[]);
        assert_summary_matches_legacy(&[sample(0, 0, 0.0, false)]);
        assert_summary_matches_legacy(&[sample(0, 1000, 60.0, false)]);

        // Unsorted RTTs, mixed idle/breach flags, and duplicate values.
        let mut samples = Vec::new();
        let rtts_us = [7000u32, 500, 0, 3200, 1200, 9900, 1200, 40000, 0, 2500];
        for (i, &rtt) in rtts_us.iter().enumerate() {
            let mut s = sample(
                i as u64 * 100,
                (i as u32 * 700) % 2500,
                (i % 4) as f32 * 15.0,
                i % 2 == 0,
            );
            s.wire_rtt_us = rtt;
            samples.push(s);
        }
        assert_summary_matches_legacy(&samples);
        let summary = WaterfallHud::summarise(&samples);
        assert!(summary.rtt_p50_ms.is_some());
        assert!(summary.rtt_p99_ms >= summary.rtt_p50_ms);
    }

    #[test]
    fn summary_matches_legacy_on_full_window_and_heap_fallback() {
        // Full 50-bin HUD window with unsorted RTTs.
        let window: Vec<WaterfallSnapshot> = (0..WATERFALL_VIEW_BINS as u64)
            .map(|i| {
                let mut s = sample(
                    i * 100,
                    (i as u32 * 37) % 4000,
                    (i % 7) as f32 * 10.0,
                    i % 3 == 0,
                );
                s.wire_rtt_us = ((i as u32 * 977) % 25_000) + 1;
                s
            })
            .collect();
        assert_summary_matches_legacy(&window);

        // Full 60 s recorder capacity plus overflow past the stack scratch array.
        let full: Vec<WaterfallSnapshot> = (0..(RTT_SCRATCH_CAPACITY + 17) as u64)
            .map(|i| {
                let mut s = sample(
                    i * 100,
                    (i as u32 * 53) % 5000,
                    (i % 5) as f32 * 12.0,
                    i % 4 == 0,
                );
                s.wire_rtt_us = if i % 11 == 0 {
                    0
                } else {
                    ((i as u32 * 7919) % 80_000) + 1
                };
                s
            })
            .collect();
        assert_summary_matches_legacy(&full);

        // All-zero RTTs still yield no percentile.
        let zero_rtt: Vec<WaterfallSnapshot> = (0..WATERFALL_VIEW_BINS as u64)
            .map(|i| {
                let mut s = sample(i * 100, 500, 30.0, false);
                s.wire_rtt_us = 0;
                s
            })
            .collect();
        assert_summary_matches_legacy(&zero_rtt);
        assert_eq!(WaterfallHud::summarise(&zero_rtt).rtt_p50_ms, None);
    }

    #[test]
    fn view_ring_samples_match_full_recorder_filter() {
        let mut hud = WaterfallHud::default();
        // Irregular spacing plus a long run beyond the 50-bin view and the 51-slot ring.
        let mut ts_ms = 0_u64;
        for i in 0..120_u64 {
            hud.record(sample(ts_ms, 1000 + i as u32, 30.0, i % 2 == 0));
            ts_ms += if i % 9 == 0 { 1000 } else { 100 };
        }
        // 1 Hz background samples still obey the 5 s window, not 50 bins.
        let mut slow = WaterfallHud::default();
        for s in 0..20_u64 {
            slow.record(sample(s * 1000, 1000, 30.0, false));
        }
        for h in [&hud, &slow] {
            let mut expected = h.recorder.to_vec();
            if let Some(latest_ts) = expected.last().map(|s| s.ts_us) {
                let cutoff = latest_ts.saturating_sub(WATERFALL_VIEW_WINDOW_US);
                expected.retain(|s| s.ts_us >= cutoff);
            }
            let skip = expected.len().saturating_sub(WATERFALL_VIEW_BINS);
            expected.drain(..skip);
            assert_eq!(h.samples(), expected);
        }
    }

    #[test]
    fn redacted_attempt_summary_distinguishes_fixtures_submissions_compositor_and_recovery() {
        let runtime = RuntimeMediaProbe {
            os: "linux",
            app_version: "0.2.0",
            launch_media_env_hint: "system_mesa_first_with_gst_registry_env",
            local_trusted_sound_config: "absent",
        };
        // Fixture scenes must never claim live host media or compositor presentation.
        let fixture = format_redacted_attempt_summary(&RedactedAttemptInput {
            runtime,
            is_fixture_scene: true,
            status_label: "live",
            route: LinkRoute::live(CarrierTier::DirectLan, NetworkPath::DirectLan),
            video_peer_connected: true,
            frames_rendered: 4820,
            gpu_confirmed_frames: 4820,
            recovery_epoch: 0,
            recovery_confirmed_frames: 0,
            zero_copy: true,
            push_frame_errors: 0,
            drop_events: Some(0),
            fec_recovered: Some(0),
            needs_keyframe: Some(false),
            waterfall: WaterfallSummary::default(),
        });
        assert!(fixture.contains("Mode: fixture"));
        assert!(fixture.contains("Host media observed by viewer: unknown"));
        assert!(fixture.contains("Viewer presented source: unknown (fresh_after_recovery=n/a)"));
        assert!(fixture.contains("Zero-copy: unknown"));

        // Connected with empty waterfall samples keeps Host media observed = unknown (never no).
        let connected_no_media = format_redacted_attempt_summary(&RedactedAttemptInput {
            runtime,
            is_fixture_scene: false,
            status_label: "waiting",
            route: LinkRoute::live(CarrierTier::TailscaleDirect, NetworkPath::TailscaleDirect),
            video_peer_connected: true,
            frames_rendered: 0,
            gpu_confirmed_frames: 0,
            recovery_epoch: 0,
            recovery_confirmed_frames: 0,
            zero_copy: false,
            push_frame_errors: 0,
            drop_events: Some(0),
            fec_recovered: None,
            needs_keyframe: None,
            waterfall: WaterfallSummary {
                samples: 5,
                ..WaterfallSummary::default()
            },
        });
        assert!(connected_no_media.contains("Host media observed by viewer: unknown"));
        assert!(connected_no_media.contains("Viewer presented source: no"));

        // Occluded submission (`frames_rendered > 0`) without compositor GPU completion is NOT presented.
        let occluded = format_redacted_attempt_summary(&RedactedAttemptInput {
            runtime,
            is_fixture_scene: false,
            status_label: "live",
            route: LinkRoute::live(CarrierTier::DirectLan, NetworkPath::DirectLan),
            video_peer_connected: true,
            frames_rendered: 15,
            gpu_confirmed_frames: 0,
            recovery_epoch: 0,
            recovery_confirmed_frames: 0,
            zero_copy: true,
            push_frame_errors: 0,
            drop_events: Some(0),
            fec_recovered: Some(0),
            needs_keyframe: Some(false),
            waterfall: WaterfallSummary::default(),
        });
        assert!(occluded.contains("Host media observed by viewer: yes"));
        assert!(occluded.contains("Viewer presented source: no"));

        // Confirmed compositor presentation survives later push errors and tracks fresh recovery.
        let reconnecting = format_redacted_attempt_summary(&RedactedAttemptInput {
            runtime,
            is_fixture_scene: false,
            status_label: "reconnecting",
            route: LinkRoute::live(CarrierTier::DirectLan, NetworkPath::DirectLan),
            video_peer_connected: true,
            frames_rendered: 120,
            gpu_confirmed_frames: 118,
            recovery_epoch: 1,
            recovery_confirmed_frames: 0,
            zero_copy: true,
            push_frame_errors: 2,
            drop_events: Some(1),
            fec_recovered: Some(2),
            needs_keyframe: Some(true),
            waterfall: WaterfallSummary {
                samples: 10,
                fps_mean: 60.0,
                bitrate_peak_mbps: 14.5,
                rtt_p50_ms: Some(5.2),
                rtt_p99_ms: Some(7.8),
                cap_breaches: 0,
                idle_bins: 0,
            },
        });
        assert!(reconnecting.contains("Host media observed by viewer: yes"));
        assert!(
            reconnecting.contains("Viewer presented source: yes (fresh_after_recovery=pending)")
        );
        assert!(reconnecting.contains("Exact attempt Stop confirmed: unknown"));
        assert!(reconnecting.contains("Frames: gpu_confirmed=118 submitted=120 push_errors=2"));
        assert_eq!(
            classify_linux_media_env_hint(true, "/opt/amdgpu/lib:/usr/lib/x86_64-linux-gnu", true),
            "vendor_amdgpu_shadow_risk"
        );
    }
}
