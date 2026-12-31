//! Isolated zero-copy `VideoFrame` + [`plugged_in_wgpu::HeadlessVideoRenderer`] (`Nv12Renderer`)
//! bridge into Rune's [`rune_media_surface::NativeSurface`].
//!
//! Keeping this bridge in its own tiny crate (`unsafe_code = "deny"`) allows the parent
//! `plugged-in-desktop` binary to stay `#![forbid(unsafe_code)]` while still pushing zero-copy
//! macOS `IOSurface` frames, zero-copy
//! Linux Vulkan `DMA-BUF` NV12 frames, and GPU-rendered `plugged-in-wgpu::Nv12Renderer` fallback
//! frames (10-bit `P422_10` / `P010`, 8-bit `P444_8`, or unsupported Linux `DMA-BUF` modifiers).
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
pub mod keymap;
pub mod presentation;
pub mod push_errors;
pub mod recovery;
pub mod rune_trace;
pub mod wheel;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use plugged_in_media::{
    ColorMatrix, FrameBacking, Nv12PlanesRef, PixelFormat, VideoFrame,
    generate_test_card_with_format, now_monotonic_us,
};
use plugged_in_wgpu::{GpuRenderTiming, HeadlessVideoRenderer};
use rune_media_surface::NativeSurface;
use rune_media_surface::native_surface::{
    ByteFrame, ColorGamut, ColorInfo, Format, Matrix, PlaneRecycler, Transfer,
};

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
    assert!(DRM_FORMAT_NV12_FOURCC == rune_media_surface::native_surface::linux::DRM_FORMAT_NV12);
    assert!(
        DRM_FORMAT_MOD_INVALID_SENTINEL
            == rune_media_surface::native_surface::linux::DRM_FORMAT_MOD_INVALID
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

/// Default LRU capacity for cached Linux `Arc<DmabufBuffer>` imports (matches typical VA-API
/// decode pool depth plus headroom so Rune's `Arc::as_ptr`-keyed Vulkan import cache hits).
#[cfg(any(target_os = "linux", test))]
const DMABUF_BUFFER_CACHE_CAPACITY: usize = 16;

/// Upper bound on estimated NV12 bytes held in `DmabufBufferCache`, matching Rune's bounded
/// cache discipline so large 4K/8K pools cannot pin unbounded GPU memory.
#[cfg(any(target_os = "linux", test))]
const MAX_DMABUF_CACHE_BYTES: usize = 256 * 1024 * 1024;

/// Estimated backing size in bytes for a Linux NV12 DMA-BUF entry, taking the maximum of:
/// - tightly packed pixels (`width * height * 3 / 2`),
/// - stride-and-offset padded plane footprint (shared BO: `max(y_end, uv_end)`, distinct BOs:
///   `y_end + uv_end`), and
/// - actual kernel DMA-BUF backing byte length (`backing_bytes`) when known.
///
/// Saturates on overflow so malformed dimensions or offsets never wrap below the budget.
#[cfg(any(target_os = "linux", test))]
fn estimate_dmabuf_bytes(key: &DmabufCacheKey, backing_bytes: usize) -> usize {
    let packed = usize::try_from(key.width)
        .ok()
        .and_then(|w| {
            usize::try_from(key.height)
                .ok()
                .and_then(|h| w.checked_mul(h))
        })
        .map_or(usize::MAX, |pixels| pixels.saturating_add(pixels / 2));

    let height = usize::try_from(key.height).ok();
    let y_end = height.map_or(usize::MAX, |h| {
        usize::try_from(key.plane0.stride)
            .ok()
            .and_then(|s| s.checked_mul(h))
            .and_then(|sz| usize::try_from(key.plane0.offset).ok()?.checked_add(sz))
            .unwrap_or(usize::MAX)
    });
    let uv_end = height.map_or(usize::MAX, |h| {
        usize::try_from(key.plane1.stride)
            .ok()
            .and_then(|s| s.checked_mul(h.div_ceil(2)))
            .and_then(|sz| usize::try_from(key.plane1.offset).ok()?.checked_add(sz))
            .unwrap_or(usize::MAX)
    });
    let same_bo = key.plane0.dev == key.plane1.dev && key.plane0.ino == key.plane1.ino;
    let layout = if same_bo {
        y_end.max(uv_end)
    } else {
        y_end.saturating_add(uv_end)
    };
    packed.max(layout).max(backing_bytes)
}

#[cfg(target_os = "linux")]
fn dmabuf_fd_backing_len(fd: std::os::fd::OwnedFd) -> (std::os::fd::OwnedFd, usize) {
    use std::io::{Seek, SeekFrom};

    let mut file = std::fs::File::from(fd);
    let len = file
        .seek(SeekFrom::End(0))
        .ok()
        .inspect(|_| {
            let _ = file.seek(SeekFrom::Start(0));
        })
        .or_else(|| file.metadata().ok().map(|m| m.len()))
        .unwrap_or(0);
    let bytes = usize::try_from(len).unwrap_or(usize::MAX);
    (std::os::fd::OwnedFd::from(file), bytes)
}

/// Per-plane identity and layout key for caching imported Linux DMA-BUF buffers.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DmabufPlaneKey {
    dev: u64,
    ino: u64,
    offset: u32,
    stride: u32,
}

/// Cache key identifying a specific 2-plane NV12 DMA-BUF backing object and layout.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DmabufCacheKey {
    plane0: DmabufPlaneKey,
    plane1: DmabufPlaneKey,
    width: u32,
    height: u32,
    modifier: u64,
}

#[cfg(any(target_os = "linux", test))]
impl DmabufCacheKey {
    /// Build a cache key only when both planes carry a valid kernel inode identity.
    fn from_validated(
        validated: ValidatedNv12Dmabuf,
        plane0_id: (u64, u64),
        plane1_id: (u64, u64),
    ) -> Option<Self> {
        let (dev0, ino0) = plane0_id;
        let (dev1, ino1) = plane1_id;
        if ino0 == 0 || ino1 == 0 {
            return None;
        }
        Some(Self {
            plane0: DmabufPlaneKey {
                dev: dev0,
                ino: ino0,
                offset: validated.y_offset,
                stride: validated.y_stride,
            },
            plane1: DmabufPlaneKey {
                dev: dev1,
                ino: ino1,
                offset: validated.uv_offset,
                stride: validated.uv_stride,
            },
            width: validated.width,
            height: validated.height,
            modifier: validated.modifier,
        })
    }
}

/// Bounded LRU cache preserving `Arc<DmabufBuffer>` pointer identity across frames so Rune's
/// Vulkan `Importer::copy_source` (which matches by `Arc::as_ptr`) hits instead of re-importing
/// every frame. Bounded by both entry count (`DMABUF_BUFFER_CACHE_CAPACITY`) and estimated NV12
/// byte footprint (`MAX_DMABUF_CACHE_BYTES`).
#[cfg(any(target_os = "linux", test))]
#[derive(Debug)]
struct DmabufBufferCache<T> {
    capacity: usize,
    max_bytes: usize,
    total_bytes: usize,
    /// Ordered least-recently-used (front) to most-recently-used (back), storing each entry's
    /// estimated NV12 byte footprint.
    entries: std::collections::VecDeque<(DmabufCacheKey, Arc<T>, usize)>,
    /// Last `DmabufRejectTracker::invalidation_seq` observed; a mismatch clears stale entries.
    seen_invalidation_seq: u64,
}

#[cfg(any(target_os = "linux", test))]
impl<T> DmabufBufferCache<T> {
    fn with_limits(capacity: usize, max_bytes: usize) -> Self {
        Self {
            capacity,
            max_bytes,
            total_bytes: 0,
            entries: std::collections::VecDeque::with_capacity(capacity),
            seen_invalidation_seq: 0,
        }
    }

    fn sync_invalidation_seq(&mut self, seq: u64) {
        if seq != self.seen_invalidation_seq {
            self.seen_invalidation_seq = seq;
            self.clear();
        }
    }

    fn get(&mut self, key: &DmabufCacheKey) -> Option<Arc<T>> {
        let pos = self.entries.iter().position(|(k, _, _)| k == key)?;
        let entry = self.entries.remove(pos)?;
        let buffer = Arc::clone(&entry.1);
        self.entries.push_back(entry);
        Some(buffer)
    }

    #[cfg(test)]
    fn insert(&mut self, key: DmabufCacheKey, buffer: Arc<T>) {
        self.insert_with_backing_bytes(key, buffer, 0);
    }

    fn insert_with_backing_bytes(
        &mut self,
        key: DmabufCacheKey,
        buffer: Arc<T>,
        backing_bytes: usize,
    ) {
        let entry_bytes = estimate_dmabuf_bytes(&key, backing_bytes);
        if let Some(pos) = self.entries.iter().position(|(k, _, _)| *k == key)
            && let Some((_, _, old_bytes)) = self.entries.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        }
        if self.capacity == 0 || self.max_bytes == 0 || entry_bytes > self.max_bytes {
            return;
        }
        while self.entries.len() >= self.capacity
            || self.total_bytes.saturating_add(entry_bytes) > self.max_bytes
        {
            let Some((_, _, evicted_bytes)) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted_bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.entries.push_back((key, buffer, entry_bytes));
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

#[cfg(any(target_os = "linux", test))]
impl<T> Default for DmabufBufferCache<T> {
    fn default() -> Self {
        Self::with_limits(DMABUF_BUFFER_CACHE_CAPACITY, MAX_DMABUF_CACHE_BYTES)
    }
}

#[cfg(target_os = "linux")]
fn wrap_nv12_dmabuf<K: Send + 'static>(
    buffer: Arc<rune_media_surface::native_surface::linux::DmabufBuffer>,
    modifier: u64,
    matrix: ColorMatrix,
    color: ColorInfo,
    keep_alive: K,
    rejects: Arc<DmabufRejectTracker>,
) -> rune_media_surface::native_surface::linux::Dmabuf {
    use rune_media_surface::native_surface::linux::{DRM_FORMAT_NV12, Dmabuf};

    let full_range = matches!(matrix, ColorMatrix::Bt709Full);
    // Stamp the frame with the scope it is pushed in. A rejection that arrives after a surface
    // generation advance or compositor reset is then ignored instead of banishing the new scope.
    let scope = rejects.scope();
    Dmabuf::new(buffer)
        .with_color(color)
        .with_full_range(full_range)
        .on_read(move |res| {
            if res.is_err() {
                rejects.record_at(DRM_FORMAT_NV12, modifier, scope, Instant::now());
            }
            drop(keep_alive);
        })
}

#[cfg(all(target_os = "linux", test))]
fn build_nv12_dmabuf<K: Send + 'static>(
    validated: ValidatedNv12Dmabuf,
    [y_fd, uv_fd]: [std::os::fd::OwnedFd; 2],
    matrix: ColorMatrix,
    color: ColorInfo,
    keep_alive: K,
    rejects: Arc<DmabufRejectTracker>,
) -> Result<rune_media_surface::native_surface::linux::Dmabuf, String> {
    use rune_media_surface::native_surface::linux::{DRM_FORMAT_NV12, DmabufBuffer, DmabufPlane};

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
    Ok(wrap_nv12_dmabuf(
        Arc::new(buffer),
        validated.modifier,
        matrix,
        color,
        keep_alive,
        rejects,
    ))
}

/// Colour description for untagged/sRGB frames: BT.709 YCbCr matrix, sRGB transfer and
/// BT.709/sRGB primaries (Rune's `ColorInfo::gamut`, which Rune `1f013266` made explicit).
const BT709_SRGB: ColorInfo = ColorInfo {
    matrix: Matrix::Bt709,
    transfer: Transfer::Srgb,
    gamut: ColorGamut::Srgb,
};

/// Colour description for 10-bit `P422_10` / `P010` and 8-bit `P444_8` frames, which are tagged
/// with BT.709 transfer and converted YUV→BGRA by `plugged-in-wgpu::Nv12Renderer` (or CPU fallback)
/// without altering the transfer curve.
const BT709_TRANSFER: ColorInfo = ColorInfo {
    matrix: Matrix::Bt709,
    transfer: Transfer::Bt709,
    gamut: ColorGamut::Srgb,
};

