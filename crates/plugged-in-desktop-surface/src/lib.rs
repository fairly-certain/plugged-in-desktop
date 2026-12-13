//! Isolated zero-copy `VideoFrame` + [`plugged_in_wgpu::HeadlessVideoRenderer`] (`Nv12Renderer`)
//! bridge into Rune's [`rune_media::NativeSurface`].
//!
//! Keeping this bridge in its own tiny crate allows `plugged-in-desktop` itself to stay
//! `#![forbid(unsafe_code)]` while still pushing zero-copy macOS `IOSurface` frames, zero-copy
//! Linux Vulkan `DMA-BUF` NV12 frames, and GPU-rendered `plugged-in-wgpu::Nv12Renderer` fallback
//! frames (10-bit `P422_10` / unsupported Linux `DMA-BUF` modifiers).

pub mod geometry;

use std::sync::Arc;
#[cfg(any(target_os = "linux", test))]
use std::sync::Mutex;
#[cfg(any(target_os = "linux", test))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};

use plugged_in_media::{
    ColorMatrix, FrameBacking, PixelFormat, VideoFrame, generate_test_card_with_format,
    now_monotonic_us,
};
use plugged_in_wgpu::{GpuRenderTiming, HeadlessVideoRenderer};
use rune_media::NativeSurface;
use rune_media::native_surface::{ByteFrame, ColorGamut, ColorInfo, Format, Matrix, Transfer};

/// DRM fourcc for 8-bit 4:2:0 biplanar NV12 (`"NV12"`).
#[cfg(any(target_os = "linux", test))]
const DRM_FORMAT_NV12_FOURCC: u32 = u32::from_le_bytes(*b"NV12");
/// `DRM_FORMAT_MOD_INVALID`: implicit/invalid modifier forbidden by `VK_EXT_image_drm_format_modifier`.
#[cfg(any(target_os = "linux", test))]
const DRM_FORMAT_MOD_INVALID_SENTINEL: u64 = 0x00ff_ffff_ffff_ffff;

#[cfg(target_os = "linux")]
const _: () = {
    assert!(DRM_FORMAT_NV12_FOURCC == rune_media::native_surface::linux::DRM_FORMAT_NV12);
    assert!(
        DRM_FORMAT_MOD_INVALID_SENTINEL
            == rune_media::native_surface::linux::DRM_FORMAT_MOD_INVALID
    );
};

/// Validated metadata for a 2-plane NV12 Linux DMA-BUF frame before FD duplication.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ValidatedNv12Dmabuf {
    width: u32,
    height: u32,
    modifier: u64,
    y_offset: u32,
    y_stride: u32,
    uv_offset: u32,
    uv_stride: u32,
}

/// Raw plane/format descriptor extracted from `LinuxDmabufFrame` (or unit tests).
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug)]
struct LinuxDmabufDesc {
    pixel_format: PixelFormat,
    width: u32,
    height: u32,
    drm_fourcc: u32,
    drm_modifier: u64,
    num_planes: usize,
    y_offset: u64,
    y_stride: u64,
    uv_offset: u64,
    uv_stride: u64,
}

