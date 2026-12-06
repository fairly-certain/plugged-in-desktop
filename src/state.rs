//! Application state, 4 Hz telemetry snapshots, and deterministic `--snap` headless scenes.

use plugged_in_desktop_surface::RuneVideoBridge;
use rune::{ColorScheme, NativeSurface};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionStatus {
    Waiting,
    Live,
    IdleSkipping,
    Degraded,
}

impl ConnectionStatus {
    #[must_use]
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Waiting => "WAITING FOR PEER",
            Self::Live => "LIVE HARDWARE STREAM",
            Self::IdleSkipping => "IDLE 0.00 MBPS",
            Self::Degraded => "FEC RECOVERY ACTIVE",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct StreamTelemetry {
    pub(crate) peer_label: String,
    pub(crate) transport_label: String,
    pub(crate) codec_label: String,
    pub(crate) gpu_label: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) fps: f64,
    pub(crate) bitrate_mbps: f64,
    pub(crate) decode_ms: f64,
    pub(crate) gpu_ms: f64,
    pub(crate) zero_copy: bool,
    pub(crate) used_nv12_renderer: bool,
    pub(crate) frames_rendered: u64,
    pub(crate) fec_recovered: u64,
}

impl Default for StreamTelemetry {
    fn default() -> Self {
        Self {
            peer_label: "listening on 0.0.0.0:24940".into(),
            transport_label: "QUIC Split Control+Media (WMM VI/VO)".into(),
            codec_label: "HEVC HW".into(),
            gpu_label: "Rune NativeSurface + plugged-in-wgpu".into(),
            width: 1920,
            height: 1080,
            fps: 0.0,
            bitrate_mbps: 0.0,
            decode_ms: 0.0,
            gpu_ms: 0.0,
            zero_copy: false,
            used_nv12_renderer: false,
            frames_rendered: 0,
            fec_recovered: 0,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ViewerState {
    pub(crate) surface: NativeSurface,
    pub(crate) status: ConnectionStatus,
    pub(crate) telemetry: StreamTelemetry,
    pub(crate) show_hud: bool,
    pub(crate) appearance: ColorScheme,
    pub(crate) listen_addr: String,
}

impl Default for ViewerState {
    fn default() -> Self {
        Self {
            surface: NativeSurface::new(),
            status: ConnectionStatus::Waiting,
            telemetry: StreamTelemetry::default(),
            show_hud: true,
            appearance: ColorScheme::Dark,
            listen_addr: "0.0.0.0:24940".into(),
        }
    }
}

impl ViewerState {
    #[must_use]
    pub(crate) fn live(surface: NativeSurface, listen_addr: String) -> Self {
        let mut s = Self {
            surface,
            listen_addr: listen_addr.clone(),
            ..Self::default()
        };
        s.telemetry.peer_label = format!("listening on {listen_addr}");
        s
    }

    #[must_use]
    pub(crate) fn scene_viewer_live() -> Self {
        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();
        let _ = bridge.push_test_card(&surface, 1280, 720, 42);
        Self {
            surface,
            status: ConnectionStatus::Live,
            telemetry: StreamTelemetry {
                peer_label: "maybe (192.168.0.65)".into(),
                transport_label: "Wi-Fi 6 Direct LAN (QUIC Media)".into(),
                codec_label: "HEVC 4:2:0 HW".into(),
                gpu_label: "Zero-Copy IOSurface / DMA-BUF + Nv12Renderer".into(),
                width: 1920,
                height: 1080,
                fps: 120.0,
                bitrate_mbps: 18.4,
                decode_ms: 2.85,
                gpu_ms: 0.47,
                zero_copy: true,
                used_nv12_renderer: true,
                frames_rendered: 4820,
                fec_recovered: 0,
            },
            show_hud: true,
            appearance: ColorScheme::Dark,
            listen_addr: "0.0.0.0:24940".into(),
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
        s.telemetry.fps = 60.0;
        s.telemetry.bitrate_mbps = 9.2;
        s.telemetry.fec_recovered = 14;
        s
    }

    #[must_use]
    pub(crate) fn scene_connect() -> Self {
        Self::default()
    }
}
