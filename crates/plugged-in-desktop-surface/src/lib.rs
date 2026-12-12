//! Isolated zero-copy `VideoFrame` + [`plugged_in_wgpu::HeadlessVideoRenderer`] (`Nv12Renderer`)
//! bridge into Rune's [`rune_media::NativeSurface`].
//!
//! Keeping this bridge in its own tiny crate allows `plugged-in-desktop` itself to stay
//! `#![forbid(unsafe_code)]` while still pushing zero-copy macOS `IOSurface` frames and
//! GPU-rendered `plugged-in-wgpu::Nv12Renderer` frames (10-bit `P422_10` / Linux `DMA-BUF`).

pub mod geometry;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use plugged_in_media::{
    ColorMatrix, FrameBacking, PixelFormat, VideoFrame, generate_test_card_with_format,
    now_monotonic_us,
};
use plugged_in_wgpu::{GpuRenderTiming, HeadlessVideoRenderer};
use rune_media::NativeSurface;
use rune_media::native_surface::{ByteFrame, ColorGamut, ColorInfo, Format, Matrix, Transfer};

/// Colour description for untagged/sRGB frames: BT.709 YCbCr matrix, sRGB transfer and
/// BT.709/sRGB primaries (Rune's `ColorInfo::gamut`, which Rune `1f013266` made explicit).
const BT709_SRGB: ColorInfo = ColorInfo {
    matrix: Matrix::Bt709,
    transfer: Transfer::Srgb,
    gamut: ColorGamut::Srgb,
};

/// Colour description for Apple VideoToolbox-decoded 10-bit `P422_10` frames, which are tagged
/// with BT.709 transfer and converted YUV→BGRA by `plugged-in-wgpu::Nv12Renderer` without
/// altering the transfer curve.
const BT709_TRANSFER: ColorInfo = ColorInfo {
    matrix: Matrix::Bt709,
    transfer: Transfer::Bt709,
    gamut: ColorGamut::Srgb,
};

#[inline]
const fn color_info_for_frame(frame: &VideoFrame) -> ColorInfo {
    match frame.pixel_format {
        PixelFormat::P422_10 => BT709_TRANSFER,
        _ => BT709_SRGB,
    }
}

/// Install a compositor/GPU completion observer on a Rune [`NativeSurface`] that invokes
/// `on_presented(frame_id, present_ts_us)` once per newly completed `frame_id` when Metal/Vulkan
/// finishes drawing the frame (`FrameTiming::completed_at.is_some()`).
///
/// Keeping this helper inside `plugged-in-desktop-surface` lets `plugged-in-desktop` wire true
/// GPU presentation confirmation into `plugged_in_session::ScreenShareHandle::frame_presented`
/// while preserving `#![forbid(unsafe_code)]`.
pub fn install_frame_presented_observer<F>(surface: &NativeSurface, on_presented: F)
where
    F: Fn(u32, u64) + Send + Sync + 'static,
{
    let last_presented_id = Arc::new(AtomicU64::new(u64::MAX));
    surface.set_observer(Arc::new(move |timing| {
        let Some(completed_at) = timing.completed_at else {
            return;
        };
        let Ok(frame_id) = u32::try_from(timing.frame_id) else {
            return;
        };
        if last_presented_id.swap(timing.frame_id, Ordering::AcqRel) == timing.frame_id {
            return;
        }
        let lag_us = u64::try_from(completed_at.elapsed().as_micros()).unwrap_or(0);
        let present_ts_us = now_monotonic_us().saturating_sub(lag_us);
        on_presented(frame_id, present_ts_us);
    }));
}

/// Result of presenting a decoded [`VideoFrame`] into Rune's [`NativeSurface`].
#[derive(Clone, Copy, Debug)]
pub struct SurfacePushResult {
    pub used_zero_copy: bool,
    pub used_nv12_renderer: bool,
    pub gpu_timing: Option<GpuRenderTiming>,
}

/// Stateful presenter bridging `plugged-in-media` frames + `plugged-in-wgpu::Nv12Renderer`
/// into a Rune [`NativeSurface`].
pub struct RuneVideoBridge {
    /// Dedicated `wgpu` `Nv12Renderer` (used for 10-bit `P422_10` GPU conversion, Linux `DMA-BUF`
    /// Vulkan import, and `--verify` oracle rendering).
    wgpu_renderer: Option<HeadlessVideoRenderer>,
}

impl std::fmt::Debug for RuneVideoBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuneVideoBridge")
            .field("has_wgpu_renderer", &self.wgpu_renderer.is_some())
            .finish()
    }
}

