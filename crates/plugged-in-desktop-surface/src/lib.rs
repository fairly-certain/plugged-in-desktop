//! Isolated zero-copy `VideoFrame` + [`plugged_in_wgpu::HeadlessVideoRenderer`] (`Nv12Renderer`)
//! bridge into Rune's [`rune_media::NativeSurface`].
//!
//! Keeping this bridge in its own tiny crate allows `plugged-in-desktop` itself to stay
//! `#![forbid(unsafe_code)]` while still pushing zero-copy macOS `IOSurface` frames, zero-copy
//! Linux Vulkan `DMA-BUF` NV12 frames, and GPU-rendered `plugged-in-wgpu::Nv12Renderer` fallback
//! frames (10-bit `P422_10` / unsupported Linux `DMA-BUF` modifiers).
//!
//! Self-healing (finding `F-17`, invariant `A07`): renderer init runs on a helper thread with a
//! deadline, init failures cool down and retry, a lost GPU device is recreated inside a bounded
//! budget, asynchronous DMA-BUF rejections are scoped and expire, and frames from a superseded
//! surface generation are refused. See [`recovery`].

pub mod audio_summary;
pub mod capture;
mod convert;
pub mod cursor;
pub mod geometry;
pub mod recovery;
pub mod wheel;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use plugged_in_media::{
    ColorMatrix, FrameBacking, Nv12PlanesRef, PixelFormat, VideoFrame,
    generate_test_card_with_format, now_monotonic_us,
};
use plugged_in_wgpu::{GpuRenderTiming, HeadlessVideoRenderer};
use rune_media::NativeSurface;
use rune_media::native_surface::{ByteFrame, ColorGamut, ColorInfo, Format, Matrix, Transfer};

pub use crate::recovery::{
    DMABUF_REJECT_TTL, WGPU_INIT_RETRY_COOLDOWN, WGPU_INIT_TIMEOUT, WGPU_RECREATE_BUDGET,
    WGPU_RECREATE_WINDOW, WgpuRecoveryState,
};
#[cfg(target_os = "linux")]
use crate::recovery::{DmabufFormatCache, DmabufRejectTracker};
use crate::recovery::{RendererSlot, WgpuRecoveryError};

/// Prefix of the error returned by [`RuneVideoBridge::push_frame_for_generation`] for a frame
/// that belongs to a superseded surface generation.
pub const STALE_SURFACE_GENERATION_ERROR: &str = "stale surface generation";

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
/// tests), explicit modifiers are allowed and guarded by `recovery::DmabufRejectTracker` on
/// `on_read(Err)`.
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