#[inline]
const fn color_info_for_frame(frame: &VideoFrame) -> ColorInfo {
    match frame.pixel_format {
        PixelFormat::P422_10 | PixelFormat::P444_8 | PixelFormat::P010 => BT709_TRANSFER,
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
    surface.set_completion_observer(Arc::new(move |timing| {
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

/// Maximum number of reusable `[Y, UV]` buffer pairs held in [`Nv12PlanePool`].
const NV12_PLANE_POOL_CAPACITY: usize = 6;

/// Upper bound on total capacity (`y.capacity() + uv.capacity()`) for a single recycled NV12 pair.
/// Covers 4K NV12 with generous stride padding (~12.4 MiB packed) while dropping 8K/16K spikes so a
/// transient huge resize cannot pin large allocations forever.
const NV12_PLANE_POOL_MAX_PAIR_BYTES: usize = 32 * 1024 * 1024;

/// Minimum per-plane byte threshold below which an oversized recycled buffer is left intact to
/// avoid churn during small resolutions or minor resizes.
const NV12_PLANE_RETAIN_FLOOR_BYTES: usize = 256 * 1024;

/// Bounded lock-free-outside-pop/push pool of reusable CPU NV12 `[Y, UV]` plane buffers returned by
/// Rune via [`PlaneRecycler`].
struct Nv12PlanePool {
    max_slots: usize,
    max_pair_bytes: usize,
    free: Mutex<Vec<[Vec<u8>; 2]>>,
}

impl Nv12PlanePool {
    fn new(max_slots: usize, max_pair_bytes: usize) -> Self {
        Self {
            max_slots,
            max_pair_bytes,
            free: Mutex::new(Vec::with_capacity(max_slots)),
        }
    }

    fn take(&self, y_len: usize, uv_len: usize) -> [Vec<u8>; 2] {
        let y_limit = y_len.saturating_mul(4).max(NV12_PLANE_RETAIN_FLOOR_BYTES);
        let uv_limit = uv_len.saturating_mul(4).max(NV12_PLANE_RETAIN_FLOOR_BYTES);
        let mut pruned = Vec::new();
        let popped = {
            let mut free = self
                .free
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Prune oversized idle pairs after a large downward resize so multiple unused large
            // frames cannot remain pinned in the pool; release them outside the mutex below.
            let mut i = 0;
            while i < free.len() {
                if free[i][0].capacity() > y_limit || free[i][1].capacity() > uv_limit {
                    pruned.push(free.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            // Prefer the most recently returned pair that already fits both planes so steady-state
            // frames reuse hot allocations without reallocating.
            let best_fit = free
                .iter()
                .rposition(|[y, uv]| y.capacity() >= y_len && uv.capacity() >= uv_len);
            match best_fit {
                Some(idx) => Some(free.swap_remove(idx)),
                None => free.pop(),
            }
        };
        drop(pruned);
        let [mut y, mut uv] = popped.unwrap_or_else(|| [Vec::new(), Vec::new()]);
        y.clear();
        uv.clear();
        if y.capacity() < y_len {
            y.reserve_exact(y_len);
        }
        if uv.capacity() < uv_len {
            uv.reserve_exact(uv_len);
        }
        [y, uv]
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.free
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    #[cfg(test)]
    fn peek_all_ptrs_and_caps(&self) -> Vec<[(usize, usize); 2]> {
        self.free
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|[y, uv]| {
                [
                    (y.as_ptr() as usize, y.capacity()),
                    (uv.as_ptr() as usize, uv.capacity()),
                ]
            })
            .collect()
    }
}

impl Default for Nv12PlanePool {
    fn default() -> Self {
        Self::new(NV12_PLANE_POOL_CAPACITY, NV12_PLANE_POOL_MAX_PAIR_BYTES)
    }
}

impl PlaneRecycler for Nv12PlanePool {
    fn recycle(&self, mut planes: [Vec<u8>; 2]) {
        let pair_cap = planes[0].capacity().saturating_add(planes[1].capacity());
        if pair_cap == 0 || pair_cap > self.max_pair_bytes {
            return;
        }
        planes[0].clear();
        planes[1].clear();
        let excess = {
            let mut free = self
                .free
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if free.len() < self.max_slots {
                free.push(planes);
                None
            } else {
                Some(planes)
            }
        };
        drop(excess);
    }
}

/// Maximum number of reusable packed BGRA8 buffers held in [`BgraPlanePool`] for CPU
/// `P010` / `P422_10` / `P444_8` conversions.
const BGRA_POOL_CAPACITY: usize = 4;

/// Upper bound on capacity for a single recycled CPU BGRA8 buffer (40 MiB).
/// Covers both UHD 4K (`3840x2160x4` = ~31.6 MiB) and DCI 4K (`4096x2160x4` = ~33.8 MiB) while
/// shedding 5K/8K spikes so a transient huge resize cannot pin large allocations forever.
const BGRA_POOL_MAX_BYTES: usize = 40 * 1024 * 1024;

/// Bounded pool of reusable packed BGRA8 buffers returned by Rune via [`PlaneRecycler`].
/// Preserves `Vec::len()` across recycles so steady-state CPU `P010` / `P422_10` / `P444_8`
/// conversions avoid both per-frame heap allocation and redundant zero-fill `memset`s before
/// overwriting every pixel.
struct BgraPlanePool {
    max_slots: usize,
    max_bytes: usize,
    free: Mutex<Vec<Vec<u8>>>,
}

impl BgraPlanePool {
    fn new(max_slots: usize, max_bytes: usize) -> Self {
        Self {
            max_slots,
            max_bytes,
            free: Mutex::new(Vec::with_capacity(max_slots)),
        }
    }

    fn take(&self, out_len: usize) -> Vec<u8> {
        let limit = out_len.saturating_mul(4).max(NV12_PLANE_RETAIN_FLOOR_BYTES);
        let mut pruned = Vec::new();
        let popped = {
            let mut free = self
                .free
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut i = 0;
            while i < free.len() {
                if free[i].capacity() > limit {
                    pruned.push(free.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            let best_fit = free.iter().rposition(|buf| buf.capacity() >= out_len);
            match best_fit {
                Some(idx) => Some(free.swap_remove(idx)),
                None => free.pop(),
            }
        };
        drop(pruned);
        let mut buf = popped.unwrap_or_default();
        if buf.capacity() < out_len {
            buf.clear();
            buf.reserve_exact(out_len);
        }
        buf
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.free
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    #[cfg(test)]
    fn peek_all_ptrs_and_caps(&self) -> Vec<(usize, usize)> {
        self.free
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|buf| (buf.as_ptr() as usize, buf.capacity()))
            .collect()
    }
}

impl Default for BgraPlanePool {
    fn default() -> Self {
        Self::new(BGRA_POOL_CAPACITY, BGRA_POOL_MAX_BYTES)
    }
}

impl PlaneRecycler for BgraPlanePool {
    fn recycle(&self, planes: [Vec<u8>; 2]) {
        let [buf, _unused] = planes;
        let cap = buf.capacity();
        if cap == 0 || cap > self.max_bytes {
            return;
        }
        let excess = {
            let mut free = self
                .free
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if free.len() < self.max_slots {
                free.push(buf);
                None
            } else {
                Some(buf)
            }
        };
        drop(excess);
    }
}

#[cfg(target_os = "macos")]
enum MacZeroCopyError {
    /// Backing structurally disagrees with `VideoFrame` (wrong pixel format family or dimensions);
    /// must fail directly without invoking fallback renderers.
    InvalidBacking(String),
    /// Backing is structurally valid `P010`, but zero-copy cannot honour `frame.matrix` or
    /// `surface.push` failed; fall back to `wgpu` or CPU BGRA.
    FallbackNeeded(String),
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
    /// Bounded pool of reusable CPU NV12 `[Y, UV]` plane buffers recycled by Rune once frames drop.
    nv12_pool: Arc<Nv12PlanePool>,
    /// Bounded pool of reusable packed BGRA8 buffers for CPU `P010` / `P422_10` / `P444_8`
    /// conversion, recycled by Rune once frames drop so steady-state 4K frames avoid per-frame
    /// heap allocation and memset.
    bgra_pool: Arc<BgraPlanePool>,
    /// Explicit DRM modifiers rejected asynchronously by Rune's Vulkan importer, scoped to the
    /// current surface generation / compositor and expiring after [`DMABUF_REJECT_TTL`].
    #[cfg(target_os = "linux")]
    dmabuf_rejects: Arc<DmabufRejectTracker>,
    /// Cached Vulkan DMA-BUF import format list once Rune registers its import target.
    #[cfg(target_os = "linux")]
    dmabuf_formats: DmabufFormatCache,
    /// Bounded LRU cache of `Arc<DmabufBuffer>` keyed by `(dev, ino, offset, stride)` per plane,
    /// dimensions, and modifier so Rune's `Arc::as_ptr`-keyed Vulkan importer reuses imports.
    #[cfg(target_os = "linux")]
    dmabuf_cache: DmabufBufferCache<rune_media_surface::native_surface::linux::DmabufBuffer>,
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
            nv12_pool: Arc::new(Nv12PlanePool::default()),
            bgra_pool: Arc::new(BgraPlanePool::default()),
            #[cfg(target_os = "linux")]
            dmabuf_rejects: Arc::new(DmabufRejectTracker::default()),
            #[cfg(target_os = "linux")]
            dmabuf_formats: DmabufFormatCache::default(),
            #[cfg(target_os = "linux")]
            dmabuf_cache: DmabufBufferCache::default(),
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
        {
            self.dmabuf_formats.invalidate();
            self.dmabuf_cache.clear();
        }
    }

    /// Drop cached Linux DMA-BUF buffer handles (and their duplicated FDs) so idle VRAM is
    /// released immediately on viewer stop or disconnect. No-op off Linux.
    pub fn clear_dmabuf_cache(&mut self) {
        #[cfg(target_os = "linux")]
        {
            self.dmabuf_cache.clear();
        }
    }

    fn reset_compositor_scope(&mut self) {
        self.wgpu.reset_cooldown();
        #[cfg(target_os = "linux")]
        {
            self.dmabuf_rejects.reset_scope();
            self.dmabuf_formats.invalidate();
            self.dmabuf_cache.clear();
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

    /// Sync async DMA-BUF invalidations first, then validate the descriptor and modifier gates so
    /// stale cached buffers are released immediately even when a frame fails descriptor validation
    /// (such as `DRM_FORMAT_MOD_INVALID`) or takes an early fallback return.
    #[cfg(target_os = "linux")]
    fn validate_and_check_linux_dmabuf(
        &mut self,
        desc: LinuxDmabufDesc,
        now: Instant,
    ) -> Result<ValidatedNv12Dmabuf, String> {
        self.dmabuf_cache
            .sync_invalidation_seq(self.dmabuf_rejects.invalidation_seq());
        let validated = validate_linux_dmabuf_desc(desc)?;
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
            rune_media_surface::native_surface::linux::import_target()
                .is_some()
                .then(rune_media_surface::native_surface::linux::import_formats)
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
        Ok(validated)
    }

    #[cfg(target_os = "linux")]
    fn try_push_linux_dmabuf(
        &mut self,
        surface: &NativeSurface,
        frame: &VideoFrame,
        dma: &plugged_in_media::linux::LinuxDmabufFrame,
        now: Instant,
    ) -> Result<SurfacePushResult, String> {
        let validated = self.validate_and_check_linux_dmabuf(
            LinuxDmabufDesc {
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
            },
            now,
        )?;
        let cache_key = DmabufCacheKey::from_validated(
            validated,
            (dma.planes[0].dev, dma.planes[0].ino),
            (dma.planes[1].dev, dma.planes[1].ino),
        );
        let buffer = match cache_key
            .as_ref()
            .and_then(|key| self.dmabuf_cache.get(key))
        {
            Some(cached) => cached,
            None => {
                use rune_media_surface::native_surface::linux::{
                    DRM_FORMAT_NV12, DmabufBuffer, DmabufPlane,
                };

                let (y_fd, y_backing) = dmabuf_fd_backing_len(
                    dma.dup_plane_fd(0)
                        .ok_or_else(|| "failed to dup Linux DMA-BUF Y plane fd".to_owned())?,
                );
                let (uv_fd, uv_backing) = dmabuf_fd_backing_len(
                    dma.dup_plane_fd(1)
                        .ok_or_else(|| "failed to dup Linux DMA-BUF UV plane fd".to_owned())?,
                );
                let backing_bytes = if dma.planes[0].dev == dma.planes[1].dev
                    && dma.planes[0].ino == dma.planes[1].ino
                {
                    y_backing.max(uv_backing)
                } else {
                    y_backing.saturating_add(uv_backing)
                };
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
                let buffer = Arc::new(DmabufBuffer::from_planes(
                    planes,
                    [validated.width, validated.height],
                    DRM_FORMAT_NV12,
                )?);
                if let Some(key) = cache_key {
                    self.dmabuf_cache.insert_with_backing_bytes(
                        key,
                        Arc::clone(&buffer),
                        backing_bytes,
                    );
                }
                buffer
            }
        };
        let dmabuf = wrap_nv12_dmabuf(
            buffer,
            validated.modifier,
            frame.matrix,
            color_info_for_frame(frame),
            dma.clone(),
            Arc::clone(&self.dmabuf_rejects),
        );
        if let Err(err) = surface.push_dmabuf(dmabuf, u64::from(frame.frame_id)) {
            self.dmabuf_formats.invalidate();
            self.dmabuf_cache.clear();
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
        Self::render_via_nv12_renderer_with(renderer, frame, |bytes, frame_id| {
            surface.push_bytes(bytes, frame_id)
        })
    }

    fn render_via_nv12_renderer_with<F>(
        renderer: &mut HeadlessVideoRenderer,
        frame: &VideoFrame,
        upload: F,
    ) -> Result<SurfacePushResult, String>
    where
        F: FnOnce(ByteFrame, u64) -> Result<(), String>,
    {
        // `plugged-in-wgpu` reads `planes.matrix` from `CpuNv12` rather than `frame.matrix`.
        // Keep the GPU upload strictly aligned with `frame.matrix`, matching the CPU converter.
        let aligned;
        let render_frame = match &frame.backing {
            FrameBacking::CpuNv12(buf) if buf.matrix != frame.matrix => {
                let mut fixed_buf = buf.clone();
                fixed_buf.matrix = frame.matrix;
                aligned = VideoFrame {
                    frame_id: frame.frame_id,
                    width: frame.width,
                    height: frame.height,
                    pixel_format: frame.pixel_format,
                    matrix: frame.matrix,
                    is_keyframe: frame.is_keyframe,
                    capture_ts_us: frame.capture_ts_us,
                    decode_done_us: frame.decode_done_us,
                    backing: FrameBacking::CpuNv12(fixed_buf),
                };
                &aligned
            }
            _ => frame,
        };
        let timing = renderer
            .render_frame(render_frame)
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
        upload(bf, u64::from(frame.frame_id))?;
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

    /// Validate and push a macOS `IOSurface`-backed `CVPixelBuffer` (`Nv12` or `P010`) zero-copy
    /// into Rune's Metal `NativeSurface`.
    ///
    /// Returns `Ok(res)` on zero-copy success, `Err(MacZeroCopyError::InvalidBacking(msg))` when
    /// the backing structurally disagrees with `frame` (wrong pixel format family or dimensions;
    /// must fail without invoking fallback renderers), or
    /// `Err(MacZeroCopyError::FallbackNeeded(msg))` when the backing is structurally valid P010
    /// but cannot use zero-copy directly (for example crossed full/video quantization range or
    /// `surface.push` error).
    #[cfg(target_os = "macos")]
    fn try_push_mac_iosurface(
        surface: &NativeSurface,
        frame: &VideoFrame,
        pb: &plugged_in_media::apple::MacPixelBuffer,
    ) -> Result<SurfacePushResult, MacZeroCopyError> {
        #[expect(
            unsafe_code,
            reason = "isolated macOS CoreVideo FFI boundary retaining a live CVPixelBufferRef"
        )]
        let rune_pb = {
            // SAFETY: `pb.raw_pixel_buffer()` is a live `CVPixelBufferRef` produced by VideoToolbox
            // (callers must not mutate the buffer after handing it to `push_frame`);
            // `PixelBuffer::from_raw` retains it for Rune's GPU lifetime.
            unsafe {
                rune_media_surface::native_surface::macos::PixelBuffer::from_raw(
                    pb.raw_pixel_buffer(),
                )
            }
        }
        .map_err(MacZeroCopyError::InvalidBacking)?
        // Attach explicit ColorInfo for both NV12 and P010: prevents untagged <= 576p frames from
        // defaulting to BT.601, matches wgpu/CPU fallback color space, and sets Transfer::Srgb on
        // NV12 so Rune takes the SDR passthrough fast path instead of BT.709->sRGB pow() conversion.
        .with_color(color_info_for_frame(frame));
        let fmt = rune_pb.format().map_err(MacZeroCopyError::InvalidBacking)?;
        match frame.pixel_format {
            PixelFormat::Nv12 if matches!(fmt, Format::Nv12Video | Format::Nv12Full) => {}
            PixelFormat::Nv12 => {
                return Err(MacZeroCopyError::InvalidBacking(format!(
                    "expected NV12 CVPixelBuffer ('420v'/'420f'), got {fmt:?}"
                )));
            }
            PixelFormat::P010 if matches!(fmt, Format::P010Video | Format::P010Full) => {}
            PixelFormat::P010 => {
                return Err(MacZeroCopyError::InvalidBacking(format!(
                    "expected P010 CVPixelBuffer ('x420'/'xf20'), got {fmt:?}"
                )));
            }
            other => {
                return Err(MacZeroCopyError::InvalidBacking(format!(
                    "unsupported macOS zero-copy pixel format {other:?}"
                )));
            }
        }
        let [w, h] = rune_pb.size().map_err(MacZeroCopyError::InvalidBacking)?;
        if w != frame.width || h != frame.height {
            return Err(MacZeroCopyError::InvalidBacking(format!(
                "{:?} CVPixelBuffer size {w}x{h} does not match frame size {}x{}",
                frame.pixel_format, frame.width, frame.height
            )));
        }
        if frame.pixel_format == PixelFormat::P010 {
            let expected_fmt = match frame.matrix {
                ColorMatrix::Bt709Full => Format::P010Full,
                ColorMatrix::Bt709Video => Format::P010Video,
            };
            if fmt != expected_fmt {
                return Err(MacZeroCopyError::FallbackNeeded(format!(
                    "P010 CVPixelBuffer range {fmt:?} disagrees with frame matrix {:?} (expected {expected_fmt:?})",
                    frame.matrix
                )));
            }
        }
        surface
            .push(rune_pb, u64::from(frame.frame_id))
            .map_err(|err| {
                if frame.pixel_format == PixelFormat::P010 {
                    MacZeroCopyError::FallbackNeeded(err)
                } else {
                    MacZeroCopyError::InvalidBacking(err)
                }
            })?;
        Ok(SurfacePushResult {
            used_zero_copy: true,
            used_nv12_renderer: false,
            gpu_timing: None,
        })
    }

    /// Build a pooled BGRA8 [`ByteFrame`] from a CPU or locked `IOSurface` `P422_10` / `P010` /
    /// `P444_8` frame. Shared by production [`Self::push_p422_10_cpu`] and test inspection paths
    /// so byte-level tests exercise the exact same pooled conversion code.
    fn build_cpu_bgra_frame(
        pool: &Arc<BgraPlanePool>,
        frame: &VideoFrame,
    ) -> Result<ByteFrame, String> {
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
                // cross-checks the frame size above, and `convert::*_to_bgra_into` checks the
                // lengths and strides it is handed.
                let planes = Nv12PlanesRef {
                    matrix: frame.matrix,
                    ..p
                };
                let out_len = match frame.pixel_format {
                    PixelFormat::P422_10 => convert::p422_10_output_len(planes)?,
                    PixelFormat::P010 => convert::p010_output_len(planes)?,
                    PixelFormat::P444_8 => convert::p444_8_output_len(planes)?,
                    other => {
                        return Err(format!("CPU BGRA conversion does not support {other:?}"));
                    }
                };
                let mut out = pool.take(out_len);
                let res = match frame.pixel_format {
                    PixelFormat::P422_10 => convert::p422_10_to_bgra_into(planes, &mut out),
                    PixelFormat::P010 => convert::p010_to_bgra_into(planes, &mut out),
                    PixelFormat::P444_8 => convert::p444_8_to_bgra_into(planes, &mut out),
                    _ => unreachable!("checked above"),
                };
                match res {
                    Ok(()) => Ok(out),
                    Err(err) => {
                        pool.recycle([out, Vec::new()]);
                        Err(err)
                    }
                }
            })
            .map_err(|e| format!("extract {:?} planes: {e}", frame.pixel_format))??;
        Ok(ByteFrame {
            width: frame.width,
            height: frame.height,
            format: Format::Bgra,
            color: color_info_for_frame(frame),
            planes: [bgra, Vec::new()],
        })
    }

    /// CPU path for 10-bit `P422_10` / `P010` and 8-bit `P444_8` when no `wgpu` renderer exists
    /// (`without_wgpu()`): convert the CPU planes or locked macOS `IOSurface` planes to BGRA8 into
    /// a pooled buffer and upload once with recycling.
    fn push_p422_10_cpu(
        &self,
        surface: &NativeSurface,
        frame: &VideoFrame,
    ) -> Result<SurfacePushResult, String> {
        let pool = Arc::clone(&self.bgra_pool);
        let bf = Self::build_cpu_bgra_frame(&pool, frame)?;
        surface.push_bytes_with_recycler(bf, u64::from(frame.frame_id), pool)?;
        Ok(SurfacePushResult {
            used_zero_copy: false,
            used_nv12_renderer: false,
            gpu_timing: None,
        })
    }

    /// [`Self::push_p422_10_cpu`] with the upload step passed in. `upload` receives the exact
    /// [`ByteFrame`] produced by [`Self::build_cpu_bgra_frame`] and frame id, so byte-level
    /// tests exercise the production pooled conversion path directly.
    #[cfg(test)]
    fn push_p422_10_cpu_with(
        frame: &VideoFrame,
        upload: impl FnOnce(ByteFrame, u64) -> Result<(), String>,
    ) -> Result<SurfacePushResult, String> {
        let pool = Arc::new(BgraPlanePool::default());
        let bf = Self::build_cpu_bgra_frame(&pool, frame)?;
        upload(bf, u64::from(frame.frame_id))?;
        Ok(SurfacePushResult {
            used_zero_copy: false,
            used_nv12_renderer: false,
            gpu_timing: None,
        })
    }

    /// Push a decoded [`VideoFrame`] into `surface`:
    /// - macOS 8-bit `Nv12` and 10-bit `P010` `IOSurface`: **zero-copy** directly into Rune's Metal
    ///   `NativeSurface` (`P010` falls back gracefully to `wgpu` or CPU BGRA if rejected).
    /// - Linux 8-bit `Nv12` `DMA-BUF`: **zero-copy** directly into Rune's Vulkan `NativeSurface`
    ///   via `push_dmabuf` (holding `LinuxDmabufFrame` alive in `Dmabuf::on_read` until Rune's GPU
    ///   finishes reading), falling back lazily to `plugged-in-wgpu::Nv12Renderer` + `push_bytes`
    ///   if the modifier is `DRM_FORMAT_MOD_INVALID`, unsupported, or recently rejected.
    /// - 10-bit `P422_10` / `P010` and 8-bit `P444_8` (or Linux fallback) with a renderer:
    ///   GPU-rendered via **`plugged-in-wgpu::Nv12Renderer`** and handed to Rune as packed BGRA8
    ///   (honestly marked `used_zero_copy: false`).
    /// - 10-bit `P422_10` / `P010` and 8-bit `P444_8` without a renderer (`without_wgpu()`):
    ///   converted to BGRA8 on the CPU using pooled buffers.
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

        // 1. Fast path: macOS 8-bit NV12 / 10-bit P010 IOSurface -> Rune zero-copy CoreVideo PixelBuffer!
        #[cfg(target_os = "macos")]
        if matches!(frame.pixel_format, PixelFormat::Nv12 | PixelFormat::P010)
            && let FrameBacking::MacPixelBuffer(pb) = &frame.backing
            && pb.has_iosurface()
        {
            match Self::try_push_mac_iosurface(surface, frame, pb) {
                Ok(res) => return Ok(res),
                Err(MacZeroCopyError::InvalidBacking(err)) => {
                    return Err(format!(
                        "macOS {:?} IOSurface rejected: {err}",
                        frame.pixel_format
                    ));
                }
                Err(MacZeroCopyError::FallbackNeeded(zc_err)) => {
                    return if self.wgpu.is_configured() {
                        self.render_with_recovery(surface, frame, &clock)
                    } else {
                        self.push_p422_10_cpu(surface, frame)
                    }
                    .map_err(|fb_err| {
                        format!(
                            "macOS P010 IOSurface zero-copy rejected ({zc_err}) and fallback failed: {fb_err}"
                        )
                    });
                }
            }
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

        // 2. 10-bit P422_10 / P010 and 8-bit P444_8: GPU shader path via
        //    `plugged-in-wgpu::Nv12Renderer` when a renderer was supplied or requested (even while
        //    it heals), otherwise CPU conversion to BGRA8 so 10-bit / 4:2:2 / 4:4:4 planes never
        //    fall into the 8-bit 4:2:0 NV12 uploader.
        if matches!(
            frame.pixel_format,
            PixelFormat::P422_10 | PixelFormat::P444_8 | PixelFormat::P010
        ) {
            if self.wgpu.is_configured() {
                return self.render_with_recovery(surface, frame, &clock);
            }
            return self.push_p422_10_cpu(surface, frame);
        }

        // 3. Portable CPU NV12 path -> single upload into Rune's NV12 shader using pooled buffers.
        let fmt = match frame.matrix {
            ColorMatrix::Bt709Full => Format::Nv12Full,
            ColorMatrix::Bt709Video => Format::Nv12Video,
        };
        let pool = Arc::clone(&self.nv12_pool);
        let [y_out, uv_out] = frame
            .with_nv12_planes(|p| {
                let dims = validate_nv12_planes(p, frame.width, frame.height)?;
                let [mut y_out, mut uv_out] = pool.take(dims.y_out_len, dims.uv_out_len);
                write_nv12_planes_into(p, dims, &mut y_out, &mut uv_out);
                Ok::<_, String>([y_out, uv_out])
            })
            .map_err(|e| format!("extract NV12 planes: {e}"))??;

        let bf = ByteFrame {
            width: frame.width,
            height: frame.height,
            format: fmt,
            color: color_info_for_frame(frame),
            planes: [y_out, uv_out],
        };
        surface.push_bytes_with_recycler(bf, u64::from(frame.frame_id), pool)?;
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

#[derive(Clone, Copy, Debug)]
struct ValidatedNv12Copy {
    w: usize,
    h: usize,
    uv_h: usize,
    y_out_len: usize,
    uv_out_len: usize,
}

/// Validate 8-bit 4:2:0 NV12 plane descriptors and output byte lengths before allocating or
/// pulling pooled buffers. Returns an explicit error instead of panicking on zero/odd dimensions,
/// mismatched backing size, strides shorter than `width`, truncated planes, or arithmetic overflow.
fn validate_nv12_planes(
    p: Nv12PlanesRef<'_>,
    frame_width: u32,
    frame_height: u32,
) -> Result<ValidatedNv12Copy, String> {
    if p.width != frame_width || p.height != frame_height {
        return Err(format!(
            "NV12 backing is {}x{} but the frame is {}x{}",
            p.width, p.height, frame_width, frame_height
        ));
    }
    if frame_width == 0
        || frame_height == 0
        || !frame_width.is_multiple_of(2)
        || !frame_height.is_multiple_of(2)
    {
        return Err(format!(
            "NV12 requires positive even dimensions, got {frame_width}x{frame_height}"
        ));
    }
    let w = usize::try_from(frame_width)
        .map_err(|_| format!("NV12 width {frame_width} exceeds usize"))?;
    let h = usize::try_from(frame_height)
        .map_err(|_| format!("NV12 height {frame_height} exceeds usize"))?;
    let uv_h = h / 2;
    if p.y_stride < w || p.uv_stride < w {
        return Err(format!(
            "NV12 strides (Y {}, UV {}) are shorter than width {w}",
            p.y_stride, p.uv_stride
        ));
    }
    let y_out_len = w
        .checked_mul(h)
        .ok_or_else(|| format!("NV12 Y output size overflows for {w}x{h}"))?;
    let uv_out_len = w
        .checked_mul(uv_h)
        .ok_or_else(|| format!("NV12 UV output size overflows for {w}x{h}"))?;
    let y_needed = h
        .checked_sub(1)
        .and_then(|rows| rows.checked_mul(p.y_stride))
        .and_then(|off| off.checked_add(w))
        .ok_or_else(|| format!("NV12 Y plane size overflows for {w}x{h}"))?;
    let uv_needed = uv_h
        .checked_sub(1)
        .and_then(|rows| rows.checked_mul(p.uv_stride))
        .and_then(|off| off.checked_add(w))
        .ok_or_else(|| format!("NV12 UV plane size overflows for {w}x{h}"))?;
    if p.y_plane.len() < y_needed || p.uv_plane.len() < uv_needed {
        return Err(format!(
            "NV12 planes are truncated for {w}x{h}: Y {} of {y_needed} bytes, UV {} of {uv_needed} bytes",
            p.y_plane.len(),
            p.uv_plane.len()
        ));
    }
    Ok(ValidatedNv12Copy {
        w,
        h,
        uv_h,
        y_out_len,
        uv_out_len,
    })
}

/// Copy validated 8-bit 4:2:0 NV12 planes into caller-supplied destination buffers without
/// reallocating when their capacities already cover `y_out_len` and `uv_out_len`.
fn write_nv12_planes_into(
    p: Nv12PlanesRef<'_>,
    dims: ValidatedNv12Copy,
    y_out: &mut Vec<u8>,
    uv_out: &mut Vec<u8>,
) {
    y_out.clear();
    if y_out.capacity() < dims.y_out_len {
        y_out.reserve_exact(dims.y_out_len);
    }
    if p.y_stride == dims.w {
        y_out.extend_from_slice(&p.y_plane[..dims.y_out_len]);
    } else {
        for row in 0..dims.h {
            let start = row * p.y_stride;
            y_out.extend_from_slice(&p.y_plane[start..start + dims.w]);
        }
    }
    uv_out.clear();
    if uv_out.capacity() < dims.uv_out_len {
        uv_out.reserve_exact(dims.uv_out_len);
    }
    if p.uv_stride == dims.w {
        uv_out.extend_from_slice(&p.uv_plane[..dims.uv_out_len]);
    } else {
        for row in 0..dims.uv_h {
            let start = row * p.uv_stride;
            uv_out.extend_from_slice(&p.uv_plane[start..start + dims.w]);
        }
    }
}

/// Validate and copy 8-bit 4:2:0 NV12 planes into tightly packed Y and interleaved UV buffers.
#[cfg(test)]
fn copy_nv12_planes(
    p: Nv12PlanesRef<'_>,
    frame_width: u32,
    frame_height: u32,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let dims = validate_nv12_planes(p, frame_width, frame_height)?;
    let mut y_out = Vec::with_capacity(dims.y_out_len);
    let mut uv_out = Vec::with_capacity(dims.uv_out_len);
    write_nv12_planes_into(p, dims, &mut y_out, &mut uv_out);
    Ok((y_out, uv_out))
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

        p422_frame.pixel_format = PixelFormat::P010;
        assert_eq!(color_info_for_frame(&p422_frame), BT709_TRANSFER);

        p422_frame.pixel_format = PixelFormat::P444_8;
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

    #[test]
    fn p010_without_wgpu_converts_on_cpu_and_rejects_bad_frames() {
        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();
        let (frame, reference_rgba) = cpu_frame(0xB010, PixelFormat::P010);

        let res = bridge
            .push_frame(&surface, &frame)
            .expect("P010 presents without a wgpu renderer");
        assert!(!res.used_zero_copy);
        assert!(!res.used_nv12_renderer);
        assert!(res.gpu_timing.is_none());
        {
            let latest = surface
                .latest()
                .expect("P010 frame present in NativeSurface");
            assert_eq!(latest.id, 0xB010);
            assert_eq!(latest.size, [640, 360]);
            assert_eq!(latest.format, Format::Bgra);
            assert_eq!(latest.color, BT709_TRANSFER);
        }

        let mut submitted: Option<(ByteFrame, u64)> = None;
        RuneVideoBridge::push_p422_10_cpu_with(&frame, |bytes, frame_id| {
            submitted = Some((bytes, frame_id));
            Ok(())
        })
        .expect("P010 CPU conversion");
        let (bytes, frame_id) = submitted.expect("upload sink called once");
        assert_eq!(frame_id, 0xB010);
        assert_eq!(bytes.format, Format::Bgra);
        assert_eq!(bytes.color, BT709_TRANSFER);
        assert!(bytes.planes[1].is_empty());
        assert_submitted_bgra_matches_reference(&bytes.planes[0], &reference_rgba, 0xB010)
            .expect("submitted P010 BGRA matches reference card");

        // Video-range P010: construct a frame with video-range black (Y=64<<6) on the left and
        // white (Y=940<<6) on the right, intentionally leaving `buf.matrix = Bt709Full` while
        // setting `frame.matrix = Bt709Video` to verify BOTH CPU and GPU honor `frame.matrix`.
        let mut vid_buf = plugged_in_media::Nv12Buffer::with_format(
            64,
            32,
            PixelFormat::P010,
            ColorMatrix::Bt709Full,
        );
        for row in 0..32usize {
            let off = row * vid_buf.y_stride;
            for x in 0..64usize {
                let code10: u16 = if x < 32 { 64 } else { 940 };
                vid_buf.y_plane[off + x * 2..off + x * 2 + 2]
                    .copy_from_slice(&(code10 << 6).to_ne_bytes());
            }
        }
        let video = VideoFrame {
            frame_id: 0xB011,
            width: 64,
            height: 32,
            pixel_format: PixelFormat::P010,
            matrix: ColorMatrix::Bt709Video,
            is_keyframe: true,
            capture_ts_us: 0,
            decode_done_us: 0,
            backing: FrameBacking::CpuNv12(vid_buf),
        };
        bridge.push_frame(&surface, &video).expect("video P010");
        assert_eq!(latest_id(&surface), Some(0xB011));
        let mut cpu_video_bgra: Option<Vec<u8>> = None;
        RuneVideoBridge::push_p422_10_cpu_with(&video, |bytes, _| {
            let [bgra, _] = bytes.planes;
            cpu_video_bgra = Some(bgra);
            Ok(())
        })
        .expect("CPU video P010");
        let cpu_video_bgra = cpu_video_bgra.expect("CPU video BGRA");
        let left_cpu = &cpu_video_bgra[(16 * 64 + 8) * 4..(16 * 64 + 8) * 4 + 4];
        let right_cpu = &cpu_video_bgra[(16 * 64 + 48) * 4..(16 * 64 + 48) * 4 + 4];
        assert!(
            left_cpu[0] <= 2 && left_cpu[1] <= 2 && left_cpu[2] <= 2,
            "CPU video-range black must map near 0, got {left_cpu:?}"
        );
        assert!(
            right_cpu[0] >= 253 && right_cpu[1] >= 253 && right_cpu[2] >= 253,
            "CPU video-range white must map near 255, got {right_cpu:?}"
        );

        // Stale surface generation refuses P010 without touching the surface.
        assert_eq!(bridge.advance_surface_generation(), 1);
        assert!(
            bridge
                .push_frame_for_generation(&surface, &frame, 0)
                .is_err()
        );
        assert_eq!(latest_id(&surface), Some(0xB011));

        // Mislabelled NV12, truncated P010, and odd height are rejected without mutating surface.
        let (mut mislabelled, _) = cpu_frame(0xB012, PixelFormat::Nv12);
        mislabelled.pixel_format = PixelFormat::P010;
        assert!(bridge.push_frame(&surface, &mislabelled).is_err());

        let (mut truncated, _) = cpu_frame(0xB013, PixelFormat::P010);
        if let FrameBacking::CpuNv12(buf) = &mut truncated.backing {
            buf.uv_plane.truncate(buf.uv_plane.len() / 2);
        }
        assert!(bridge.push_frame(&surface, &truncated).is_err());

        let (mut odd_h, _) = cpu_frame(0xB014, PixelFormat::P010);
        odd_h.height = 359;
        if let FrameBacking::CpuNv12(buf) = &mut odd_h.backing {
            buf.height = 359;
        }
        assert!(bridge.push_frame(&surface, &odd_h).is_err());
        assert_eq!(latest_id(&surface), Some(0xB011));

        // Exercise the GPU HeadlessVideoRenderer path when an adapter is available and verify
        // rendered BGRA pixels for BOTH full-range and video-range P010 match CPU levels.
        let Some(mut gpu_bridge) =
            gpu_bridge_or_skip("p010_without_wgpu_converts_on_cpu_and_rejects_bad_frames")
        else {
            return;
        };
        let gpu_res = gpu_bridge
            .push_frame(&surface, &frame)
            .expect("render P010 via HeadlessVideoRenderer into NativeSurface");
        assert!(gpu_res.used_nv12_renderer);
        assert!(gpu_res.gpu_timing.is_some());

        let renderer = gpu_bridge
            .wgpu
            .ensure_with(&Instant::now, renderer_is_dead, gpu_bridge.renderer_init)
            .expect("live wgpu renderer");
        let mut gpu_full_bgra = None;
        RuneVideoBridge::render_via_nv12_renderer_with(renderer, &frame, |bytes, _| {
            let [bgra, _] = bytes.planes;
            gpu_full_bgra = Some(bgra);
            Ok(())
        })
        .expect("GPU full-range P010 readback");
        assert_submitted_bgra_matches_reference(
            gpu_full_bgra.as_ref().expect("GPU full BGRA"),
            &reference_rgba,
            0xB010,
        )
        .expect("GPU full-range P010 BGRA matches reference card");

        let mut gpu_video_bgra = None;
        RuneVideoBridge::render_via_nv12_renderer_with(renderer, &video, |bytes, _| {
            let [bgra, _] = bytes.planes;
            gpu_video_bgra = Some(bgra);
            Ok(())
        })
        .expect("GPU video-range P010 readback");
        let gpu_video_bgra = gpu_video_bgra.expect("GPU video BGRA");
        let left_gpu = &gpu_video_bgra[(16 * 64 + 8) * 4..(16 * 64 + 8) * 4 + 4];
        let right_gpu = &gpu_video_bgra[(16 * 64 + 48) * 4..(16 * 64 + 48) * 4 + 4];
        assert!(
            left_gpu[0] <= 2 && left_gpu[1] <= 2 && left_gpu[2] <= 2,
            "GPU video-range P010 black must honor frame.matrix near 0, got {left_gpu:?}"
        );
        assert!(
            right_gpu[0] >= 253 && right_gpu[1] >= 253 && right_gpu[2] >= 253,
            "GPU video-range P010 white must honor frame.matrix near 255, got {right_gpu:?}"
        );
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
            drm_modifier: rune_media_surface::native_surface::linux::DRM_FORMAT_MOD_LINEAR,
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

    #[test]
    fn dmabuf_buffer_cache_preserves_arc_identity_evicts_lru_and_clears() {
        let base_validated = ValidatedNv12Dmabuf {
            width: 1920,
            height: 1080,
            modifier: 0x0200_0000_1040_1b04,
            y_offset: 0,
            y_stride: 1920,
            uv_offset: 1920 * 1080,
            uv_stride: 1920,
        };

        // Missing inode identity falls back to uncached.
        assert!(DmabufCacheKey::from_validated(base_validated, (0, 0), (0, 0)).is_none());
        assert!(DmabufCacheKey::from_validated(base_validated, (10, 0), (10, 2)).is_none());
        assert!(DmabufCacheKey::from_validated(base_validated, (10, 1), (10, 0)).is_none());

        let key_for = |ino: u64, v: ValidatedNv12Dmabuf| {
            DmabufCacheKey::from_validated(v, (42, ino), (42, ino)).expect("valid key")
        };

        let mut cache = DmabufBufferCache::<u64>::default();
        let k1 = key_for(1, base_validated);
        let b1 = Arc::new(100u64);
        let b1_ptr = Arc::as_ptr(&b1);
        assert!(cache.get(&k1).is_none());
        cache.insert(k1, b1);

        // Cache hit returns the exact same Arc allocation (pointer identity matches).
        let hit = cache.get(&k1).expect("cache hit");
        assert!(std::ptr::eq(Arc::as_ptr(&hit), b1_ptr));

        // Layout, modifier, or inode change misses.
        assert!(cache.get(&key_for(2, base_validated)).is_none());
        assert!(
            cache
                .get(&key_for(
                    1,
                    ValidatedNv12Dmabuf {
                        modifier: 0,
                        ..base_validated
                    }
                ))
                .is_none()
        );
        assert!(
            cache
                .get(&key_for(
                    1,
                    ValidatedNv12Dmabuf {
                        y_stride: 2048,
                        ..base_validated
                    }
                ))
                .is_none()
        );
        assert!(
            cache
                .get(&key_for(
                    1,
                    ValidatedNv12Dmabuf {
                        uv_offset: 1920 * 1088,
                        ..base_validated
                    }
                ))
                .is_none()
        );
        assert!(
            cache
                .get(&key_for(
                    1,
                    ValidatedNv12Dmabuf {
                        width: 1280,
                        height: 720,
                        ..base_validated
                    }
                ))
                .is_none()
        );

        // Bounded LRU eviction at capacity 16.
        for ino in 2..=16u64 {
            cache.insert(key_for(ino, base_validated), Arc::new(ino));
        }
        assert_eq!(cache.len(), DMABUF_BUFFER_CACHE_CAPACITY);

        // Touch ino=1 so ino=2 becomes the least-recently-used entry.
        let hit_again = cache.get(&k1).expect("ino=1 still present");
        assert!(std::ptr::eq(Arc::as_ptr(&hit_again), b1_ptr));

        // Inserting ino=17 evicts ino=2, keeping ino=1 and ino=3..=17.
        cache.insert(key_for(17, base_validated), Arc::new(17));
        assert_eq!(cache.len(), DMABUF_BUFFER_CACHE_CAPACITY);
        assert!(
            cache.get(&key_for(2, base_validated)).is_none(),
            "LRU entry ino=2 must be evicted"
        );
        assert!(
            cache.get(&k1).is_some(),
            "recently accessed ino=1 must survive eviction"
        );

        // Invalidation sequence bump clears all entries.
        cache.sync_invalidation_seq(0);
        assert_eq!(cache.len(), DMABUF_BUFFER_CACHE_CAPACITY);
        cache.sync_invalidation_seq(1);
        assert_eq!(cache.len(), 0);
        assert!(cache.get(&k1).is_none());

        // Explicit clear empties the cache.
        cache.insert(k1, Arc::new(999));
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert_eq!(cache.len(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bridge_clears_dmabuf_cache_on_reset_error_and_generation_advance() {
        use rune_media_surface::native_surface::linux::{
            DRM_FORMAT_NV12, DmabufBuffer, DmabufPlane,
        };

        let width: u32 = 64;
        let height: u32 = 64;
        let y_bytes = u64::from(width) * u64::from(height);
        let path = std::env::temp_dir().join(format!(
            "plugged-in-surface-dmabuf-cache-{}.bin",
            std::process::id()
        ));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("create temp dmabuf file");
        file.set_len(y_bytes + y_bytes / 2).expect("size temp file");
        let _ = std::fs::remove_file(&path);
        let fd: std::os::fd::OwnedFd = file.into();

        let y_bytes_u32 = u32::try_from(y_bytes).expect("y_bytes fits u32");
        let make_buf = || {
            let planes = vec![
                DmabufPlane {
                    fd: fd.try_clone().expect("dup y"),
                    offset: 0,
                    stride: width,
                    modifier: 0,
                },
                DmabufPlane {
                    fd: fd.try_clone().expect("dup uv"),
                    offset: y_bytes_u32,
                    stride: width,
                    modifier: 0,
                },
            ];
            Arc::new(
                DmabufBuffer::from_planes(planes, [width, height], DRM_FORMAT_NV12)
                    .expect("build dmabuf buffer"),
            )
        };
        let key = DmabufCacheKey::from_validated(
            ValidatedNv12Dmabuf {
                width,
                height,
                modifier: 0,
                y_offset: 0,
                y_stride: width,
                uv_offset: y_bytes_u32,
                uv_stride: width,
            },
            (1, 101),
            (1, 101),
        )
        .expect("valid key");

        let mut bridge = RuneVideoBridge::without_wgpu();
        bridge.dmabuf_cache.insert(key, make_buf());
        assert_eq!(bridge.dmabuf_cache.len(), 1);
        bridge.on_compositor_reset();
        assert_eq!(bridge.dmabuf_cache.len(), 0);

        bridge.dmabuf_cache.insert(key, make_buf());
        bridge.notify_async_dmabuf_error();
        assert_eq!(bridge.dmabuf_cache.len(), 0);

        bridge.dmabuf_cache.insert(key, make_buf());
        bridge.advance_surface_generation();
        assert_eq!(bridge.dmabuf_cache.len(), 0);

        bridge.dmabuf_cache.insert(key, make_buf());
        bridge.reset_compositor_scope();
        assert_eq!(bridge.dmabuf_cache.len(), 0);

        bridge.dmabuf_cache.insert(key, make_buf());
        bridge.clear_dmabuf_cache();
        assert_eq!(bridge.dmabuf_cache.len(), 0);
        assert_eq!(bridge.dmabuf_cache.total_bytes(), 0);
    }

    #[test]
    fn dmabuf_buffer_cache_enforces_byte_budget_and_handles_oversized_entries() {
        let hd = ValidatedNv12Dmabuf {
            width: 1920,
            height: 1080,
            modifier: 0,
            y_offset: 0,
            y_stride: 1920,
            uv_offset: 1920 * 1080,
            uv_stride: 1920,
        };
        let uhd_8k = ValidatedNv12Dmabuf {
            width: 7680,
            height: 4320,
            modifier: 0,
            y_offset: 0,
            y_stride: 7680,
            uv_offset: 7680 * 4320,
            uv_stride: 7680,
        };
        let key_for = |ino: u64, v: ValidatedNv12Dmabuf| {
            DmabufCacheKey::from_validated(v, (7, ino), (7, ino)).expect("valid key")
        };

        let bytes_hd = estimate_dmabuf_bytes(&key_for(1, hd), 0);
        let bytes_8k = estimate_dmabuf_bytes(&key_for(1, uhd_8k), 0);
        assert_eq!(bytes_hd, 3_110_400);
        assert_eq!(bytes_8k, 49_766_400);

        // Padded strides and larger backing allocations are budgeted honestly.
        let padded_hd = ValidatedNv12Dmabuf {
            width: 1920,
            height: 1080,
            modifier: 0,
            y_offset: 0,
            y_stride: 4096,
            uv_offset: 4096 * 1088,
            uv_stride: 4096,
        };
        let padded_key = key_for(9, padded_hd);
        assert_eq!(
            estimate_dmabuf_bytes(&padded_key, 0),
            4096 * 1088 + 4096 * 540
        );
        assert_eq!(
            estimate_dmabuf_bytes(&padded_key, 16 * 1024 * 1024),
            16 * 1024 * 1024
        );

        // 256 MB cap fits at most 5 8K NV12 frames (49,766,400 bytes each), below the 16-entry cap.
        let mut default_cache = DmabufBufferCache::<u64>::default();
        for ino in 1..=6u64 {
            default_cache.insert(key_for(ino, uhd_8k), Arc::new(ino));
        }
        assert_eq!(default_cache.len(), 5);
        assert_eq!(default_cache.total_bytes(), 5 * bytes_8k);
        assert!(default_cache.total_bytes() <= MAX_DMABUF_CACHE_BYTES);
        assert!(
            default_cache.get(&key_for(1, uhd_8k)).is_none(),
            "oldest 8K buffer must be evicted by byte budget"
        );
        assert!(default_cache.get(&key_for(6, uhd_8k)).is_some());

        // Tight budget rejects an oversized entry (or oversized backing BO) without corrupting total_bytes.
        let mut small = DmabufBufferCache::<u64>::with_limits(16, bytes_hd * 2);
        small.insert(key_for(1, hd), Arc::new(1));
        small.insert(key_for(2, hd), Arc::new(2));
        assert_eq!(small.total_bytes(), bytes_hd * 2);
        small.insert(key_for(3, uhd_8k), Arc::new(3));
        small.insert_with_backing_bytes(key_for(4, hd), Arc::new(4), bytes_hd * 3);
        assert_eq!(small.len(), 2);
        assert_eq!(small.total_bytes(), bytes_hd * 2);
        assert!(small.get(&key_for(3, uhd_8k)).is_none());
        assert!(small.get(&key_for(4, hd)).is_none());

        // Invalidation clears byte accounting too.
        small.sync_invalidation_seq(1);
        assert_eq!(small.len(), 0);
        assert_eq!(small.total_bytes(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dmabuf_invalidation_syncs_before_rejection_and_unsupported_modifier_returns() {
        use rune_media_surface::native_surface::linux::{
            DRM_FORMAT_NV12, DmabufBuffer, DmabufPlane,
        };

        let width: u32 = 64;
        let height: u32 = 64;
        let y_bytes = u64::from(width) * u64::from(height);
        let path = std::env::temp_dir().join(format!(
            "plugged-in-surface-dmabuf-early-sync-{}.bin",
            std::process::id()
        ));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("create temp dmabuf file");
        file.set_len(y_bytes + y_bytes / 2).expect("size temp file");
        let _ = std::fs::remove_file(&path);
        let fd: std::os::fd::OwnedFd = file.into();
        let y_bytes_u32 = u32::try_from(y_bytes).expect("y_bytes fits u32");

        let make_buf = || {
            let planes = vec![
                DmabufPlane {
                    fd: fd.try_clone().expect("dup y"),
                    offset: 0,
                    stride: width,
                    modifier: 0,
                },
                DmabufPlane {
                    fd: fd.try_clone().expect("dup uv"),
                    offset: y_bytes_u32,
                    stride: width,
                    modifier: 0,
                },
            ];
            Arc::new(
                DmabufBuffer::from_planes(planes, [width, height], DRM_FORMAT_NV12)
                    .expect("build dmabuf buffer"),
            )
        };
        let key = DmabufCacheKey::from_validated(
            ValidatedNv12Dmabuf {
                width,
                height,
                modifier: 0,
                y_offset: 0,
                y_stride: width,
                uv_offset: y_bytes_u32,
                uv_stride: width,
            },
            (1, 202),
            (1, 202),
        )
        .expect("valid key");

        let now = Instant::now();
        let mut bridge = RuneVideoBridge::without_wgpu();
        bridge.dmabuf_cache.insert(key, make_buf());
        assert_eq!(bridge.dmabuf_cache.len(), 1);

        let make_desc = |drm_modifier: u64| LinuxDmabufDesc {
            pixel_format: PixelFormat::Nv12,
            width,
            height,
            drm_fourcc: DRM_FORMAT_NV12_FOURCC,
            drm_modifier,
            num_planes: 2,
            y_offset: 0,
            y_stride: u64::from(width),
            uv_offset: y_bytes,
            uv_stride: u64::from(width),
        };

        // Async rejection bumps invalidation_seq; next production validation/gate check must clear
        // the cache before returning the rejection error.
        let scope = bridge.dmabuf_rejects.scope();
        assert!(bridge.dmabuf_rejects.record_at(
            DRM_FORMAT_NV12_FOURCC,
            0x0200_0000_1040_1b04,
            scope,
            now
        ));
        let err = bridge
            .validate_and_check_linux_dmabuf(make_desc(0x0200_0000_1040_1b04), now)
            .expect_err("rejected modifier must error");
        assert!(err.contains("rejected"), "{err}");
        assert_eq!(
            bridge.dmabuf_cache.len(),
            0,
            "stale cached buffers must be released before rejection early return"
        );
        assert_eq!(bridge.dmabuf_cache.total_bytes(), 0);

        // Also verify cache clears before an invalid-modifier descriptor validation early return.
        bridge.dmabuf_cache.insert(key, make_buf());
        assert_eq!(bridge.dmabuf_cache.len(), 1);
        bridge.dmabuf_rejects.reset_scope();
        let err = bridge
            .validate_and_check_linux_dmabuf(make_desc(DRM_FORMAT_MOD_INVALID_SENTINEL), now)
            .expect_err("invalid modifier must error");
        assert!(
            err.contains("DRM_FORMAT_MOD_INVALID") || err.contains("does not advertise"),
            "{err}"
        );
        assert_eq!(
            bridge.dmabuf_cache.len(),
            0,
            "stale cached buffers must be released before descriptor validation early return"
        );
    }

    #[test]
    fn portable_nv12_copy_rejects_malformed_planes_without_panicking() {
        let good_y = vec![16u8; 4 * 2];
        let good_uv = vec![128u8; 4];
        let good = Nv12PlanesRef {
            width: 4,
            height: 2,
            y_plane: &good_y,
            y_stride: 4,
            uv_plane: &good_uv,
            uv_stride: 4,
            pixel_format: PixelFormat::Nv12,
            matrix: ColorMatrix::Bt709Full,
        };
        let (y, uv) = copy_nv12_planes(good, 4, 2).expect("valid tight NV12");
        assert_eq!(y, good_y);
        assert_eq!(uv, good_uv);

        // Valid padded strides with an unpadded last row.
        let padded_y = [1u8, 2, 3, 4, 0xAA, 0xBB, 5, 6, 7, 8];
        let padded_uv = [9u8, 10, 11, 12];
        let padded = Nv12PlanesRef {
            y_plane: &padded_y,
            y_stride: 6,
            uv_plane: &padded_uv,
            uv_stride: 4,
            ..good
        };
        let (y, uv) = copy_nv12_planes(padded, 4, 2).expect("valid padded NV12");
        assert_eq!(y, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(uv, [9, 10, 11, 12]);

        // Malformed inputs all return Err cleanly without panicking.
        let cases: Vec<(Nv12PlanesRef<'_>, u32, u32, &str)> = vec![
            (
                Nv12PlanesRef {
                    y_plane: &good_y[..good_y.len() - 1],
                    ..good
                },
                4,
                2,
                "short tight Y plane",
            ),
            (
                Nv12PlanesRef {
                    y_plane: &padded_y[..padded_y.len() - 1],
                    y_stride: 6,
                    ..good
                },
                4,
                2,
                "short strided Y plane",
            ),
            (
                Nv12PlanesRef {
                    uv_plane: &good_uv[..good_uv.len() - 1],
                    ..good
                },
                4,
                2,
                "short tight UV plane",
            ),
            (
                Nv12PlanesRef {
                    uv_plane: &good_uv[..2],
                    height: 4,
                    y_plane: &[0u8; 16],
                    ..good
                },
                4,
                4,
                "short strided UV plane",
            ),
            (Nv12PlanesRef { width: 3, ..good }, 3, 2, "odd width"),
            (Nv12PlanesRef { height: 3, ..good }, 4, 3, "odd height"),
            (Nv12PlanesRef { width: 0, ..good }, 0, 2, "zero width"),
            (Nv12PlanesRef { height: 0, ..good }, 4, 0, "zero height"),
            (
                Nv12PlanesRef {
                    y_stride: 3,
                    ..good
                },
                4,
                2,
                "Y stride < width",
            ),
            (
                Nv12PlanesRef {
                    uv_stride: 2,
                    ..good
                },
                4,
                2,
                "UV stride < width",
            ),
            (
                Nv12PlanesRef {
                    y_stride: usize::MAX,
                    ..good
                },
                4,
                2,
                "overflowing Y stride",
            ),
            (
                Nv12PlanesRef {
                    uv_stride: usize::MAX,
                    height: 4,
                    ..good
                },
                4,
                4,
                "overflowing UV stride",
            ),
            (good, 6, 2, "frame/backing dimension mismatch"),
        ];
        for (planes, fw, fh, label) in cases {
            assert!(
                copy_nv12_planes(planes, fw, fh).is_err(),
                "{label} must return Err"
            );
        }

        // End-to-end push_frame refuses a truncated CPU NV12 frame without changing the surface.
        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();
        let (ok_frame, _) = cpu_frame(1, PixelFormat::Nv12);
        bridge.push_frame(&surface, &ok_frame).expect("good frame");

        let (mut bad_y, _) = cpu_frame(2, PixelFormat::Nv12);
        if let FrameBacking::CpuNv12(buf) = &mut bad_y.backing {
            buf.y_plane.truncate(buf.y_plane.len() - 1);
        }
        assert!(bridge.push_frame(&surface, &bad_y).is_err());

        let (mut bad_uv, _) = cpu_frame(3, PixelFormat::Nv12);
        if let FrameBacking::CpuNv12(buf) = &mut bad_uv.backing {
            buf.uv_plane.truncate(buf.uv_plane.len() - 1);
        }
        assert!(bridge.push_frame(&surface, &bad_uv).is_err());

        assert_eq!(
            latest_id(&surface),
            Some(1),
            "bad NV12 frames must not present"
        );
    }

    #[test]
    fn cpu_nv12_plane_pool_reuses_buffers_in_steady_state_and_handles_resizes() {
        let make_frame = |id: u32, w: u32, h: u32| {
            let (nv12, _) = generate_test_card_with_format(w, h, id, PixelFormat::Nv12);
            VideoFrame {
                frame_id: id,
                width: w,
                height: h,
                pixel_format: PixelFormat::Nv12,
                matrix: ColorMatrix::Bt709Full,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::CpuNv12(nv12),
            }
        };

        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();
        let y_small = 320 * 240;
        let uv_small = 320 * 120;

        // Warm-up: frame 1 allocates pair A, frame 2 allocates pair B and recycles pair A.
        bridge
            .push_frame(&surface, &make_frame(1, 320, 240))
            .expect("frame 1");
        assert_eq!(bridge.nv12_pool.len(), 0);
        bridge
            .push_frame(&surface, &make_frame(2, 320, 240))
            .expect("frame 2");
        assert_eq!(bridge.nv12_pool.len(), 1);
        let pair_a = bridge.nv12_pool.peek_all_ptrs_and_caps()[0];
        assert_eq!(pair_a[0].1, y_small);
        assert_eq!(pair_a[1].1, uv_small);

        // Frame 3 pops pair A and recycles pair B.
        bridge
            .push_frame(&surface, &make_frame(3, 320, 240))
            .expect("frame 3");
        assert_eq!(bridge.nv12_pool.len(), 1);
        let pair_b = bridge.nv12_pool.peek_all_ptrs_and_caps()[0];
        assert_eq!(pair_b[0].1, y_small);
        assert_eq!(pair_b[1].1, uv_small);

        // Steady state: pairs A and B alternate with exact same pointers and capacities.
        let mut seen = std::collections::HashSet::new();
        seen.insert(pair_a);
        seen.insert(pair_b);
        for id in 4..=12 {
            bridge
                .push_frame(&surface, &make_frame(id, 320, 240))
                .expect("steady frame");
            assert_eq!(bridge.nv12_pool.len(), 1);
            let recycled = bridge.nv12_pool.peek_all_ptrs_and_caps()[0];
            assert!(
                seen.contains(&recycled),
                "steady-state frame {id} must reuse warmed buffer pointer (got {recycled:?}, known {seen:?})"
            );
            assert_eq!(recycled[0].1, y_small);
            assert_eq!(recycled[1].1, uv_small);
        }

        // Grow to a larger resolution (1280x720): buffers grow cleanly and settle into reuse.
        let y_hd = 1280 * 720;
        let uv_hd = 1280 * 360;
        bridge
            .push_frame(&surface, &make_frame(13, 1280, 720))
            .expect("hd frame 1");
        bridge
            .push_frame(&surface, &make_frame(14, 1280, 720))
            .expect("hd frame 2");
        let hd_pair = bridge.nv12_pool.peek_all_ptrs_and_caps()[0];
        assert_eq!(hd_pair[0].1, y_hd);
        assert_eq!(hd_pair[1].1, uv_hd);

        // Shrink dramatically (320x240): oversized HD buffers are shed rather than retained forever.
        bridge
            .push_frame(&surface, &make_frame(15, 320, 240))
            .expect("small frame 1");
        bridge
            .push_frame(&surface, &make_frame(16, 320, 240))
            .expect("small frame 2");
        let small_pair = bridge.nv12_pool.peek_all_ptrs_and_caps()[0];
        assert_eq!(small_pair[0].1, y_small);
        assert_eq!(small_pair[1].1, uv_small);

        // Dropping the surface returns the final held pair into the pool cleanly.
        drop(surface);
        assert_eq!(bridge.nv12_pool.len(), 2);

        // Oversized buffer above the byte cap is dropped immediately on recycle.
        let pool = Nv12PlanePool::new(2, 1024);
        pool.recycle([Vec::with_capacity(2048), Vec::with_capacity(64)]);
        assert_eq!(pool.len(), 0, "oversized pair must not be retained");

        // Pool stays bounded at max_slots.
        for _ in 0..5 {
            pool.recycle([Vec::with_capacity(256), Vec::with_capacity(128)]);
        }
        assert_eq!(pool.len(), 2, "pool must stay bounded at max_slots");

        // Downsizing prunes ALL oversized idle pairs (not just the selected slot).
        let multi_pool = Nv12PlanePool::new(6, 32 * 1024 * 1024);
        let large_y = 3840 * 2160;
        let large_uv = 3840 * 1080;
        for _ in 0..5 {
            multi_pool.recycle([Vec::with_capacity(large_y), Vec::with_capacity(large_uv)]);
        }
        assert_eq!(multi_pool.len(), 5);
        let [small_y, small_uv] = multi_pool.take(320 * 240, 320 * 120);
        assert_eq!(
            multi_pool.len(),
            0,
            "all 5 oversized idle pairs must be pruned when downsizing"
        );
        assert_eq!(small_y.capacity(), 320 * 240);
        assert_eq!(small_uv.capacity(), 320 * 120);
    }

    #[test]
    fn cpu_p010_bgra_pool_reuses_buffers_in_steady_state_and_handles_resizes() {
        let make_frame = |id: u32, w: u32, h: u32, matrix: ColorMatrix| {
            let (p010, _) = generate_test_card_with_format(w, h, id, PixelFormat::P010);
            VideoFrame {
                frame_id: id,
                width: w,
                height: h,
                pixel_format: PixelFormat::P010,
                matrix,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::CpuNv12(p010),
            }
        };

        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();
        let bgra_small = 320 * 240 * 4;

        // Warm-up: frame 1 allocates buffer A, frame 2 allocates buffer B and recycles buffer A.
        bridge
            .push_frame(&surface, &make_frame(1, 320, 240, ColorMatrix::Bt709Full))
            .expect("p010 frame 1");
        assert_eq!(bridge.bgra_pool.len(), 0);
        bridge
            .push_frame(&surface, &make_frame(2, 320, 240, ColorMatrix::Bt709Video))
            .expect("p010 frame 2");
        assert_eq!(bridge.bgra_pool.len(), 1);
        let buf_a = bridge.bgra_pool.peek_all_ptrs_and_caps()[0];
        assert_eq!(buf_a.1, bgra_small);

        // Frame 3 pops buffer A and recycles buffer B.
        bridge
            .push_frame(&surface, &make_frame(3, 320, 240, ColorMatrix::Bt709Full))
            .expect("p010 frame 3");
        assert_eq!(bridge.bgra_pool.len(), 1);
        let buf_b = bridge.bgra_pool.peek_all_ptrs_and_caps()[0];
        assert_eq!(buf_b.1, bgra_small);

        // Steady state alternates A and B with zero reallocations for both Full and Video ranges.
        let mut seen = std::collections::HashSet::new();
        seen.insert(buf_a);
        seen.insert(buf_b);
        for id in 4..=12 {
            let matrix = if id % 2 == 0 {
                ColorMatrix::Bt709Full
            } else {
                ColorMatrix::Bt709Video
            };
            bridge
                .push_frame(&surface, &make_frame(id, 320, 240, matrix))
                .expect("steady p010 frame");
            assert_eq!(bridge.bgra_pool.len(), 1);
            let recycled = bridge.bgra_pool.peek_all_ptrs_and_caps()[0];
            assert!(
                seen.contains(&recycled),
                "steady-state P010 frame {id} must reuse warmed buffer pointer (got {recycled:?}, known {seen:?})"
            );
            assert_eq!(recycled.1, bgra_small);
        }

        // Grow to 640x480 and then shrink back down to 320x240.
        let bgra_med = 640 * 480 * 4;
        bridge
            .push_frame(&surface, &make_frame(13, 640, 480, ColorMatrix::Bt709Full))
            .expect("med frame 1");
        bridge
            .push_frame(&surface, &make_frame(14, 640, 480, ColorMatrix::Bt709Video))
            .expect("med frame 2");
        assert_eq!(bridge.bgra_pool.peek_all_ptrs_and_caps()[0].1, bgra_med);

        // Oversized buffer above cap is dropped on recycle; pool stays bounded at max_slots.
        let pool = BgraPlanePool::new(2, 1024);
        pool.recycle([Vec::with_capacity(2048), Vec::new()]);
        assert_eq!(pool.len(), 0);
        for _ in 0..5 {
            pool.recycle([Vec::with_capacity(256), Vec::new()]);
        }
        assert_eq!(pool.len(), 2);

        // Downsizing prunes all oversized idle buffers.
        let multi_pool = BgraPlanePool::new(4, BGRA_POOL_MAX_BYTES);
        let large_4k = 3840 * 2160 * 4;
        for _ in 0..4 {
            multi_pool.recycle([Vec::with_capacity(large_4k), Vec::new()]);
        }
        assert_eq!(multi_pool.len(), 4);
        let small = multi_pool.take(bgra_small);
        assert_eq!(multi_pool.len(), 0);
        assert_eq!(small.capacity(), bgra_small);

        drop(surface);
        assert_eq!(bridge.bgra_pool.len(), 2);
    }

    #[test]
    fn cpu_p422_10_and_p444_8_reuse_bgra_pool_in_steady_state() {
        for format in [PixelFormat::P422_10, PixelFormat::P444_8] {
            let make_frame = |id: u32, matrix: ColorMatrix| {
                let (buf, _) = generate_test_card_with_format(320, 240, id, format);
                VideoFrame {
                    frame_id: id,
                    width: 320,
                    height: 240,
                    pixel_format: format,
                    matrix,
                    is_keyframe: true,
                    capture_ts_us: 0,
                    decode_done_us: 0,
                    backing: FrameBacking::CpuNv12(buf),
                }
            };

            let surface = NativeSurface::new();
            let mut bridge = RuneVideoBridge::without_wgpu();
            let bgra_len = 320 * 240 * 4;

            bridge
                .push_frame(&surface, &make_frame(1, ColorMatrix::Bt709Full))
                .expect("frame 1");
            assert_eq!(bridge.bgra_pool.len(), 0);
            bridge
                .push_frame(&surface, &make_frame(2, ColorMatrix::Bt709Video))
                .expect("frame 2");
            assert_eq!(bridge.bgra_pool.len(), 1);
            let buf_a = bridge.bgra_pool.peek_all_ptrs_and_caps()[0];
            assert_eq!(buf_a.1, bgra_len);

            bridge
                .push_frame(&surface, &make_frame(3, ColorMatrix::Bt709Full))
                .expect("frame 3");
            assert_eq!(bridge.bgra_pool.len(), 1);
            let buf_b = bridge.bgra_pool.peek_all_ptrs_and_caps()[0];
            assert_eq!(buf_b.1, bgra_len);

            let mut seen = std::collections::HashSet::new();
            seen.insert(buf_a);
            seen.insert(buf_b);
            for id in 4..=10 {
                let matrix = if id % 2 == 0 {
                    ColorMatrix::Bt709Full
                } else {
                    ColorMatrix::Bt709Video
                };
                bridge
                    .push_frame(&surface, &make_frame(id, matrix))
                    .expect("steady frame");
                assert_eq!(bridge.bgra_pool.len(), 1);
                let recycled = bridge.bgra_pool.peek_all_ptrs_and_caps()[0];
                assert!(
                    seen.contains(&recycled),
                    "steady-state {format:?} frame {id} must reuse pooled buffer pointer"
                );
                let latest = surface.latest().expect("latest frame");
                assert_eq!(latest.format, Format::Bgra);
                assert_eq!(latest.color, BT709_TRANSFER);
            }

            drop(surface);
            assert_eq!(bridge.bgra_pool.len(), 2);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_p010_iosurface_uses_zero_copy_fast_path_and_rejects_mismatch() {
        use plugged_in_media::apple::MacPixelBuffer;

        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();

        for (id, matrix, expected_fmt) in [
            (1u32, ColorMatrix::Bt709Full, Format::P010Full),
            (2u32, ColorMatrix::Bt709Video, Format::P010Video),
        ] {
            let pb = MacPixelBuffer::new_with_format(64, 32, PixelFormat::P010, matrix)
                .expect("allocate P010 IOSurface");
            assert!(pb.has_iosurface());
            let frame = VideoFrame {
                frame_id: id,
                width: 64,
                height: 32,
                pixel_format: PixelFormat::P010,
                matrix,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::MacPixelBuffer(pb),
            };
            let res = bridge
                .push_frame(&surface, &frame)
                .expect("P010 IOSurface zero-copy push");
            assert!(res.used_zero_copy, "{matrix:?} P010 must use zero-copy");
            assert!(!res.used_nv12_renderer);
            assert!(res.gpu_timing.is_none());
            let latest = surface.latest().expect("latest P010 frame");
            assert_eq!(latest.id, u64::from(id));
            assert_eq!(latest.size, [64, 32]);
            assert_eq!(latest.format, expected_fmt);
            assert_eq!(latest.color, BT709_TRANSFER);
        }

        // Mislabelled NV12 CVPixelBuffer presented as P010 must be rejected directly as invalid
        // backing (never passed to a fallback renderer), leaving frame 2 intact.
        let nv12_pb =
            MacPixelBuffer::new_nv12(64, 32, ColorMatrix::Bt709Full).expect("allocate NV12");
        let mislabelled = VideoFrame {
            frame_id: 3,
            width: 64,
            height: 32,
            pixel_format: PixelFormat::P010,
            matrix: ColorMatrix::Bt709Full,
            is_keyframe: true,
            capture_ts_us: 0,
            decode_done_us: 0,
            backing: FrameBacking::MacPixelBuffer(nv12_pb),
        };
        let err = bridge
            .push_frame(&surface, &mislabelled)
            .expect_err("mislabelled NV12-as-P010 must fail");
        assert!(
            err.contains("macOS P010 IOSurface rejected"),
            "unexpected error: {err}"
        );
        assert_eq!(latest_id(&surface), Some(2));

        // Dimension mismatch between VideoFrame and P010 CVPixelBuffer must also reject directly.
        let small_p010 =
            MacPixelBuffer::new_with_format(32, 16, PixelFormat::P010, ColorMatrix::Bt709Full)
                .expect("allocate 32x16 P010");
        let bad_dims = VideoFrame {
            frame_id: 4,
            width: 64,
            height: 32,
            pixel_format: PixelFormat::P010,
            matrix: ColorMatrix::Bt709Full,
            is_keyframe: true,
            capture_ts_us: 0,
            decode_done_us: 0,
            backing: FrameBacking::MacPixelBuffer(small_p010),
        };
        let err = bridge
            .push_frame(&surface, &bad_dims)
            .expect_err("mismatched P010 dimensions must fail");
        assert!(
            err.contains("macOS P010 IOSurface rejected"),
            "unexpected error: {err}"
        );
        assert_eq!(latest_id(&surface), Some(2));

        // Crossed quantization range (P010Video backing labelled Bt709Full, and vice versa) must
        // NOT take zero-copy with the wrong range; it falls back to honour `frame.matrix`.
        for (id, backing_matrix, frame_matrix) in [
            (5u32, ColorMatrix::Bt709Video, ColorMatrix::Bt709Full),
            (6u32, ColorMatrix::Bt709Full, ColorMatrix::Bt709Video),
        ] {
            let pb = MacPixelBuffer::new_with_format(64, 32, PixelFormat::P010, backing_matrix)
                .expect("allocate crossed-range P010 IOSurface");
            let frame = VideoFrame {
                frame_id: id,
                width: 64,
                height: 32,
                pixel_format: PixelFormat::P010,
                matrix: frame_matrix,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::MacPixelBuffer(pb),
            };
            let res = bridge
                .push_frame(&surface, &frame)
                .expect("crossed-range P010 should fall back cleanly");
            assert!(
                !res.used_zero_copy,
                "crossed-range P010 must not take zero-copy with mismatched range"
            );
            let latest = surface.latest().expect("latest fallback frame");
            assert_eq!(latest.id, u64::from(id));
            assert_eq!(latest.format, Format::Bgra);
        }

        // With a wgpu renderer configured: valid P010 takes zero-copy, and structurally invalid
        // backing (mislabelled NV12 or mismatched dimensions) is rejected BEFORE wgpu fallback.
        if let Some(mut gpu_bridge) =
            gpu_bridge_or_skip("macos_p010_iosurface_uses_zero_copy_fast_path")
        {
            let pb =
                MacPixelBuffer::new_with_format(64, 32, PixelFormat::P010, ColorMatrix::Bt709Full)
                    .expect("allocate P010 IOSurface");
            let frame = VideoFrame {
                frame_id: 7,
                width: 64,
                height: 32,
                pixel_format: PixelFormat::P010,
                matrix: ColorMatrix::Bt709Full,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::MacPixelBuffer(pb),
            };
            let res = gpu_bridge
                .push_frame(&surface, &frame)
                .expect("P010 IOSurface zero-copy with wgpu configured");
            assert!(res.used_zero_copy);
            assert!(!res.used_nv12_renderer);
            assert!(res.gpu_timing.is_none());
            assert_eq!(latest_id(&surface), Some(7));

            let bad_gpu_dims = VideoFrame {
                frame_id: 8,
                width: 64,
                height: 32,
                pixel_format: PixelFormat::P010,
                matrix: ColorMatrix::Bt709Full,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::MacPixelBuffer(
                    MacPixelBuffer::new_with_format(
                        32,
                        16,
                        PixelFormat::P010,
                        ColorMatrix::Bt709Full,
                    )
                    .expect("allocate 32x16 P010"),
                ),
            };
            let err = gpu_bridge
                .push_frame(&surface, &bad_gpu_dims)
                .expect_err("wgpu-configured bridge must still reject mismatched P010 dims");
            assert!(err.contains("macOS P010 IOSurface rejected"), "got: {err}");
            assert_eq!(latest_id(&surface), Some(7));

            let bad_gpu_fmt = VideoFrame {
                frame_id: 9,
                width: 64,
                height: 32,
                pixel_format: PixelFormat::P010,
                matrix: ColorMatrix::Bt709Full,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::MacPixelBuffer(
                    MacPixelBuffer::new_nv12(64, 32, ColorMatrix::Bt709Full)
                        .expect("allocate NV12"),
                ),
            };
            let err = gpu_bridge
                .push_frame(&surface, &bad_gpu_fmt)
                .expect_err("wgpu-configured bridge must still reject NV12 labelled as P010");
            assert!(err.contains("macOS P010 IOSurface rejected"), "got: {err}");
            assert_eq!(latest_id(&surface), Some(7));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_nv12_iosurface_sets_srgb_passthrough_and_rejects_invalid_backing() {
        use plugged_in_media::apple::MacPixelBuffer;

        let surface = NativeSurface::new();
        let mut bridge = RuneVideoBridge::without_wgpu();

        // Both full-range ('420f') and video-range ('420v') NV12 carry CoreVideo's ITU_R_709_2
        // transfer attachment; zero-copy must override ColorInfo with BT709_SRGB (Transfer::Srgb)
        // while preserving the CVPixelBuffer's actual Nv12Full/Nv12Video format.
        for (id, matrix, expected_fmt) in [
            (1u32, ColorMatrix::Bt709Full, Format::Nv12Full),
            (2u32, ColorMatrix::Bt709Video, Format::Nv12Video),
        ] {
            let pb = MacPixelBuffer::new_nv12(64, 32, matrix).expect("allocate NV12 IOSurface");
            assert!(pb.has_iosurface());
            #[expect(
                unsafe_code,
                reason = "macOS test verifying raw CVPixelBuffer ColorInfo wrapping"
            )]
            let raw_pb = {
                // SAFETY: `pb` is a live, immutable CVPixelBuffer owned by this test.
                unsafe {
                    rune_media_surface::native_surface::macos::PixelBuffer::from_raw(
                        pb.raw_pixel_buffer(),
                    )
                }
            }
            .expect("wrap raw NV12 CVPixelBuffer");
            assert_eq!(raw_pb.format().expect("raw format"), expected_fmt);
            assert_eq!(
                raw_pb.color().expect("raw color").transfer,
                Transfer::Bt709,
                "fixture should start with CoreVideo ITU_R_709_2 transfer"
            );

            let frame = VideoFrame {
                frame_id: id,
                width: 64,
                height: 32,
                pixel_format: PixelFormat::Nv12,
                matrix,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::MacPixelBuffer(pb),
            };
            let res = bridge
                .push_frame(&surface, &frame)
                .expect("NV12 IOSurface zero-copy push");
            assert!(res.used_zero_copy, "{matrix:?} NV12 must use zero-copy");
            assert!(!res.used_nv12_renderer);
            assert!(res.gpu_timing.is_none());

            let latest = surface.latest().expect("latest NV12 frame");
            assert_eq!(latest.id, u64::from(id));
            assert_eq!(latest.size, [64, 32]);
            assert_eq!(latest.format, expected_fmt);
            assert_eq!(latest.color, BT709_SRGB);
        }

        // Crossed quantization range on NV12 stays zero-copy (no wgpu NV12 fallback on macOS):
        // Rune keeps the CVPixelBuffer's actual '420v'/'420f' format and applies BT709_SRGB.
        for (id, backing_matrix, frame_matrix, expected_fmt) in [
            (
                3u32,
                ColorMatrix::Bt709Video,
                ColorMatrix::Bt709Full,
                Format::Nv12Video,
            ),
            (
                4u32,
                ColorMatrix::Bt709Full,
                ColorMatrix::Bt709Video,
                Format::Nv12Full,
            ),
        ] {
            let pb = MacPixelBuffer::new_nv12(64, 32, backing_matrix)
                .expect("allocate crossed-range NV12 IOSurface");
            let frame = VideoFrame {
                frame_id: id,
                width: 64,
                height: 32,
                pixel_format: PixelFormat::Nv12,
                matrix: frame_matrix,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::MacPixelBuffer(pb),
            };
            let res = bridge
                .push_frame(&surface, &frame)
                .expect("crossed-range NV12 must stay zero-copy");
            assert!(res.used_zero_copy);
            assert!(!res.used_nv12_renderer);
            let latest = surface.latest().expect("latest crossed-range NV12 frame");
            assert_eq!(latest.id, u64::from(id));
            assert_eq!(latest.format, expected_fmt);
            assert_eq!(latest.color, BT709_SRGB);
        }

        // Wrong backing format families (P010 and unsupported P422_10) labelled as NV12 must fail
        // with InvalidBacking and leave frame 4 intact.
        for (id, backing_fmt) in [(5u32, PixelFormat::P010), (6u32, PixelFormat::P422_10)] {
            let pb = MacPixelBuffer::new_with_format(64, 32, backing_fmt, ColorMatrix::Bt709Full)
                .expect("allocate wrong-format IOSurface");
            let frame = VideoFrame {
                frame_id: id,
                width: 64,
                height: 32,
                pixel_format: PixelFormat::Nv12,
                matrix: ColorMatrix::Bt709Full,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::MacPixelBuffer(pb),
            };
            let FrameBacking::MacPixelBuffer(ref mac_pb) = frame.backing else {
                unreachable!();
            };
            assert!(matches!(
                RuneVideoBridge::try_push_mac_iosurface(&surface, &frame, mac_pb),
                Err(MacZeroCopyError::InvalidBacking(_))
            ));
            let err = bridge
                .push_frame(&surface, &frame)
                .expect_err("wrong CVPixelBuffer format labelled as NV12 must fail");
            assert!(err.contains("macOS Nv12 IOSurface rejected"), "got: {err}");
            assert_eq!(latest_id(&surface), Some(4));
        }

        // Dimension mismatch between VideoFrame and NV12 CVPixelBuffer must fail with
        // InvalidBacking and leave frame 4 intact.
        let small_nv12 =
            MacPixelBuffer::new_nv12(32, 16, ColorMatrix::Bt709Full).expect("allocate 32x16 NV12");
        let bad_dims = VideoFrame {
            frame_id: 7,
            width: 64,
            height: 32,
            pixel_format: PixelFormat::Nv12,
            matrix: ColorMatrix::Bt709Full,
            is_keyframe: true,
            capture_ts_us: 0,
            decode_done_us: 0,
            backing: FrameBacking::MacPixelBuffer(small_nv12),
        };
        let FrameBacking::MacPixelBuffer(ref mac_pb) = bad_dims.backing else {
            unreachable!();
        };
        assert!(matches!(
            RuneVideoBridge::try_push_mac_iosurface(&surface, &bad_dims, mac_pb),
            Err(MacZeroCopyError::InvalidBacking(_))
        ));
        let err = bridge
            .push_frame(&surface, &bad_dims)
            .expect_err("mismatched NV12 dimensions must fail");
        assert!(err.contains("macOS Nv12 IOSurface rejected"), "got: {err}");
        assert_eq!(latest_id(&surface), Some(4));

        // With a wgpu renderer configured: valid NV12 takes zero-copy with BT709_SRGB, and
        // structurally invalid NV12 backings fail BEFORE wgpu fallback.
        if let Some(mut gpu_bridge) =
            gpu_bridge_or_skip("macos_nv12_iosurface_sets_srgb_passthrough")
        {
            let pb = MacPixelBuffer::new_nv12(64, 32, ColorMatrix::Bt709Full)
                .expect("allocate NV12 IOSurface");
            let frame = VideoFrame {
                frame_id: 8,
                width: 64,
                height: 32,
                pixel_format: PixelFormat::Nv12,
                matrix: ColorMatrix::Bt709Full,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::MacPixelBuffer(pb),
            };
            let res = gpu_bridge
                .push_frame(&surface, &frame)
                .expect("NV12 IOSurface zero-copy with wgpu configured");
            assert!(res.used_zero_copy);
            assert!(!res.used_nv12_renderer);
            assert!(res.gpu_timing.is_none());
            let latest = surface.latest().expect("latest GPU-configured NV12 frame");
            assert_eq!(latest.id, 8);
            assert_eq!(latest.format, Format::Nv12Full);
            assert_eq!(latest.color, BT709_SRGB);

            let bad_gpu_dims = VideoFrame {
                frame_id: 9,
                width: 64,
                height: 32,
                pixel_format: PixelFormat::Nv12,
                matrix: ColorMatrix::Bt709Full,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::MacPixelBuffer(
                    MacPixelBuffer::new_nv12(32, 16, ColorMatrix::Bt709Full)
                        .expect("allocate 32x16 NV12"),
                ),
            };
            let err = gpu_bridge
                .push_frame(&surface, &bad_gpu_dims)
                .expect_err("wgpu-configured bridge must reject mismatched NV12 dims");
            assert!(err.contains("macOS Nv12 IOSurface rejected"), "got: {err}");
            assert_eq!(latest_id(&surface), Some(8));

            let bad_gpu_fmt = VideoFrame {
                frame_id: 10,
                width: 64,
                height: 32,
                pixel_format: PixelFormat::Nv12,
                matrix: ColorMatrix::Bt709Full,
                is_keyframe: true,
                capture_ts_us: 0,
                decode_done_us: 0,
                backing: FrameBacking::MacPixelBuffer(
                    MacPixelBuffer::new_with_format(
                        64,
                        32,
                        PixelFormat::P010,
                        ColorMatrix::Bt709Full,
                    )
                    .expect("allocate P010"),
                ),
            };
            let err = gpu_bridge
                .push_frame(&surface, &bad_gpu_fmt)
                .expect_err("wgpu-configured bridge must reject P010 labelled as NV12");
            assert!(err.contains("macOS Nv12 IOSurface rejected"), "got: {err}");
            assert_eq!(latest_id(&surface), Some(8));
        }
    }
}
