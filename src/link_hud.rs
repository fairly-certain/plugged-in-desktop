//! Carrier tier badge, `Relayed · Low-Bandwidth` capped-recovery pill and the toggleable
//! 10 Hz Waterfall Diagnostics / Stress HUD (ADR-006).
//!
//! Pure state only: no I/O, no clocks. The viewer feeds it the transport kind reported by
//! `plugged-in-session` (or a canonical [`NetworkPath`]) and periodic stats snapshots.

use std::collections::VecDeque;

use plugged_in_protocol::NetworkPath;
use plugged_in_session::SessionTransportKind;

/// `CappedRecovery` video bitrate ceiling while media is relayed (ADR-006 §5).
pub(crate) const CAPPED_RECOVERY_MAX_MBPS: f64 = 1.5;
/// `CappedRecovery` frame-rate ceiling while media is relayed (ADR-006 §5).
pub(crate) const CAPPED_RECOVERY_MAX_FPS: f64 = 30.0;
/// Exact HUD pill text every viewer shows while capped (U+00B7 middle dot).
pub(crate) const RELAYED_LOW_BANDWIDTH_LABEL: &str = "Relayed · Low-Bandwidth";
/// Waterfall bin width: one sample per 100 ms (10 Hz).
pub(crate) const WATERFALL_SAMPLE_INTERVAL_MS: u64 = 100;
/// Waterfall history depth: 5 s at 10 Hz.
pub(crate) const WATERFALL_CAPACITY: usize = 50;
/// Floating-point slack when checking a sample against the caps.
const CAP_EPSILON: f64 = 0.05;

/// Media carrier tier (ADR-006 §4). Additive to the frozen 6-state [`NetworkPath`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CarrierTier {
    #[default]
    DirectLan,
    TailnetDirect,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "reported once the Stage 2 plugged-in pin exposes iroh carriers"
        )
    )]
    IrohDirect,
    IrohRelay,
}

impl CarrierTier {
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::DirectLan => "Direct LAN",
            Self::TailnetDirect => "Tailnet Direct",
            Self::IrohDirect => "Iroh P2P",
            Self::IrohRelay => "Iroh Relay",
        }
    }
}

/// Carrier tier plus whether the media path is relayed (DERP, peer relay or `iroh` relay).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct LinkRoute {
    pub(crate) tier: CarrierTier,
    pub(crate) relayed: bool,
}

impl LinkRoute {
    #[must_use]
    pub(crate) const fn new(tier: CarrierTier, relayed: bool) -> Self {
        Self {
            tier,
            relayed: relayed || matches!(tier, CarrierTier::IrohRelay),
        }
    }

    /// Map the transport kind `plugged-in-session` reports today.
    #[must_use]
    pub(crate) const fn from_session_kind(kind: SessionTransportKind) -> Self {
        match kind {
            SessionTransportKind::DirectLan => Self::new(CarrierTier::DirectLan, false),
            SessionTransportKind::TailscaleDirect => Self::new(CarrierTier::TailnetDirect, false),
            SessionTransportKind::DerpRelay => Self::new(CarrierTier::TailnetDirect, true),
        }
    }

    /// Map a canonical `NetworkPath` (Tailscale-observed route). `Idle` / `Unavailable` carry
    /// no media and return `None`.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "fed by NetworkPath once the Stage 2 plugged-in pin reports it per session"
        )
    )]
    #[must_use]
    pub(crate) fn from_network_path(path: &NetworkPath) -> Option<Self> {
        match path {
            NetworkPath::DirectLan => Some(Self::new(CarrierTier::DirectLan, false)),
            NetworkPath::TailscaleDirect => Some(Self::new(CarrierTier::TailnetDirect, false)),
            NetworkPath::TailscalePeerRelay | NetworkPath::TailscaleDerp { .. } => {
                Some(Self::new(CarrierTier::TailnetDirect, true))
            }
            NetworkPath::Idle | NetworkPath::Unavailable => None,
        }
    }

    /// Default-on Tier 3B `CappedRecovery` applies whenever media is relayed.
    #[must_use]
    pub(crate) const fn capped_recovery(self) -> bool {
        self.relayed
    }

    /// Pill text shown while capped, `None` on direct tiers.
    #[must_use]
    pub(crate) const fn recovery_pill(self) -> Option<&'static str> {
        if self.capped_recovery() {
            Some(RELAYED_LOW_BANDWIDTH_LABEL)
        } else {
            None
        }
    }
}