impl RuneVideoBridge {
    /// Create a bridge backed by `plugged-in-wgpu::HeadlessVideoRenderer` (`Nv12Renderer`)
    /// rendering directly into native `Bgra8Unorm` so Linux DMA-BUF / 10-bit GPU readback
    /// feeds Rune's `Format::Bgra` surface with zero CPU channel swap.
    pub async fn new() -> Result<Self, String> {
        let renderer = HeadlessVideoRenderer::new_bgra()
            .await
            .map_err(|e| format!("init plugged-in-wgpu HeadlessVideoRenderer (BGRA8): {e}"))?;
        Ok(Self {
            wgpu_renderer: Some(renderer),
        })
    }

    /// Lightweight bridge without initializing a secondary `wgpu` device (for `--snap` scenes).
    pub fn without_wgpu() -> Self {
        Self {
            wgpu_renderer: None,
        }
    }

    pub fn gpu_adapter_label(&self) -> String {
        match &self.wgpu_renderer {
            Some(r) => format!("{} ({})", r.adapter_name(), r.backend_name()),
            None => "Rune NativeSurface".into(),
        }
    }

    fn render_via_nv12_renderer(
        renderer: &mut HeadlessVideoRenderer,
        surface: &NativeSurface,
        frame: &VideoFrame,
    ) -> Result<SurfacePushResult, String> {
        let timing = renderer
            .render_frame(frame)
            .map_err(|e| format!("plugged-in-wgpu render_frame: {e}"))?;
        let bgra = renderer
            .readback_bytes()
            .map_err(|e| format!("plugged-in-wgpu readback: {e}"))?;
        let bf = ByteFrame {
            width: frame.width,
            height: frame.height,
            format: Format::Bgra,
            color: color_info_for_frame(frame),
            planes: [bgra, Vec::new()],
        };
        surface.push_bytes(bf, u64::from(frame.frame_id))?;
        Ok(SurfacePushResult {
            // Honest telemetry: GPU input may be zero-copy, but readback + push_bytes re-uploads to Rune.
            used_zero_copy: false,
            used_nv12_renderer: true,
            gpu_timing: Some(timing),
        })
    }

    /// Push a decoded [`VideoFrame`] into `surface`:
    /// - macOS 8-bit `Nv12` `IOSurface`: **zero-copy** directly into Rune's Metal `NativeSurface`.
    /// - macOS 10-bit `P422_10` or Linux `DMA-BUF`: GPU-rendered via **`plugged-in-wgpu::Nv12Renderer`**
    ///   and handed to Rune as packed BGRA8 (honestly marked `used_zero_copy: false`).
    /// - Portable CPU NV12: uploaded once via `NativeSurface::push_bytes`.
    pub fn push_frame(
        &mut self,
        surface: &NativeSurface,
        frame: &VideoFrame,
    ) -> Result<SurfacePushResult, String> {
        // 1. Fast path: macOS 8-bit NV12 IOSurface -> Rune zero-copy CoreVideo PixelBuffer!
        #[cfg(target_os = "macos")]
        if frame.pixel_format == PixelFormat::Nv12
            && let FrameBacking::MacPixelBuffer(pb) = &frame.backing
            && pb.has_iosurface()
        {
            // SAFETY: `pb.raw_pixel_buffer()` is a live, immutable VideoToolbox-decoded
            // `CVPixelBufferRef`; `PixelBuffer::from_raw` retains it for Rune's GPU lifetime.
            let rune_pb = unsafe {
                rune_media::native_surface::macos::PixelBuffer::from_raw(pb.raw_pixel_buffer())
            }?;
            surface.push(rune_pb, u64::from(frame.frame_id))?;
            return Ok(SurfacePushResult {
                used_zero_copy: true,
                used_nv12_renderer: false,
                gpu_timing: None,
            });
        }

        // 2. GPU shader path via `plugged-in-wgpu::Nv12Renderer` (10-bit P422_10 or Linux DMA-BUF).
        #[cfg(target_os = "linux")]
        let is_linux_dmabuf = matches!(&frame.backing, FrameBacking::LinuxDmabuf(_));
        #[cfg(not(target_os = "linux"))]
        let is_linux_dmabuf = false;
        let needs_nv12_renderer = frame.pixel_format == PixelFormat::P422_10 || is_linux_dmabuf;
        if needs_nv12_renderer && let Some(ref mut renderer) = self.wgpu_renderer {
            return Self::render_via_nv12_renderer(renderer, surface, frame);
        }

        // 3. Portable CPU NV12 path -> single upload into Rune's NV12 shader.
        let mut y_out = Vec::new();
        let mut uv_out = Vec::new();
        let fmt = match frame.matrix {
            ColorMatrix::Bt709Full => Format::Nv12Full,
            ColorMatrix::Bt709Video => Format::Nv12Video,
        };
        frame
            .with_nv12_planes(|p| {
                let w = p.width as usize;
                let h = p.height as usize;
                let uv_h = h / 2;
                y_out.reserve_exact(w * h);
                uv_out.reserve_exact(w * uv_h);
                for row in 0..h {
                    y_out.extend_from_slice(&p.y_plane[row * p.y_stride..row * p.y_stride + w]);
                }
                for row in 0..uv_h {
                    uv_out.extend_from_slice(&p.uv_plane[row * p.uv_stride..row * p.uv_stride + w]);
                }
            })
            .map_err(|e| format!("extract NV12 planes: {e}"))?;

        let bf = ByteFrame {
            width: frame.width,
            height: frame.height,
            format: fmt,
            color: color_info_for_frame(frame),
            planes: [y_out, uv_out],
        };
        surface.push_bytes(bf, u64::from(frame.frame_id))?;
        Ok(SurfacePushResult {
            used_zero_copy: false,
            used_nv12_renderer: false,
            gpu_timing: None,
        })
    }