#[cfg(any(target_os = "linux", test))]
fn validate_linux_dmabuf_desc(desc: LinuxDmabufDesc) -> Result<ValidatedNv12Dmabuf, String> {
    if desc.pixel_format != PixelFormat::Nv12 {
        return Err(format!(
            "direct Linux DMA-BUF only supports NV12, got {:?}",
            desc.pixel_format
        ));
    }
    if desc.drm_fourcc != DRM_FORMAT_NV12_FOURCC {
        return Err(format!(
            "unsupported Linux DMA-BUF fourcc {:#x} (expected NV12)",
            desc.drm_fourcc
        ));
    }
    if desc.drm_modifier == DRM_FORMAT_MOD_INVALID_SENTINEL {
        return Err("Linux DMA-BUF carries implicit DRM_FORMAT_MOD_INVALID".into());
    }
    if desc.num_planes != 2 {
        return Err(format!(
            "NV12 Linux DMA-BUF requires 2 planes, got {}",
            desc.num_planes
        ));
    }
    if desc.width == 0
        || desc.height == 0
        || !desc.width.is_multiple_of(2)
        || !desc.height.is_multiple_of(2)
    {
        return Err(format!(
            "NV12 Linux DMA-BUF requires positive even dimensions, got {}x{}",
            desc.width, desc.height
        ));
    }
    if desc.y_stride == 0 || desc.uv_stride == 0 {
        return Err("NV12 Linux DMA-BUF planes must have non-zero strides".into());
    }
    let y_offset = u32::try_from(desc.y_offset)
        .map_err(|_| format!("Y plane offset {} exceeds u32", desc.y_offset))?;
    let y_stride = u32::try_from(desc.y_stride)
        .map_err(|_| format!("Y plane stride {} exceeds u32", desc.y_stride))?;
    let uv_offset = u32::try_from(desc.uv_offset)
        .map_err(|_| format!("UV plane offset {} exceeds u32", desc.uv_offset))?;
    let uv_stride = u32::try_from(desc.uv_stride)
        .map_err(|_| format!("UV plane stride {} exceeds u32", desc.uv_stride))?;
    Ok(ValidatedNv12Dmabuf {
        width: desc.width,
        height: desc.height,
        modifier: desc.drm_modifier,
        y_offset,
        y_stride,
        uv_offset,
        uv_stride,
    })
}

/// Returns `true` when `(DRM_FORMAT_NV12, modifier)` is eligible for direct Rune DMA-BUF push.
/// When Rune has already noted a presented Vulkan window device (`has_import_target == true`),
/// the modifier must appear in `import_formats`; before a window device is noted (e.g. headless
/// tests), explicit modifiers are allowed and guarded by `DmabufRejectTracker` on `on_read(Err)`.
#[cfg(any(target_os = "linux", test))]
fn is_dmabuf_modifier_allowed(
    modifier: u64,
    has_import_target: bool,
    import_formats: &[(u32, u64)],
) -> bool {
    if modifier == DRM_FORMAT_MOD_INVALID_SENTINEL {
        return false;
    }
    !has_import_target || import_formats.contains(&(DRM_FORMAT_NV12_FOURCC, modifier))
}

/// Lock-free fast-path tracker for explicit DRM modifiers rejected asynchronously by Rune's
/// Vulkan importer (`Dmabuf::on_read(Err)`), so subsequent frames fall back cleanly.
#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
struct DmabufRejectTracker {
    any_rejected: AtomicBool,
    modifiers: Mutex<Vec<u64>>,
}

#[cfg(any(target_os = "linux", test))]
impl DmabufRejectTracker {
    fn is_rejected(&self, modifier: u64) -> bool {
        if !self.any_rejected.load(Ordering::Acquire) {
            return false;
        }
        self.modifiers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&modifier)
    }

    fn record(&self, modifier: u64) {
        let mut list = self
            .modifiers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !list.contains(&modifier) {
            list.push(modifier);
        }
        self.any_rejected.store(true, Ordering::Release);
    }
}

#[cfg(target_os = "linux")]
fn block_on_sync<F: std::future::Future>(future: F) -> F::Output {
    use std::pin::pin;
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread::{self, Thread};

    struct ThreadWaker(Thread);

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut fut = pin!(future);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => thread::park(),
        }
    }
}