/// Drive `future` to completion on the calling thread. Renderer init calls this on the
/// `recovery::RendererSlot` helper thread, never on the thread that holds the bridge lock.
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
    // Stamp the frame with the scope it is pushed in. A rejection that arrives after a surface
    // generation advance or compositor reset is then ignored instead of banishing the new scope.
    let scope = rejects.scope();
    let dmabuf = Dmabuf::new(Arc::new(buffer))
        .with_color(color)
        .with_full_range(full_range)
        .on_read(move |res| {
            if res.is_err() {
                rejects.record_at(DRM_FORMAT_NV12, modifier, scope, Instant::now());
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
        PixelFormat::P422_10 | PixelFormat::P444_8 => BT709_TRANSFER,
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

/// Creates the BGRA8 fallback renderer. A plain `fn` pointer keeps [`RuneVideoBridge`]
/// `Send + Sync`, can be handed to the init helper thread, and lets tests script init failures.
type RendererInit = fn() -> Result<HeadlessVideoRenderer, String>;

fn init_bgra_renderer() -> Result<HeadlessVideoRenderer, String> {
    block_on_sync(HeadlessVideoRenderer::new_bgra()).map_err(|e| e.to_string())
}

/// Clock for one push: the caller's `now` plus the real time spent since. A renderer init that
/// takes seconds is then stamped when it starts and again when it returns, not at the frame's
/// arrival time.
fn advancing_clock(now: Instant) -> impl Fn() -> Instant {
    let entered = Instant::now();
    move || now.checked_add(entered.elapsed()).unwrap_or(now)
}

/// `true` once the renderer can never render again: `wgpu` reported the device lost, or a
/// terminal GPU timeout / explicit `retire()` retired it (and its `Nv12Renderer`).
fn renderer_is_dead(renderer: &HeadlessVideoRenderer) -> bool {
    renderer.is_retired() || renderer.is_device_lost()
}

/// Stateful presenter bridging `plugged-in-media` frames + `plugged-in-wgpu::Nv12Renderer`
/// into a Rune [`NativeSurface`].
pub struct RuneVideoBridge {
    /// Dedicated `wgpu` `Nv12Renderer` (used for 10-bit `P422_10` GPU conversion, Linux `DMA-BUF`
    /// fallback when direct `NativeSurface::push_dmabuf` is unsupported/rejected, and `--verify`
    /// oracle rendering), with its init cooldown and device-loss recreation budget.
    wgpu: RendererSlot<HeadlessVideoRenderer>,
    renderer_init: RendererInit,
    /// Viewer generation that owns the surface. Frames stamped with an older generation are
    /// refused by [`Self::push_frame_for_generation`].
    surface_generation: u64,
    /// Explicit DRM modifiers rejected asynchronously by Rune's Vulkan importer, scoped to the
    /// current surface generation / compositor and expiring after [`DMABUF_REJECT_TTL`].
    #[cfg(target_os = "linux")]
    dmabuf_rejects: Arc<DmabufRejectTracker>,
    /// Cached Vulkan DMA-BUF import format list once Rune registers its import target.
    #[cfg(target_os = "linux")]
    dmabuf_formats: DmabufFormatCache,
}

impl std::fmt::Debug for RuneVideoBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuneVideoBridge")
            .field("has_wgpu_renderer", &self.wgpu.renderer().is_some())
            .field("surface_generation", &self.surface_generation)
            .field("renderer_generation", &self.wgpu.generation())
            .finish()
    }
}

impl RuneVideoBridge {
    fn with_slot(wgpu: RendererSlot<HeadlessVideoRenderer>) -> Self {
        Self {
            wgpu,
            renderer_init: init_bgra_renderer,
            surface_generation: 0,
            #[cfg(target_os = "linux")]
            dmabuf_rejects: Arc::new(DmabufRejectTracker::default()),
            #[cfg(target_os = "linux")]
            dmabuf_formats: DmabufFormatCache::default(),
        }
    }

    /// Create a bridge backed by `plugged-in-wgpu::HeadlessVideoRenderer` (`Nv12Renderer`)
    /// rendering directly into native `Bgra8Unorm` so Linux DMA-BUF fallback / 10-bit GPU readback
    /// feeds Rune's `Format::Bgra` surface with zero CPU channel swap.
    pub async fn new() -> Result<Self, String> {
        let renderer = HeadlessVideoRenderer::new_bgra()
            .await
            .map_err(|e| format!("init plugged-in-wgpu HeadlessVideoRenderer (BGRA8): {e}"))?;
        Ok(Self::with_slot(RendererSlot::with_renderer(renderer)))
    }

    /// Lightweight bridge without initializing a secondary `wgpu` device upfront (used for macOS
    /// zero-copy `IOSurface`, Linux direct zero-copy `DMA-BUF` with lazy fallback, and `--snap`
    /// scenes). 10-bit `P422_10` frames are converted on the CPU while no renderer exists.
    pub fn without_wgpu() -> Self {
        Self::with_slot(RendererSlot::empty())
    }

    pub fn gpu_adapter_label(&self) -> String {
        match self.wgpu.renderer() {
            Some(r) => format!("{} ({})", r.adapter_name(), r.backend_name()),
            None => "Rune NativeSurface".into(),
        }
    }

    /// Generation of the viewer that currently owns the surface. Starts at `0`.
    pub const fn surface_generation(&self) -> u64 {
        self.surface_generation
    }

    /// Number of times the fallback renderer was replaced after device loss or retirement.
    pub const fn renderer_generation(&self) -> u64 {
        self.wgpu.generation()
    }

    /// Retire the current surface generation and return the new one.
    ///
    /// Call this when a successor viewer takes over the surface. Afterwards:
    /// - [`Self::push_frame_for_generation`] refuses frames stamped with an older generation;
    /// - DMA-BUF rejections recorded for the old generation are forgotten, late `on_read(Err)`
    ///   callbacks from it are ignored, and the cached compositor format list is queried again;
    /// - a renderer init cooldown is cleared so the new viewer may retry at once, and the result
    ///   of a renderer init that is still running is discarded when it arrives. The device-loss
    ///   recreation budget is kept.
    pub fn advance_surface_generation(&mut self) -> u64 {
        self.surface_generation = self.surface_generation.wrapping_add(1);
        self.reset_compositor_scope();
        self.surface_generation
    }

    /// Alias of [`Self::advance_surface_generation`].
    pub fn advance_generation(&mut self) -> u64 {
        self.advance_surface_generation()
    }

    /// The compositor (Rune's window GPU device) was reset or replaced.
    ///
    /// Forgets every DMA-BUF rejection, ignores late `on_read(Err)` callbacks for frames pushed
    /// before the reset, drops the cached compositor format list, and clears a renderer init
    /// cooldown. The surface generation is unchanged, so the current viewer keeps presenting.
    pub fn on_compositor_reset(&mut self) {
        self.reset_compositor_scope();
    }

    /// An asynchronous DMA-BUF import error was observed outside this bridge. Drops the cached
    /// compositor format list so the next frame queries fresh capabilities. Errors delivered
    /// through `Dmabuf::on_read(Err)` already do this and also record a scoped, expiring
    /// rejection for the modifier. No-op off Linux.
    pub fn notify_async_dmabuf_error(&mut self) {
        #[cfg(target_os = "linux")]
        self.dmabuf_formats.invalidate();
    }

    fn reset_compositor_scope(&mut self) {
        self.wgpu.reset_cooldown();
        #[cfg(target_os = "linux")]
        {
            self.dmabuf_rejects.reset_scope();
            self.dmabuf_formats.invalidate();
        }
    }

    fn check_generation(&self, generation: u64) -> Result<(), String> {
        if generation == self.surface_generation {
            return Ok(());
        }
        Err(format!(
            "{STALE_SURFACE_GENERATION_ERROR}: frame belongs to generation {generation}, surface is at generation {}",
            self.surface_generation
        ))
    }

    #[cfg(target_os = "linux")]
    fn try_push_linux_dmabuf(
        &mut self,
        surface: &NativeSurface,
        frame: &VideoFrame,
        dma: &plugged_in_media::linux::LinuxDmabufFrame,
        now: Instant,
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
            .dmabuf_rejects
            .is_rejected_at(DRM_FORMAT_NV12_FOURCC, validated.modifier, now)
        {
            return Err(format!(
                "Linux DMA-BUF modifier {:#x} was rejected by Rune Vulkan importer within the last {} s",
                validated.modifier,
                DMABUF_REJECT_TTL.as_secs()
            ));
        }
        let formats = self.dmabuf_formats.formats(&self.dmabuf_rejects, || {
            rune_media::native_surface::linux::import_target()
                .is_some()
                .then(rune_media::native_surface::linux::import_formats)
        });
        let allowed = match formats {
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
            Arc::clone(&self.dmabuf_rejects),
        )?;
        if let Err(err) = surface.push_dmabuf(dmabuf, u64::from(frame.frame_id)) {
            self.dmabuf_formats.invalidate();
            return Err(err);
        }
        Ok(SurfacePushResult {
            used_zero_copy: true,
            used_nv12_renderer: false,
            gpu_timing: None,
        })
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

    /// Render `frame` through the fallback renderer, healing it inside the bounded budgets.
    ///
    /// - No renderer yet: it is created, unless an earlier init failure is still cooling down
    ///   ([`WGPU_INIT_RETRY_COOLDOWN`], counted from when that failure returned).
    /// - Renderer dead (device lost, terminal GPU timeout, retired), found before or after
    ///   rendering: it is dropped (its own bounded teardown), a replacement is attempted within
    ///   [`WGPU_RECREATE_BUDGET`] attempts per [`WGPU_RECREATE_WINDOW`], and this same frame is
    ///   rendered once more.
    /// - Init runs on a helper thread and this call waits at most [`WGPU_INIT_TIMEOUT`] for it.
    ///   While it is still running, later frames get an explicit error at once.
    /// - Otherwise the explicit error is returned and nothing is pushed to `surface`.
    fn render_with_recovery(
        &mut self,
        surface: &NativeSurface,
        frame: &VideoFrame,
        clock: &dyn Fn() -> Instant,
    ) -> Result<SurfacePushResult, String> {
        let init = self.renderer_init;
        let mut loss: Option<String> = None;
        // Two passes at most: the frame that hit device loss, then one retry on the replacement.
        for _ in 0..2 {
            let renderer = match self.wgpu.ensure_with(clock, renderer_is_dead, init) {
                Ok(renderer) => renderer,
                Err(err) => return Err(describe_recovery_failure(&err, loss.as_deref())),
            };
            match Self::render_via_nv12_renderer(renderer, surface, frame) {
                Ok(res) => return Ok(res),
                Err(err) => {
                    if !self.wgpu.retire_if_dead(renderer_is_dead) {
                        return Err(err);
                    }
                    loss = Some(err);
                }
            }
        }
        Err(format!(
            "plugged-in-wgpu renderer was lost again right after recreation: {}",
            loss.unwrap_or_default()
        ))
    }

    /// CPU path for 10-bit `P422_10` when no `wgpu` renderer exists (`without_wgpu()`): convert
    /// the CPU planes or the locked macOS `IOSurface` planes to BGRA8 and upload once.
    fn push_p422_10_cpu(
        surface: &NativeSurface,
        frame: &VideoFrame,
    ) -> Result<SurfacePushResult, String> {
        Self::push_p422_10_cpu_with(frame, |bytes, frame_id| surface.push_bytes(bytes, frame_id))
    }

    /// [`Self::push_p422_10_cpu`] with the upload step passed in. `upload` receives exactly the
    /// [`ByteFrame`] and frame id that go to `NativeSurface::push_bytes`, so tests can inspect
    /// the submitted bytes.
    fn push_p422_10_cpu_with(
        frame: &VideoFrame,
        upload: impl FnOnce(ByteFrame, u64) -> Result<(), String>,
    ) -> Result<SurfacePushResult, String> {
        let bgra = frame
            .with_nv12_planes(|p| {
                if p.width != frame.width || p.height != frame.height {
                    return Err(format!(
                        "{:?} backing is {}x{} but the frame is {}x{}",
                        frame.pixel_format, p.width, p.height, frame.width, frame.height
                    ));
                }
                // `plugged-in-media` builds these plane slices, so it owns the check that the
                // backing really has this plane geometry. This bridge only sees the slices: it
                // cross-checks the frame size above, and `convert::p422_10_to_bgra` checks the
                // lengths and strides it is handed.
                // - CPU backing: `p.pixel_format` is the buffer's own format. It is kept (only
                //   the matrix is overridden), so an 8-bit buffer labelled `P422_10` is refused.
                // - macOS `IOSurface` backing: `p.pixel_format` is the frame's label and the
                //   slice lengths are derived from it. `plugged-in-media` (`apple/codec.rs`)
                //   validates the CoreVideo pixel format, plane count and plane heights before
                //   it builds the slices, from the `plugged-in` pin that replaces `69584d4a`.
                //   That pin must be promoted here before this path is relied on.
                match frame.pixel_format {
                    PixelFormat::P422_10 => convert::p422_10_to_bgra(Nv12PlanesRef {
                        matrix: frame.matrix,
                        ..p
                    }),
                    PixelFormat::P444_8 => convert::p444_8_to_bgra(Nv12PlanesRef {
                        matrix: frame.matrix,
                        ..p
                    }),
                    other => Err(format!("CPU BGRA conversion does not support {other:?}")),
                }
            })
            .map_err(|e| format!("extract {:?} planes: {e}", frame.pixel_format))??;
        let bf = ByteFrame {
            width: frame.width,
            height: frame.height,
            format: Format::Bgra,
            color: color_info_for_frame(frame),
            planes: [bgra, Vec::new()],
        };
        upload(bf, u64::from(frame.frame_id))?;
        Ok(SurfacePushResult {
            used_zero_copy: false,
            used_nv12_renderer: false,
            gpu_timing: None,
        })
    }

    /// Push a decoded [`VideoFrame`] into `surface`:
    /// - macOS 8-bit `Nv12` `IOSurface`: **zero-copy** directly into Rune's Metal `NativeSurface`.
    /// - Linux 8-bit `Nv12` `DMA-BUF`: **zero-copy** directly into Rune's Vulkan `NativeSurface`
    ///   via `push_dmabuf` (holding `LinuxDmabufFrame` alive in `Dmabuf::on_read` until Rune's GPU
    ///   finishes reading), falling back lazily to `plugged-in-wgpu::Nv12Renderer` + `push_bytes`
    ///   if the modifier is `DRM_FORMAT_MOD_INVALID`, unsupported, or recently rejected.
    /// - 10-bit `P422_10` (or Linux fallback) with a renderer: GPU-rendered via
    ///   **`plugged-in-wgpu::Nv12Renderer`** and handed to Rune as packed BGRA8 (honestly marked
    ///   `used_zero_copy: false`).
    /// - 10-bit `P422_10` without a renderer (`without_wgpu()`): converted to BGRA8 on the CPU.
    /// - Portable CPU NV12: uploaded once via `NativeSurface::push_bytes`.
    ///
    /// Renderer faults heal inside bounded budgets (see [`recovery`]). While a budget is spent
    /// the explicit error is returned and `surface` is left untouched.
    pub fn push_frame(
        &mut self,
        surface: &NativeSurface,
        frame: &VideoFrame,
    ) -> Result<SurfacePushResult, String> {
        self.push_frame_at(surface, frame, Instant::now())
    }

    /// Like [`Self::push_frame`], for a frame that was produced for surface `generation`.
    ///
    /// Returns an error starting with [`STALE_SURFACE_GENERATION_ERROR`], without touching
    /// `surface` or any bridge state, when [`Self::advance_surface_generation`] has moved past
    /// `generation`. A delayed frame from a superseded viewer can therefore never paint over its
    /// successor.
    pub fn push_frame_for_generation(
        &mut self,
        surface: &NativeSurface,
        frame: &VideoFrame,
        generation: u64,
    ) -> Result<SurfacePushResult, String> {
        self.check_generation(generation)?;
        self.push_frame_at(surface, frame, Instant::now())
    }

    fn push_frame_at(
        &mut self,
        surface: &NativeSurface,
        frame: &VideoFrame,
        now: Instant,
    ) -> Result<SurfacePushResult, String> {
        let clock = advancing_clock(now);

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
            return match self.try_push_linux_dmabuf(surface, frame, dma, now) {
                Ok(res) => Ok(res),
                Err(dmabuf_err) => self
                    .render_with_recovery(surface, frame, &clock)
                    .map_err(|fallback_err| {
                        format!(
                            "Linux DMA-BUF zero-copy rejected ({dmabuf_err}) and HeadlessVideoRenderer fallback failed: {fallback_err}"
                        )
                    }),
            };
        }

        // 2. 10-bit P422_10 and 8-bit P444_8: GPU shader path via `plugged-in-wgpu::Nv12Renderer`
        //    when a renderer was supplied or requested (even while it heals), otherwise CPU
        //    conversion to BGRA8 so 4:2:2 / 4:4:4 planes never fall into the 4:2:0 NV12 uploader.
        if matches!(
            frame.pixel_format,
            PixelFormat::P422_10 | PixelFormat::P444_8
        ) {
            if self.wgpu.is_configured() {
                return self.render_with_recovery(surface, frame, &clock);
            }
            return Self::push_p422_10_cpu(surface, frame);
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
        self.push_test_card_at(surface, width, height, frame_id, Instant::now())
    }

    fn push_test_card_at(
        &mut self,
        surface: &NativeSurface,
        width: u32,
        height: u32,
        frame_id: u32,
        now: Instant,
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
        if self.wgpu.is_configured() {
            return self.render_with_recovery(surface, &frame, &advancing_clock(now));
        }
        self.push_frame_at(surface, &frame, now)
    }
}

/// Explicit error for a renderer that could not be made available, naming the device loss that
/// triggered the recreation when there was one.
fn describe_recovery_failure(err: &WgpuRecoveryError, loss: Option<&str>) -> String {
    match loss {
        Some(loss) => format!("{err} (after GPU renderer loss: {loss})"),
        None => err.to_string(),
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
        let Some(mut gpu_bridge) =
            gpu_bridge_or_skip("nv12_renderer_bridge_pushes_test_card_into_rune_native_surface")
        else {
            return;
        };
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

        let now = Instant::now();
        let tracker = crate::recovery::DmabufRejectTracker::default();
        assert!(!tracker.is_rejected_at(DRM_FORMAT_NV12_FOURCC, TILED_MOD, now));
        assert!(tracker.record_at(DRM_FORMAT_NV12_FOURCC, TILED_MOD, tracker.scope(), now));
        assert!(tracker.is_rejected_at(DRM_FORMAT_NV12_FOURCC, TILED_MOD, now));
        assert!(!tracker.is_rejected_at(DRM_FORMAT_NV12_FOURCC, LINEAR_MOD, now));
    }

    fn cpu_frame(frame_id: u32, pixel_format: PixelFormat) -> (VideoFrame, Vec<u8>) {
        let (buf, rgba) = generate_test_card_with_format(640, 360, frame_id, pixel_format);
        let frame = VideoFrame {
            frame_id,
            width: 640,
            height: 360,
            pixel_format,
            matrix: ColorMatrix::Bt709Full,
            is_keyframe: true,
            capture_ts_us: 0,
            decode_done_us: 0,
            backing: FrameBacking::CpuNv12(buf),
        };
        (frame, rgba)
    }

    fn latest_id(surface: &NativeSurface) -> Option<u64> {
        surface.latest().map(|frame| frame.id)
    }

    #[test]
    fn a07_stale_surface_generation_frames_are_rejected_without_touching_the_surface() {
        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();
        assert_eq!(bridge.surface_generation(), 0);

        let (first, _) = cpu_frame(1, PixelFormat::Nv12);
        bridge
            .push_frame_for_generation(&surface, &first, 0)
            .expect("current generation frame");
        assert_eq!(latest_id(&surface), Some(1));

        // A successor viewer takes the surface.
        assert_eq!(bridge.advance_surface_generation(), 1);
        assert_eq!(bridge.surface_generation(), 1);

        // A delayed frame from the superseded viewer is refused and paints nothing.
        let (late, _) = cpu_frame(2, PixelFormat::Nv12);
        let err = bridge
            .push_frame_for_generation(&surface, &late, 0)
            .expect_err("stale generation frame");
        assert!(err.starts_with(STALE_SURFACE_GENERATION_ERROR), "{err}");
        assert_eq!(latest_id(&surface), Some(1));
        assert_eq!(bridge.surface_generation(), 1);

        // So is a 10-bit frame, and a frame stamped with a generation that does not exist yet.
        let (late_p422, _) = cpu_frame(3, PixelFormat::P422_10);
        assert!(
            bridge
                .push_frame_for_generation(&surface, &late_p422, 0)
                .is_err()
        );
        assert!(
            bridge
                .push_frame_for_generation(&surface, &late, 2)
                .is_err()
        );
        assert_eq!(latest_id(&surface), Some(1));

        // The successor's frames present, and the unscoped `push_frame` keeps working.
        let (next, _) = cpu_frame(4, PixelFormat::Nv12);
        bridge
            .push_frame_for_generation(&surface, &next, 1)
            .expect("successor frame");
        assert_eq!(latest_id(&surface), Some(4));
        let (legacy, _) = cpu_frame(5, PixelFormat::Nv12);
        bridge
            .push_frame(&surface, &legacy)
            .expect("unscoped push_frame");
        assert_eq!(latest_id(&surface), Some(5));

        // `advance_generation` is the same operation; a compositor reset keeps the generation.
        assert_eq!(bridge.advance_generation(), 2);
        bridge.on_compositor_reset();
        bridge.notify_async_dmabuf_error();
        assert_eq!(bridge.surface_generation(), 2);
        assert!(
            bridge
                .push_frame_for_generation(&surface, &next, 1)
                .is_err()
        );
        assert_eq!(latest_id(&surface), Some(5));
    }

    #[test]
    fn a07_p422_10_without_wgpu_converts_on_cpu_and_presents_verified_bgra() {
        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();
        let (frame, reference_rgba) = cpu_frame(0xA53C, PixelFormat::P422_10);

        let res = bridge
            .push_frame(&surface, &frame)
            .expect("P422_10 presents without a wgpu renderer");
        assert!(!res.used_zero_copy);
        assert!(!res.used_nv12_renderer);
        assert!(res.gpu_timing.is_none());
        assert_eq!(bridge.gpu_adapter_label(), "Rune NativeSurface");
        {
            let latest = surface.latest().expect("frame present in NativeSurface");
            assert_eq!(latest.id, 0xA53C);
            assert_eq!(latest.size, [640, 360]);
            assert_eq!(
                latest.format,
                Format::Bgra,
                "10-bit 4:2:2 must not be uploaded as 8-bit NV12"
            );
            assert_eq!(latest.color, BT709_TRANSFER);
        }

        // Capture the `ByteFrame` the bridge submits for upload and verify those bytes against
        // the media crate's oracle. A channel swap anywhere before the upload fails here.
        let mut submitted: Option<(ByteFrame, u64)> = None;
        let res = RuneVideoBridge::push_p422_10_cpu_with(&frame, |bytes, frame_id| {
            submitted = Some((bytes, frame_id));
            Ok(())
        })
        .expect("P422_10 CPU conversion");
        assert!(!res.used_zero_copy && !res.used_nv12_renderer);
        let (bytes, frame_id) = submitted.expect("upload sink was called once");
        assert_eq!(frame_id, 0xA53C);
        assert_eq!((bytes.width, bytes.height), (640, 360));
        assert_eq!(bytes.format, Format::Bgra);
        assert_eq!(bytes.color, BT709_TRANSFER);
        let [bgra, second_plane] = bytes.planes;
        assert!(second_plane.is_empty(), "packed BGRA has one plane");
        assert_eq!(bgra.len(), 640 * 360 * 4);
        assert_submitted_bgra_matches_reference(&bgra, &reference_rgba, 0xA53C)
            .expect("submitted BGRA matches the reference card");

        // The oracle is sensitive to channel order: the same bytes with R and B swapped fail.
        let swapped: Vec<u8> = bgra
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[b, g, r, a]| [r, g, b, a])
            .collect();
        assert!(
            assert_submitted_bgra_matches_reference(&swapped, &reference_rgba, 0xA53C).is_err(),
            "a post-conversion channel swap must fail the oracle"
        );

        // An upload failure is returned as is.
        let err = RuneVideoBridge::push_p422_10_cpu_with(&frame, |_bytes, _frame_id| {
            Err("upload refused".to_owned())
        })
        .expect_err("upload error");
        assert_eq!(err, "upload refused");

        // Video-range frames present through the same path.
        let (mut video, _) = cpu_frame(7, PixelFormat::P422_10);
        video.matrix = ColorMatrix::Bt709Video;
        bridge
            .push_frame(&surface, &video)
            .expect("video-range P422_10");
        assert_eq!(latest_id(&surface), Some(7));
    }

    /// Run `plugged_in_media::verify_rendered_rgba` on BGRA bytes submitted for a 640x360 card.
    fn assert_submitted_bgra_matches_reference(
        bgra: &[u8],
        reference_rgba: &[u8],
        frame_id: u32,
    ) -> Result<(), String> {
        let rgba: Vec<u8> = bgra
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[b, g, r, a]| [r, g, b, a])
            .collect();
        let report =
            plugged_in_media::verify_rendered_rgba(reference_rgba, &rgba, 640, 360, frame_id);
        if !report.barcode_ok {
            return Err(format!("barcode decode failed: {report:?}"));
        }
        if report.psnr_db <= 36.0 {
            return Err(format!("low PSNR: {:.2} dB", report.psnr_db));
        }
        if report.max_colorbar_err > 4 {
            return Err(format!("colour bar mismatch: {}", report.max_colorbar_err));
        }
        Ok(())
    }

    #[test]
    fn a07_p422_10_without_wgpu_rejects_bad_frames_without_panic_or_surface_change() {
        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();
        let (good, _) = cpu_frame(1, PixelFormat::P422_10);
        bridge.push_frame(&surface, &good).expect("good frame");

        // Frame dimensions that disagree with the backing (odd, larger, zero).
        for (width, height) in [(641, 360), (639, 360), (642, 360), (640, 362), (0, 0)] {
            let (mut bad, _) = cpu_frame(2, PixelFormat::P422_10);
            bad.width = width;
            bad.height = height;
            assert!(
                bridge.push_frame(&surface, &bad).is_err(),
                "{width}x{height} must be rejected"
            );
        }

        // An 8-bit NV12 buffer labelled as a P422_10 frame.
        let (mut mislabelled, _) = cpu_frame(3, PixelFormat::Nv12);
        mislabelled.pixel_format = PixelFormat::P422_10;
        assert!(bridge.push_frame(&surface, &mislabelled).is_err());

        // Truncated and odd-width P422_10 backings.
        let (mut truncated, _) = cpu_frame(4, PixelFormat::P422_10);
        if let FrameBacking::CpuNv12(buf) = &mut truncated.backing {
            buf.uv_plane.truncate(buf.uv_plane.len() / 2);
        }
        assert!(bridge.push_frame(&surface, &truncated).is_err());
        let (mut odd, _) = cpu_frame(5, PixelFormat::P422_10);
        odd.width = 639;
        if let FrameBacking::CpuNv12(buf) = &mut odd.backing {
            buf.width = 639;
        }
        assert!(bridge.push_frame(&surface, &odd).is_err());

        assert_eq!(latest_id(&surface), Some(1), "bad frames must not present");
    }

    static INJECTED_INIT_FAILURES: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// Fails while `INJECTED_INIT_FAILURES` is non-zero, then creates the real renderer.
    fn scripted_renderer_init() -> Result<HeadlessVideoRenderer, String> {
        let injected = INJECTED_INIT_FAILURES
            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if injected {
            return Err("injected init failure".to_owned());
        }
        init_bgra_renderer()
    }

    /// Environment variable that turns a missing GPU adapter into a test failure.
    const REQUIRE_GPU_TESTS_ENV: &str = "PI_REQUIRE_GPU_TESTS";

    /// What a GPU test does when `RuneVideoBridge::new()` fails.
    #[derive(Debug, PartialEq, Eq)]
    enum GpuInitFailure {
        /// The machine has no GPU adapter and GPU tests are not required: skip the test.
        SkipNoAdapter,
        /// A real init failure, or a missing adapter while GPU tests are required: fail.
        Fail,
    }

    /// Only `WgpuMediaError::NoAdapter` may skip. `RuneVideoBridge::new()` formats its error
    /// with a fixed prefix around the variant's `Display` output, so compare the complete string
    /// (preventing e.g. `RequestDevice(NoAdapter.to_string())` from matching).
    fn classify_gpu_init_failure(error: &str, gpu_required: bool) -> GpuInitFailure {
        let exact_no_adapter = format!(
            "init plugged-in-wgpu HeadlessVideoRenderer (BGRA8): {}",
            plugged_in_wgpu::WgpuMediaError::NoAdapter
        );
        if !gpu_required && error == exact_no_adapter {
            GpuInitFailure::SkipNoAdapter
        } else {
            GpuInitFailure::Fail
        }
    }

    /// A bridge with a real `plugged-in-wgpu` renderer, or `None` when `test` must be skipped
    /// because this machine has no GPU adapter. Set `PI_REQUIRE_GPU_TESTS=1` to fail instead.
    /// Any other init failure panics.
    fn gpu_bridge_or_skip(test: &str) -> Option<RuneVideoBridge> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio current_thread");
        match rt.block_on(RuneVideoBridge::new()) {
            Ok(bridge) => Some(bridge),
            Err(error) => {
                let gpu_required =
                    std::env::var(REQUIRE_GPU_TESTS_ENV).is_ok_and(|value| value == "1");
                match classify_gpu_init_failure(&error, gpu_required) {
                    GpuInitFailure::SkipNoAdapter => {
                        eprintln!(
                            "SKIPPED {test}: no GPU adapter ({error}). Set {REQUIRE_GPU_TESTS_ENV}=1 to fail instead."
                        );
                        None
                    }
                    GpuInitFailure::Fail => panic!(
                        "{test}: init RuneVideoBridge with plugged-in-wgpu::Nv12Renderer: {error}"
                    ),
                }
            }
        }
    }

    #[test]
    fn gpu_tests_skip_only_on_a_missing_adapter_and_never_when_gpu_is_required() {
        use plugged_in_wgpu::WgpuMediaError;

        let wrap = |err: WgpuMediaError| {
            format!("init plugged-in-wgpu HeadlessVideoRenderer (BGRA8): {err}")
        };
        let no_adapter = wrap(WgpuMediaError::NoAdapter);
        assert_eq!(
            classify_gpu_init_failure(&no_adapter, false),
            GpuInitFailure::SkipNoAdapter
        );
        assert_eq!(
            classify_gpu_init_failure(&no_adapter, true),
            GpuInitFailure::Fail,
            "PI_REQUIRE_GPU_TESTS=1 turns a missing adapter into a failure"
        );
        for real in [
            wrap(WgpuMediaError::RequestDevice("limits".to_owned())),
            wrap(WgpuMediaError::RequestDevice(
                WgpuMediaError::NoAdapter.to_string(),
            )),
            wrap(WgpuMediaError::DeviceLost("reset".to_owned())),
            wrap(WgpuMediaError::Gpu("validation".to_owned())),
            wrap(WgpuMediaError::GpuTimeout {
                stage: "readback",
                waited_ms: 500,
            }),
            wrap(WgpuMediaError::Retired),
            // Mentions the adapter text but is a different failure.
            format!("{no_adapter}; then device request failed"),
        ] {
            assert_eq!(
                classify_gpu_init_failure(&real, false),
                GpuInitFailure::Fail,
                "{real}"
            );
        }
    }

    /// Simulate a terminal GPU fault: the renderer reports `is_retired()` from now on.
    fn retire_renderer(bridge: &mut RuneVideoBridge) {
        let renderer = bridge.wgpu.renderer_mut().expect("live renderer");
        let _ = renderer.retire();
        assert!(renderer_is_dead(renderer));
    }

    #[test]
    fn a07_bridge_init_failure_cools_down_then_heals_on_retry() {
        let surface = NativeSurface::new();
        let Some(mut bridge) =
            gpu_bridge_or_skip("a07_bridge_init_failure_cools_down_then_heals_on_retry")
        else {
            return;
        };
        bridge.renderer_init = scripted_renderer_init;
        let t0 = Instant::now();
        bridge
            .push_test_card_at(&surface, 320, 240, 1, t0)
            .expect("healthy renderer");

        // The renderer dies and the first replacement init fails.
        retire_renderer(&mut bridge);
        INJECTED_INIT_FAILURES.store(1, Ordering::Release);
        let err = bridge
            .push_test_card_at(&surface, 320, 240, 2, t0)
            .expect_err("replacement init fails");
        assert!(err.contains("init failed"), "{err}");
        assert!(err.contains("injected init failure"), "{err}");
        assert_eq!(latest_id(&surface), Some(1));
        assert_eq!(bridge.gpu_adapter_label(), "Rune NativeSurface");

        // Cooling down: explicit error, no silent CPU bypass, nothing presented.
        let err = bridge
            .push_test_card_at(
                &surface,
                320,
                240,
                3,
                t0 + std::time::Duration::from_secs(1),
            )
            .expect_err("cooling down");
        assert!(err.contains("cooling down"), "{err}");
        assert_eq!(latest_id(&surface), Some(1));

        // After the cooldown the retry heals. No permanent latch. The cooldown runs from the
        // moment the failed init returned, a little after `t0`, hence the margin.
        let res = bridge
            .push_test_card_at(
                &surface,
                320,
                240,
                4,
                t0 + WGPU_INIT_RETRY_COOLDOWN + std::time::Duration::from_millis(500),
            )
            .expect("heals after the cooldown");
        assert!(res.used_nv12_renderer);
        assert_eq!(latest_id(&surface), Some(4));
        assert_eq!(
            bridge.renderer_generation(),
            1,
            "one renderer was replaced, on the second attempt"
        );
        assert_eq!(INJECTED_INIT_FAILURES.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a07_bridge_recreates_retired_renderer_twice_per_window_then_terminal_then_recovers() {
        use std::time::Duration;

        let surface = NativeSurface::new();
        let Some(mut bridge) = gpu_bridge_or_skip(
            "a07_bridge_recreates_retired_renderer_twice_per_window_then_terminal_then_recovers",
        ) else {
            return;
        };
        let t0 = Instant::now();
        bridge
            .push_test_card_at(&surface, 320, 240, 1, t0)
            .expect("healthy renderer");
        assert_eq!(bridge.renderer_generation(), 0);

        // Loss 1 and loss 2 heal inside the same push.
        retire_renderer(&mut bridge);
        let res = bridge
            .push_test_card_at(&surface, 320, 240, 2, t0)
            .expect("first recreation");
        assert!(res.used_nv12_renderer);
        assert_eq!(bridge.renderer_generation(), 1);
        assert_eq!(latest_id(&surface), Some(2));

        retire_renderer(&mut bridge);
        bridge
            .push_test_card_at(&surface, 320, 240, 3, t0 + Duration::from_secs(1))
            .expect("second recreation");
        assert_eq!(bridge.renderer_generation(), 2);
        assert_eq!(latest_id(&surface), Some(3));

        // Loss 3 inside 10 s: explicit terminal error, surface untouched.
        retire_renderer(&mut bridge);
        let err = bridge
            .push_test_card_at(&surface, 320, 240, 4, t0 + Duration::from_secs(2))
            .expect_err("budget exhausted");
        assert!(err.contains("recreation budget exhausted"), "{err}");
        let err = bridge
            .push_test_card_at(&surface, 320, 240, 5, t0 + Duration::from_secs(9))
            .expect_err("budget still exhausted");
        assert!(err.contains("recreation budget exhausted"), "{err}");
        assert_eq!(bridge.renderer_generation(), 2);
        assert_eq!(latest_id(&surface), Some(3));

        // A new surface generation does not refill the device-loss budget.
        bridge.advance_surface_generation();
        assert!(
            bridge
                .push_test_card_at(&surface, 320, 240, 6, t0 + Duration::from_secs(9))
                .is_err()
        );

        // Once the window slides past the first recreation the renderer heals. Each recreation
        // is stamped right before its init starts, a little after the push began, hence the
        // margin.
        let res = bridge
            .push_test_card_at(
                &surface,
                320,
                240,
                7,
                t0 + WGPU_RECREATE_WINDOW + Duration::from_millis(500),
            )
            .expect("recovers after the window");
        assert!(res.used_nv12_renderer);
        assert_eq!(bridge.renderer_generation(), 3);
        assert_eq!(latest_id(&surface), Some(7));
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