    /// Render a deterministic BT.709 NV12 test card through `plugged-in-wgpu::Nv12Renderer`
    /// (when initialized) or directly as NV12 bytes into `surface` for `--snap` headless scenes.
    pub fn push_test_card(
        &mut self,
        surface: &NativeSurface,
        width: u32,
        height: u32,
        frame_id: u32,
    ) -> Result<SurfacePushResult, String> {
        let (nv12, _) = generate_test_card_with_format(width, height, frame_id, PixelFormat::Nv12);
        let frame = VideoFrame {
            frame_id,
            width,
            height,
            pixel_format: PixelFormat::Nv12,
            matrix: ColorMatrix::Bt709Full,
            is_keyframe: true,
            capture_ts_us: 0,
            decode_done_us: 0,
            backing: FrameBacking::CpuNv12(nv12),
        };
        if let Some(ref mut renderer) = self.wgpu_renderer {
            return Self::render_via_nv12_renderer(renderer, surface, &frame);
        }
        self.push_frame(surface, &frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_renderer_bridge_pushes_test_card_into_rune_native_surface() {
        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();
        let res = bridge
            .push_test_card(&surface, 320, 240, 7)
            .expect("push NV12 test card into NativeSurface");
        assert!(!res.used_nv12_renderer);
        assert!(surface.latest().is_some());

        // Also exercise the real `plugged-in-wgpu::Nv12Renderer` GPU pipeline path!
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio current_thread");
        let mut gpu_bridge = rt
            .block_on(RuneVideoBridge::new())
            .expect("init RuneVideoBridge with plugged-in-wgpu::Nv12Renderer");
        let gpu_res = gpu_bridge
            .push_test_card(&surface, 320, 240, 8)
            .expect("render via Nv12Renderer into NativeSurface");
        assert!(gpu_res.used_nv12_renderer);
        assert!(gpu_res.gpu_timing.is_some());
    }

    #[test]
    fn p422_10_frames_preserve_bt709_transfer_while_untagged_nv12_uses_srgb_fallback() {
        let (nv12, _) = generate_test_card_with_format(320, 240, 1, PixelFormat::Nv12);
        let nv12_frame = VideoFrame {
            frame_id: 1,
            width: 320,
            height: 240,
            pixel_format: PixelFormat::Nv12,
            matrix: ColorMatrix::Bt709Full,
            is_keyframe: true,
            capture_ts_us: 0,
            decode_done_us: 0,
            backing: FrameBacking::CpuNv12(nv12),
        };
        assert_eq!(color_info_for_frame(&nv12_frame), BT709_SRGB);

        let mut p422_frame = nv12_frame;
        p422_frame.pixel_format = PixelFormat::P422_10;
        assert_eq!(color_info_for_frame(&p422_frame), BT709_TRANSFER);
    }

    #[test]
    fn frame_presented_observer_installs_cleanly_on_native_surface() {
        let surface = NativeSurface::new();
        assert!(!surface.observed());
        install_frame_presented_observer(&surface, |_frame_id, _ts_us| {});
        assert!(surface.observed());
    }
}