#[cfg(target_os = "linux")]
fn build_nv12_dmabuf<K: Send + 'static>(
    validated: ValidatedNv12Dmabuf,
    [y_fd, uv_fd]: [std::os::fd::OwnedFd; 2],
    matrix: ColorMatrix,
    color: ColorInfo,
    keep_alive: K,
    rejects: Arc<DmabufRejectTracker>,
) -> Result<rune_media::native_surface::linux::Dmabuf, String> {
    use rune_media::native_surface::linux::{DRM_FORMAT_NV12, Dmabuf, DmabufBuffer, DmabufPlane};

    let planes = vec![
        DmabufPlane {
            fd: y_fd,
            offset: validated.y_offset,
            stride: validated.y_stride,
            modifier: validated.modifier,
        },
        DmabufPlane {
            fd: uv_fd,
            offset: validated.uv_offset,
            stride: validated.uv_stride,
            modifier: validated.modifier,
        },
    ];
    let buffer =
        DmabufBuffer::from_planes(planes, [validated.width, validated.height], DRM_FORMAT_NV12)?;
    let full_range = matches!(matrix, ColorMatrix::Bt709Full);
    let modifier = validated.modifier;
    let dmabuf = Dmabuf::new(Arc::new(buffer))
        .with_color(color)
        .with_full_range(full_range)
        .on_read(move |res| {
            if res.is_err() {
                rejects.record(modifier);
            }
            drop(keep_alive);
        });
    Ok(dmabuf)
}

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
    /// fallback when direct `NativeSurface::push_dmabuf` is unsupported/rejected, and `--verify`
    /// oracle rendering).
    wgpu_renderer: Option<HeadlessVideoRenderer>,
    /// Avoids repeating lazy `HeadlessVideoRenderer` init on Linux if the GPU cannot create one.
    #[cfg(target_os = "linux")]
    wgpu_fallback_init_failed: bool,
    /// Tracks explicit DRM modifiers rejected asynchronously by Rune's Vulkan importer.
    #[cfg(target_os = "linux")]
    rejected_dmabuf_modifiers: Arc<DmabufRejectTracker>,
    /// Cached Vulkan DMA-BUF import format list once Rune registers its import target,
    /// avoiding 240/s global-mutex clones on the 120 Hz Linux frame hot path.
    #[cfg(target_os = "linux")]
    cached_dmabuf_formats: Option<Vec<(u32, u64)>>,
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
    /// rendering directly into native `Bgra8Unorm` so Linux DMA-BUF fallback / 10-bit GPU readback
    /// feeds Rune's `Format::Bgra` surface with zero CPU channel swap.
    pub async fn new() -> Result<Self, String> {
        let renderer = HeadlessVideoRenderer::new_bgra()
            .await
            .map_err(|e| format!("init plugged-in-wgpu HeadlessVideoRenderer (BGRA8): {e}"))?;
        Ok(Self {
            wgpu_renderer: Some(renderer),
            #[cfg(target_os = "linux")]
            wgpu_fallback_init_failed: false,
            #[cfg(target_os = "linux")]
            rejected_dmabuf_modifiers: Arc::new(DmabufRejectTracker::default()),
            #[cfg(target_os = "linux")]
            cached_dmabuf_formats: None,
        })
    }

    /// Lightweight bridge without initializing a secondary `wgpu` device upfront (used for macOS
    /// zero-copy `IOSurface`, Linux direct zero-copy `DMA-BUF` with lazy fallback, and `--snap`
    /// scenes).
    pub fn without_wgpu() -> Self {
        Self {
            wgpu_renderer: None,
            #[cfg(target_os = "linux")]
            wgpu_fallback_init_failed: false,
            #[cfg(target_os = "linux")]
            rejected_dmabuf_modifiers: Arc::new(DmabufRejectTracker::default()),
            #[cfg(target_os = "linux")]
            cached_dmabuf_formats: None,
        }
    }

    pub fn gpu_adapter_label(&self) -> String {
        match &self.wgpu_renderer {
            Some(r) => format!("{} ({})", r.adapter_name(), r.backend_name()),
            None => "Rune NativeSurface".into(),
        }
    }

    #[cfg(target_os = "linux")]
    fn try_push_linux_dmabuf(
        &mut self,
        surface: &NativeSurface,
        frame: &VideoFrame,
        dma: &plugged_in_media::linux::LinuxDmabufFrame,
    ) -> Result<SurfacePushResult, String> {
        let validated = validate_linux_dmabuf_desc(LinuxDmabufDesc {
            pixel_format: frame.pixel_format,
            width: frame.width,
            height: frame.height,
            drm_fourcc: dma.drm_fourcc,
            drm_modifier: dma.drm_modifier,
            num_planes: dma.num_planes,
            y_offset: dma.planes[0].offset,
            y_stride: dma.planes[0].stride,
            uv_offset: dma.planes[1].offset,
            uv_stride: dma.planes[1].stride,
        })?;
        if self
            .rejected_dmabuf_modifiers
            .is_rejected(validated.modifier)
        {
            return Err(format!(
                "Linux DMA-BUF modifier {:#x} previously rejected by Rune Vulkan importer",
                validated.modifier
            ));
        }
        if self.cached_dmabuf_formats.is_none()
            && rune_media::native_surface::linux::import_target().is_some()
        {
            self.cached_dmabuf_formats = Some(rune_media::native_surface::linux::import_formats());
        }
        let allowed = match self.cached_dmabuf_formats.as_deref() {
            Some(formats) => is_dmabuf_modifier_allowed(validated.modifier, true, formats),
            None => is_dmabuf_modifier_allowed(validated.modifier, false, &[]),
        };
        if !allowed {
            return Err(format!(
                "Rune Vulkan device does not advertise NV12 DMA-BUF modifier {:#x}",
                validated.modifier
            ));
        }
        let y_fd = dma
            .dup_plane_fd(0)
            .ok_or_else(|| "failed to dup Linux DMA-BUF Y plane fd".to_owned())?;
        let uv_fd = dma
            .dup_plane_fd(1)
            .ok_or_else(|| "failed to dup Linux DMA-BUF UV plane fd".to_owned())?;
        let dmabuf = build_nv12_dmabuf(
            validated,
            [y_fd, uv_fd],
            frame.matrix,
            color_info_for_frame(frame),
            dma.clone(),
            Arc::clone(&self.rejected_dmabuf_modifiers),
        )?;
        if let Err(err) = surface.push_dmabuf(dmabuf, u64::from(frame.frame_id)) {
            self.cached_dmabuf_formats = None;
            return Err(err);
        }
        Ok(SurfacePushResult {
            used_zero_copy: true,
            used_nv12_renderer: false,
            gpu_timing: None,
        })
    }

    #[cfg(target_os = "linux")]
    fn ensure_linux_fallback_renderer(&mut self) -> Option<&mut HeadlessVideoRenderer> {
        if self.wgpu_renderer.is_none() && !self.wgpu_fallback_init_failed {
            match block_on_sync(HeadlessVideoRenderer::new_bgra()) {
                Ok(renderer) => self.wgpu_renderer = Some(renderer),
                Err(_) => self.wgpu_fallback_init_failed = true,
            }
        }
        self.wgpu_renderer.as_mut()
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
    /// - Linux 8-bit `Nv12` `DMA-BUF`: **zero-copy** directly into Rune's Vulkan `NativeSurface`
    ///   via `push_dmabuf` (holding `LinuxDmabufFrame` alive in `Dmabuf::on_read` until Rune's GPU
    ///   finishes reading), falling back lazily to `plugged-in-wgpu::Nv12Renderer` + `push_bytes`
    ///   if the modifier is `DRM_FORMAT_MOD_INVALID` or unsupported.
    /// - macOS 10-bit `P422_10` or Linux fallback: GPU-rendered via **`plugged-in-wgpu::Nv12Renderer`**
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

        // 1b. Fast path: Linux 8-bit NV12 DMA-BUF -> Rune zero-copy Vulkan `push_dmabuf`!
        #[cfg(target_os = "linux")]
        if let FrameBacking::LinuxDmabuf(dma) = &frame.backing {
            match self.try_push_linux_dmabuf(surface, frame, dma) {
                Ok(res) => return Ok(res),
                Err(dmabuf_err) => {
                    if let Some(renderer) = self.ensure_linux_fallback_renderer() {
                        return Self::render_via_nv12_renderer(renderer, surface, frame);
                    }
                    return Err(format!(
                        "Linux DMA-BUF zero-copy rejected ({dmabuf_err}) and HeadlessVideoRenderer fallback unavailable"
                    ));
                }
            }
        }

        // 2. GPU shader path via `plugged-in-wgpu::Nv12Renderer` (10-bit P422_10).
        if frame.pixel_format == PixelFormat::P422_10
            && let Some(ref mut renderer) = self.wgpu_renderer
        {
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

    #[test]
    fn dmabuf_descriptor_validation_rejects_invalid_modifier_and_bad_planes() {
        let valid = LinuxDmabufDesc {
            pixel_format: PixelFormat::Nv12,
            width: 1920,
            height: 1080,
            drm_fourcc: DRM_FORMAT_NV12_FOURCC,
            drm_modifier: 0,
            num_planes: 2,
            y_offset: 0,
            y_stride: 1920,
            uv_offset: 1920 * 1080,
            uv_stride: 1920,
        };
        let parsed = validate_linux_dmabuf_desc(valid).expect("valid linear NV12");
        assert_eq!(parsed.width, 1920);
        assert_eq!(parsed.height, 1080);
        assert_eq!(parsed.modifier, 0);
        assert_eq!(parsed.y_stride, 1920);
        assert_eq!(parsed.uv_offset, 1920 * 1080);

        // Explicit tiled modifier (e.g. AMD GFX11) passes descriptor validation.
        let tiled = LinuxDmabufDesc {
            drm_modifier: 0x0200_0000_1040_1b04,
            ..valid
        };
        assert_eq!(
            validate_linux_dmabuf_desc(tiled)
                .expect("explicit tiled modifier")
                .modifier,
            0x0200_0000_1040_1b04
        );

        // DRM_FORMAT_MOD_INVALID is unconditionally rejected for fallback.
        let invalid_mod = LinuxDmabufDesc {
            drm_modifier: DRM_FORMAT_MOD_INVALID_SENTINEL,
            ..valid
        };
        assert!(
            validate_linux_dmabuf_desc(invalid_mod)
                .expect_err("DRM_FORMAT_MOD_INVALID must fail")
                .contains("DRM_FORMAT_MOD_INVALID")
        );

        // Non-NV12 pixel format, wrong fourcc, wrong plane count, odd dims, zero stride, u32 overflow.
        assert!(
            validate_linux_dmabuf_desc(LinuxDmabufDesc {
                pixel_format: PixelFormat::P422_10,
                ..valid
            })
            .is_err()
        );
        assert!(
            validate_linux_dmabuf_desc(LinuxDmabufDesc {
                drm_fourcc: u32::from_le_bytes(*b"AR24"),
                ..valid
            })
            .is_err()
        );
        assert!(
            validate_linux_dmabuf_desc(LinuxDmabufDesc {
                num_planes: 1,
                ..valid
            })
            .is_err()
        );
        assert!(
            validate_linux_dmabuf_desc(LinuxDmabufDesc {
                width: 1921,
                ..valid
            })
            .is_err()
        );
        assert!(
            validate_linux_dmabuf_desc(LinuxDmabufDesc {
                uv_stride: 0,
                ..valid
            })
            .is_err()
        );
        assert!(
            validate_linux_dmabuf_desc(LinuxDmabufDesc {
                uv_offset: u64::from(u32::MAX) + 1,
                ..valid
            })
            .is_err()
        );
    }

    #[test]
    fn dmabuf_modifier_gate_and_async_reject_tracker_trigger_fallback() {
        const TILED_MOD: u64 = 0x0200_0000_1040_1b04;
        const LINEAR_MOD: u64 = 0;

        assert!(!is_dmabuf_modifier_allowed(
            DRM_FORMAT_MOD_INVALID_SENTINEL,
            false,
            &[]
        ));
        // Before a presented Vulkan device is noted, explicit modifiers are allowed.
        assert!(is_dmabuf_modifier_allowed(LINEAR_MOD, false, &[]));
        // Once a Vulkan window device is noted, only advertised (NV12, modifier) pairs pass.
        let formats = [(DRM_FORMAT_NV12_FOURCC, LINEAR_MOD)];
        assert!(is_dmabuf_modifier_allowed(LINEAR_MOD, true, &formats));
        assert!(!is_dmabuf_modifier_allowed(TILED_MOD, true, &formats));
        // Wrong fourcc with matching modifier does not pass.
        let rgb_only = [(u32::from_le_bytes(*b"AR24"), LINEAR_MOD)];
        assert!(!is_dmabuf_modifier_allowed(LINEAR_MOD, true, &rgb_only));

        let tracker = DmabufRejectTracker::default();
        assert!(!tracker.is_rejected(TILED_MOD));
        tracker.record(TILED_MOD);
        assert!(tracker.is_rejected(TILED_MOD));
        assert!(!tracker.is_rejected(LINEAR_MOD));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_nv12_dmabuf_pushes_full_and_video_range_and_retains_keepalive_until_replaced() {
        use std::os::fd::OwnedFd;

        let width: u32 = 320;
        let height: u32 = 240;
        let y_bytes = u64::from(width) * u64::from(height);
        let total_bytes = y_bytes + (y_bytes / 2);

        let path = std::env::temp_dir().join(format!(
            "plugged-in-surface-dmabuf-test-{}.bin",
            std::process::id()
        ));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("create temp dmabuf backing file");
        file.set_len(total_bytes).expect("size backing file");
        let _ = std::fs::remove_file(&path);
        let base_fd: OwnedFd = file.into();

        let validated = validate_linux_dmabuf_desc(LinuxDmabufDesc {
            pixel_format: PixelFormat::Nv12,
            width,
            height,
            drm_fourcc: DRM_FORMAT_NV12_FOURCC,
            drm_modifier: rune_media::native_surface::linux::DRM_FORMAT_MOD_LINEAR,
            num_planes: 2,
            y_offset: 0,
            y_stride: u64::from(width),
            uv_offset: y_bytes,
            uv_stride: u64::from(width),
        })
        .expect("valid linear NV12");

        let surface = NativeSurface::new();
        let rejects = Arc::new(DmabufRejectTracker::default());
        let keep_alive_full = Arc::new(());

        // Full-range BT.709 NV12 -> Format::Nv12Full, keeps keep_alive alive while retained.
        let dmabuf_full = build_nv12_dmabuf(
            validated,
            [
                base_fd.try_clone().expect("dup y fd"),
                base_fd.try_clone().expect("dup uv fd"),
            ],
            ColorMatrix::Bt709Full,
            BT709_SRGB,
            Arc::clone(&keep_alive_full),
            Arc::clone(&rejects),
        )
        .expect("build full-range NV12 Dmabuf");
        surface
            .push_dmabuf(dmabuf_full, 101)
            .expect("push full-range NV12 Dmabuf");

        assert_eq!(
            Arc::strong_count(&keep_alive_full),
            2,
            "on_read callback must keep LinuxDmabufFrame alive while retained in NativeSurface"
        );
        {
            let latest = surface.latest().expect("frame present in NativeSurface");
            assert_eq!(latest.id, 101);
            assert_eq!(latest.size, [width, height]);
            assert_eq!(latest.format, Format::Nv12Full);
            assert_eq!(latest.color, BT709_SRGB);
        }

        // Video-range BT.709 NV12 -> Format::Nv12Video, replacing frame 101 releases keep_alive_full.
        let keep_alive_video = Arc::new(());
        let dmabuf_video = build_nv12_dmabuf(
            validated,
            [
                base_fd.try_clone().expect("dup y fd"),
                base_fd.try_clone().expect("dup uv fd"),
            ],
            ColorMatrix::Bt709Video,
            BT709_SRGB,
            Arc::clone(&keep_alive_video),
            Arc::clone(&rejects),
        )
        .expect("build video-range NV12 Dmabuf");
        surface
            .push_dmabuf(dmabuf_video, 102)
            .expect("push video-range NV12 Dmabuf");

        assert_eq!(
            Arc::strong_count(&keep_alive_full),
            1,
            "replacing an undrawn Dmabuf frame must drop its on_read keep-alive immediately"
        );
        assert_eq!(Arc::strong_count(&keep_alive_video), 2);
        {
            let latest = surface.latest().expect("video-range frame present");
            assert_eq!(latest.id, 102);
            assert_eq!(latest.format, Format::Nv12Video);
            assert_eq!(latest.color, BT709_SRGB);
        }

        surface.clear();
        assert_eq!(
            Arc::strong_count(&keep_alive_video),
            1,
            "clearing the surface releases the retained Dmabuf keep-alive"
        );

        // Truncated backing fd fails cleanly inside DmabufBuffer::from_planes so push_frame falls back.
        let short_path = std::env::temp_dir().join(format!(
            "plugged-in-surface-dmabuf-short-{}.bin",
            std::process::id()
        ));
        let short_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&short_path)
            .expect("create short temp file");
        short_file.set_len(64).expect("set short length");
        let _ = std::fs::remove_file(&short_path);
        let short_fd: OwnedFd = short_file.into();
        assert!(
            build_nv12_dmabuf(
                validated,
                [short_fd.try_clone().expect("dup short y"), short_fd],
                ColorMatrix::Bt709Full,
                BT709_SRGB,
                (),
                rejects,
            )
            .is_err(),
            "undersized plane fd must error cleanly so bridge falls back to HeadlessVideoRenderer"
        );
    }
}