/// One 100 ms waterfall bin.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct WaterfallSample {
    pub(crate) at_ms: u64,
    pub(crate) fps: f64,
    pub(crate) bitrate_mbps: f64,
    pub(crate) rtt_ms: f64,
    pub(crate) decode_ms: f64,
    pub(crate) gpu_ms: f64,
    pub(crate) fec_recovered: u64,
    pub(crate) capped: bool,
}

impl WaterfallSample {
    /// `true` when this sample was taken while capped and exceeds a cap.
    #[must_use]
    pub(crate) fn breaches_cap(&self) -> bool {
        self.capped
            && (self.bitrate_mbps > CAPPED_RECOVERY_MAX_MBPS + CAP_EPSILON
                || self.fps > CAPPED_RECOVERY_MAX_FPS + CAP_EPSILON)
    }
}

/// Aggregates over the current waterfall window.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct WaterfallSummary {
    pub(crate) samples: usize,
    pub(crate) fps_mean: f64,
    pub(crate) bitrate_peak_mbps: f64,
    pub(crate) rtt_p50_ms: f64,
    pub(crate) rtt_p99_ms: f64,
    pub(crate) cap_breaches: usize,
    pub(crate) idle_bins: usize,
}

/// Toggleable 10 Hz waterfall diagnostics and stress HUD.
#[derive(Debug, Clone, Default)]
pub(crate) struct WaterfallHud {
    pub(crate) visible: bool,
    samples: VecDeque<WaterfallSample>,
}

impl WaterfallHud {
    pub(crate) fn toggle(&mut self) {
        self.visible = !self.visible;
    }

    /// Record a sample, keeping at most one per 100 ms bin. Returns `true` when stored.
    pub(crate) fn record(&mut self, sample: WaterfallSample) -> bool {
        if let Some(last) = self.samples.back()
            && sample.at_ms < last.at_ms.saturating_add(WATERFALL_SAMPLE_INTERVAL_MS)
        {
            return false;
        }
        if self.samples.len() == WATERFALL_CAPACITY {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        true
    }

    pub(crate) fn clear(&mut self) {
        self.samples.clear();
    }

    /// Samples oldest first.
    pub(crate) fn samples(&self) -> impl Iterator<Item = &WaterfallSample> {
        self.samples.iter()
    }

    #[must_use]
    pub(crate) fn summary(&self) -> WaterfallSummary {
        let n = self.samples.len();
        if n == 0 {
            return WaterfallSummary::default();
        }
        let mut rtts: Vec<f64> = self.samples.iter().map(|s| s.rtt_ms).collect();
        rtts.sort_by(f64::total_cmp);
        let pct = |q: f64| -> f64 {
            let idx = ((n - 1) as f64 * q).round() as usize;
            rtts[idx.min(n - 1)]
        };
        WaterfallSummary {
            samples: n,
            fps_mean: self.samples.iter().map(|s| s.fps).sum::<f64>() / n as f64,
            bitrate_peak_mbps: self
                .samples
                .iter()
                .map(|s| s.bitrate_mbps)
                .fold(0.0, f64::max),
            rtt_p50_ms: pct(0.50),
            rtt_p99_ms: pct(0.99),
            cap_breaches: self.samples.iter().filter(|s| s.breaches_cap()).count(),
            idle_bins: self
                .samples
                .iter()
                .filter(|s| s.bitrate_mbps <= f64::EPSILON)
                .count(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(at_ms: u64, bitrate: f64, fps: f64, capped: bool) -> WaterfallSample {
        WaterfallSample {
            at_ms,
            fps,
            bitrate_mbps: bitrate,
            rtt_ms: at_ms as f64 / 100.0,
            capped,
            ..WaterfallSample::default()
        }
    }

    #[test]
    fn relayed_routes_enter_capped_recovery_with_exact_pill_text() {
        let derp = LinkRoute::from_session_kind(SessionTransportKind::DerpRelay);
        assert_eq!(derp.tier, CarrierTier::TailnetDirect);
        assert!(derp.capped_recovery());
        assert_eq!(derp.recovery_pill(), Some("Relayed · Low-Bandwidth"));

        let iroh_relay = LinkRoute::new(CarrierTier::IrohRelay, false);
        assert!(iroh_relay.capped_recovery());

        for kind in [
            SessionTransportKind::DirectLan,
            SessionTransportKind::TailscaleDirect,
        ] {
            let route = LinkRoute::from_session_kind(kind);
            assert!(!route.capped_recovery());
            assert_eq!(route.recovery_pill(), None);
        }
        assert!(!LinkRoute::new(CarrierTier::IrohDirect, false).capped_recovery());
    }

    #[test]
    fn network_path_maps_to_carrier_and_relay_flag() {
        let derp = NetworkPath::TailscaleDerp {
            region: "lhr".into(),
        };
        assert_eq!(
            LinkRoute::from_network_path(&derp),
            Some(LinkRoute::new(CarrierTier::TailnetDirect, true))
        );
        assert!(
            LinkRoute::from_network_path(&NetworkPath::TailscalePeerRelay)
                .is_some_and(LinkRoute::capped_recovery)
        );
        assert_eq!(
            LinkRoute::from_network_path(&NetworkPath::DirectLan),
            Some(LinkRoute::new(CarrierTier::DirectLan, false))
        );
        assert_eq!(LinkRoute::from_network_path(&NetworkPath::Idle), None);
        assert_eq!(
            LinkRoute::from_network_path(&NetworkPath::Unavailable),
            None
        );
    }

    #[test]
    fn carrier_labels_match_adr_006() {
        assert_eq!(CarrierTier::DirectLan.label(), "Direct LAN");
        assert_eq!(CarrierTier::TailnetDirect.label(), "Tailnet Direct");
        assert_eq!(CarrierTier::IrohDirect.label(), "Iroh P2P");
        assert_eq!(CarrierTier::IrohRelay.label(), "Iroh Relay");
    }

    #[test]
    fn waterfall_keeps_one_sample_per_100ms_bin_and_caps_history() {
        let mut hud = WaterfallHud::default();
        assert!(hud.record(sample(0, 1.0, 30.0, true)));
        assert!(!hud.record(sample(40, 1.0, 30.0, true)));
        assert!(hud.record(sample(100, 1.0, 30.0, true)));
        for i in 2..(WATERFALL_CAPACITY as u64 + 10) {
            hud.record(sample(i * 100, 1.0, 30.0, true));
        }
        assert_eq!(hud.samples().count(), WATERFALL_CAPACITY);
        assert_eq!(hud.samples().next().map(|s| s.at_ms), Some(1_000));
    }

    #[test]
    fn waterfall_summary_counts_cap_breaches_and_idle_bins() {
        let mut hud = WaterfallHud::default();
        hud.record(sample(0, 1.4, 30.0, true));
        hud.record(sample(100, 2.4, 30.0, true));
        hud.record(sample(200, 1.0, 60.0, true));
        hud.record(sample(300, 0.0, 0.0, true));
        hud.record(sample(400, 18.0, 120.0, false));
        let s = hud.summary();
        assert_eq!(s.samples, 5);
        assert_eq!(s.cap_breaches, 2);
        assert_eq!(s.idle_bins, 1);
        assert!((s.bitrate_peak_mbps - 18.0).abs() < f64::EPSILON);
        assert!(s.rtt_p99_ms >= s.rtt_p50_ms);
    }

    #[test]
    fn toggle_and_clear() {
        let mut hud = WaterfallHud::default();
        assert!(!hud.visible);
        hud.toggle();
        assert!(hud.visible);
        hud.record(sample(0, 1.0, 30.0, false));
        hud.clear();
        assert_eq!(hud.summary(), WaterfallSummary::default());
    }
}
