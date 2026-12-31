//! CPU colour conversion for frames that have no GPU renderer available.
//!
//! [`p422_10_to_bgra`] converts 10-bit 4:2:2 biplanar `P422_10` (`'xf22'` / `P210`, 10 bits in
//! the MSBs of each native-endian `u16`), [`p010_to_bgra`] converts 10-bit 4:2:0 biplanar `P010`
//! (`'xf20'` / `P010_10LE`, 10 bits in the MSBs of each native-endian `u16`), and
//! [`p444_8_to_bgra`] converts 8-bit 4:4:4 biplanar `P444_8` (`'444f'`) into packed BGRA8 for
//! `NativeSurface::push_bytes`. They mirror `plugged_in_media::nv12_to_rgba_bt709`, validate every
//! dimension, stride and plane length up front, and never index outside the planes.

use std::sync::{Mutex, OnceLock, mpsc};

use plugged_in_media::{ColorMatrix, Nv12PlanesRef, PixelFormat};

/// Bytes per `P422_10` sample (`u16`).
const SAMPLE_BYTES: usize = 2;
/// Bytes per output BGRA8 pixel.
const BGRA_BYTES: usize = 4;
/// Minimum frame height before considering parallel row-stripe conversion.
const PARALLEL_MIN_HEIGHT: usize = 64;
/// Minimum total pixel count (`width * height`) before splitting across worker threads
/// (512 × 512), keeping small narrow frames such as 2 × 256 serial.
const PARALLEL_MIN_PIXELS: usize = 262_144;
/// Upper bound on total threads (calling thread + pooled workers) used for CPU YUV-to-BGRA
/// conversion.
const MAX_CONVERT_THREADS: usize = 8;

/// Fixed-point shift (`Q20`) for full-range 10-bit `P422_10` (`u16` in `0..=65535`).
/// All products stay well inside `i32` (max magnitude ~516M vs `i32::MAX` ~2.15B).
const P422_FULL_SHIFT: u32 = 20;
const P422_FULL_HALF: i32 = 1 << (P422_FULL_SHIFT - 1);
const P422_FULL_KY: i32 = 4_080; // round(255 * 2^20 / 65535)
const P422_FULL_KRV: i32 = 6_425; // round(1.5748 * 255 * 2^20 / 65535)
const P422_FULL_KGU: i32 = 764; // round(0.1873 * 255 * 2^20 / 65535)
const P422_FULL_KGV: i32 = 1_910; // round(0.4681 * 255 * 2^20 / 65535)
const P422_FULL_KBU: i32 = 7_571; // round(1.8556 * 255 * 2^20 / 65535)

/// Fixed-point shift (`Q16`) for video-range 10-bit `P422_10` and 8-bit `P444_8`.
const FIX_SHIFT: u32 = 16;
const FIX_HALF: i32 = 1 << (FIX_SHIFT - 1);

const P422_VIDEO_KY: i32 = 19_077; // round(255 * 2^16 / 876)
const P422_VIDEO_KRV: i32 = 29_372; // round(1.5748 * 255 * 2^16 / 896)
const P422_VIDEO_KGU: i32 = 3_493; // round(0.1873 * 255 * 2^16 / 896)
const P422_VIDEO_KGV: i32 = 8_731; // round(0.4681 * 255 * 2^16 / 896)
const P422_VIDEO_KBU: i32 = 34_610; // round(1.8556 * 255 * 2^16 / 896)

const P444_FULL_KRV: i32 = 51_603; // round(1.5748 * 2^15) with du/dv = 2*s - 255
const P444_FULL_KGU: i32 = 6_137; // round(0.1873 * 2^15)
const P444_FULL_KGV: i32 = 15_339; // round(0.4681 * 2^15)
const P444_FULL_KBU: i32 = 60_804; // round(1.8556 * 2^15)

const P444_VIDEO_KY: i32 = 76_309; // round(255 * 2^16 / 219)
const P444_VIDEO_KRV: i32 = 117_489; // round(1.5748 * 255 * 2^16 / 224)
const P444_VIDEO_KGU: i32 = 13_974; // round(0.1873 * 255 * 2^16 / 224)
const P444_VIDEO_KGV: i32 = 34_923; // round(0.4681 * 255 * 2^16 / 224)
const P444_VIDEO_KBU: i32 = 138_438; // round(1.8556 * 255 * 2^16 / 224)

#[inline]
fn round_clamp_u8<const SHIFT: u32>(value: i32, half: i32) -> u8 {
    // Clamp bounds the value to 0..=255, so the narrowing cast cannot truncate.
    ((value + half) >> SHIFT).clamp(0, 255) as u8
}

/// Validated row strides and active byte widths for one biplanar frame.
#[derive(Clone, Copy)]
struct PlaneLayout {
    y_stride: usize,
    uv_stride: usize,
    y_row_bytes: usize,
    uv_row_bytes: usize,
    out_row_bytes: usize,
}

#[derive(Clone, Copy)]
enum StripeFormat {
    P422_10 { full: bool },
    P010 { full: bool },
    P444_8 { full: bool },
}

impl StripeFormat {
    /// Output luma rows sharing one chroma row (`2` for 4:2:0 `P010`, `1` for 4:2:2 and 4:4:4).
    #[inline]
    const fn rows_per_uv(self) -> usize {
        match self {
            Self::P010 { .. } => 2,
            Self::P422_10 { .. } | Self::P444_8 { .. } => 1,
        }
    }
}

#[inline]
fn dispatch_stripe(
    format: StripeFormat,
    layout: PlaneLayout,
    y_stripe: &[u8],
    uv_stripe: &[u8],
    out_stripe: &mut [u8],
) {
    match format {
        StripeFormat::P422_10 { full: true } => {
            convert_p422_10_stripe::<true>(layout, y_stripe, uv_stripe, out_stripe);
        }
        StripeFormat::P422_10 { full: false } => {
            convert_p422_10_stripe::<false>(layout, y_stripe, uv_stripe, out_stripe);
        }
        StripeFormat::P010 { full: true } => {
            convert_p010_stripe::<true>(layout, y_stripe, uv_stripe, out_stripe);
        }
        StripeFormat::P010 { full: false } => {
            convert_p010_stripe::<false>(layout, y_stripe, uv_stripe, out_stripe);
        }
        StripeFormat::P444_8 { full: true } => {
            convert_p444_8_stripe::<true>(layout, y_stripe, uv_stripe, out_stripe);
        }
        StripeFormat::P444_8 { full: false } => {
            convert_p444_8_stripe::<false>(layout, y_stripe, uv_stripe, out_stripe);
        }
    }
}

struct StripeWork {
    format: StripeFormat,
    layout: PlaneLayout,
    y_bytes: Vec<u8>,
    uv_bytes: Vec<u8>,
    out_bytes: Vec<u8>,
}

struct StripeResult {
    y_bytes: Vec<u8>,
    uv_bytes: Vec<u8>,
    out_bytes: Vec<u8>,
}

struct ConvertWorker {
    tx: mpsc::SyncSender<StripeWork>,
    rx: mpsc::Receiver<StripeResult>,
    y_scratch: Vec<u8>,
    uv_scratch: Vec<u8>,
    out_scratch: Vec<u8>,
    dead: bool,
}

struct ConvertPool {
    workers: Vec<ConvertWorker>,
    #[cfg(test)]
    dispatched_jobs: usize,
}

impl ConvertPool {
    fn new(max_workers: usize) -> Self {
        let mut workers = Vec::with_capacity(max_workers);
        for index in 0..max_workers {
            let Some(worker) = spawn_convert_worker(index) else {
                // Stop spawning on thread-creation failure and run with the surviving workers
                // (or serially on the calling thread if zero workers could be created).
                break;
            };
            workers.push(worker);
        }
        Self {
            workers,
            #[cfg(test)]
            dispatched_jobs: 0,
        }
    }
}

fn spawn_convert_worker(index: usize) -> Option<ConvertWorker> {
    let (work_tx, work_rx) = mpsc::sync_channel::<StripeWork>(1);
    let (done_tx, done_rx) = mpsc::sync_channel::<StripeResult>(1);
    #[expect(
        clippy::disallowed_methods,
        reason = "home(convert::spawn_convert_worker): `pi-yuv-convert-N` stripe worker lives as long as its work channel; the JoinHandle is dropped and the worker exits when `work_tx` closes"
    )]
    let spawned = std::thread::Builder::new()
        .name(format!("pi-yuv-convert-{index}"))
        .spawn(move || {
            while let Ok(mut work) = work_rx.recv() {
                dispatch_stripe(
                    work.format,
                    work.layout,
                    &work.y_bytes,
                    &work.uv_bytes,
                    &mut work.out_bytes,
                );
                if done_tx
                    .send(StripeResult {
                        y_bytes: work.y_bytes,
                        uv_bytes: work.uv_bytes,
                        out_bytes: work.out_bytes,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
    spawned.ok().map(|_| ConvertWorker {
        tx: work_tx,
        rx: done_rx,
        y_scratch: Vec::new(),
        uv_scratch: Vec::new(),
        out_scratch: Vec::new(),
        dead: false,
    })
}

fn convert_pool() -> &'static Mutex<ConvertPool> {
    static POOL: OnceLock<Mutex<ConvertPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let avail = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1);
        let max_workers = avail.min(MAX_CONVERT_THREADS).saturating_sub(1);
        Mutex::new(ConvertPool::new(max_workers))
    })
}

/// Choose the number of row-stripes for CPU conversion.
fn convert_thread_count(width: usize, height: usize) -> usize {
    let pixels = width.saturating_mul(height);
    if height < PARALLEL_MIN_HEIGHT || pixels < PARALLEL_MIN_PIXELS {
        return 1;
    }
    let avail = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    avail.min(MAX_CONVERT_THREADS).min(height)
}

struct InFlightStripe<'a> {
    worker_idx: usize,
    y_stripe: &'a [u8],
    uv_stripe: &'a [u8],
    out_stripe: &'a mut [u8],
}

/// Run `format` across `height` output rows, splitting into horizontal stripes across a bounded
/// reusable worker pool when the frame is large enough and more than one core is available.
/// For 4:2:0 `P010`, stripe boundaries are aligned to even row counts so each chroma row stays
/// paired with both of its luma rows. Falls back cleanly to single-threaded execution if thread
/// creation failed, the pool is busy, or a worker channel disconnects. The caller has already
/// validated that `y_plane` and `uv_plane` hold the required rows at their respective strides.
fn run_row_stripes(
    format: StripeFormat,
    width: usize,
    height: usize,
    layout: PlaneLayout,
    y_plane: &[u8],
    uv_plane: &[u8],
    out: &mut [u8],
) {
    let threads = convert_thread_count(width, height);
    if threads <= 1 {
        dispatch_stripe(format, layout, y_plane, uv_plane, out);
        return;
    }
    let Ok(mut pool) = convert_pool().try_lock() else {
        // Another caller already owns the worker pool; run serially to avoid contention.
        dispatch_stripe(format, layout, y_plane, uv_plane, out);
        return;
    };
    let worker_count = pool.workers.len().min(threads - 1);
    if worker_count == 0 {
        dispatch_stripe(format, layout, y_plane, uv_plane, out);
        return;
    }

    let effective_threads = worker_count + 1;
    let rows_per_uv = format.rows_per_uv();
    let stripe_rows = (height / rows_per_uv)
        .div_ceil(effective_threads)
        .max(1)
        .saturating_mul(rows_per_uv);
    let mut y_rem = y_plane;
    let mut uv_rem = uv_plane;
    let mut out_rem = out;
    let mut remaining_rows = height;
    let mut worker_idx = 0usize;
    let mut in_flight: Vec<InFlightStripe<'_>> = Vec::with_capacity(worker_count);

    while remaining_rows > 0 {
        let rows_this = stripe_rows.min(remaining_rows);
        let (out_stripe, out_next) = out_rem.split_at_mut(rows_this * layout.out_row_bytes);
        out_rem = out_next;

        let is_last = rows_this == remaining_rows;
        let y_stripe = if is_last {
            y_rem
        } else {
            let (head, tail) = y_rem.split_at(rows_this * layout.y_stride);
            y_rem = tail;
            head
        };
        let uv_stripe = if is_last {
            uv_rem
        } else {
            let uv_rows_this = rows_this / rows_per_uv;
            let (head, tail) = uv_rem.split_at(uv_rows_this * layout.uv_stride);
            uv_rem = tail;
            head
        };
        remaining_rows -= rows_this;

        if remaining_rows == 0 || worker_idx >= worker_count {
            // Run the final stripe on the calling thread to overlap with the workers.
            dispatch_stripe(format, layout, y_stripe, uv_stripe, out_stripe);
        } else {
            let idx = worker_idx;
            worker_idx += 1;
            let worker = &mut pool.workers[idx];
            let mut y_bytes = std::mem::take(&mut worker.y_scratch);
            y_bytes.clear();
            y_bytes.extend_from_slice(y_stripe);
            let mut uv_bytes = std::mem::take(&mut worker.uv_scratch);
            uv_bytes.clear();
            uv_bytes.extend_from_slice(uv_stripe);
            let mut out_bytes = std::mem::take(&mut worker.out_scratch);
            out_bytes.resize(out_stripe.len(), 0);
            let work = StripeWork {
                format,
                layout,
                y_bytes,
                uv_bytes,
                out_bytes,
            };
            if worker.tx.send(work).is_ok() {
                #[cfg(test)]
                {
                    pool.dispatched_jobs += 1;
                }
                in_flight.push(InFlightStripe {
                    worker_idx: idx,
                    y_stripe,
                    uv_stripe,
                    out_stripe,
                });
            } else {
                worker.dead = true;
                dispatch_stripe(format, layout, y_stripe, uv_stripe, out_stripe);
            }
        }
    }

    let mut saw_dead = false;
    for stripe in in_flight {
        let worker = &mut pool.workers[stripe.worker_idx];
        match worker.rx.recv() {
            Ok(res) if res.out_bytes.len() == stripe.out_stripe.len() => {
                stripe.out_stripe.copy_from_slice(&res.out_bytes);
                worker.y_scratch = res.y_bytes;
                worker.uv_scratch = res.uv_bytes;
                worker.out_scratch = res.out_bytes;
            }
            _ => {
                worker.dead = true;
                saw_dead = true;
                dispatch_stripe(
                    format,
                    layout,
                    stripe.y_stripe,
                    stripe.uv_stripe,
                    stripe.out_stripe,
                );
            }
        }
    }
    if saw_dead || pool.workers.iter().any(|w| w.dead) {
        pool.workers.retain(|w| !w.dead);
    }
}

/// Ensure a poisoned pool mutex is still usable in tests if ever needed.
#[cfg(test)]
fn lock_pool_for_test() -> std::sync::MutexGuard<'static, ConvertPool> {
    convert_pool()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[inline]
fn convert_p422_10_stripe<const FULL: bool>(
    layout: PlaneLayout,
    y_stripe: &[u8],
    uv_stripe: &[u8],
    out_stripe: &mut [u8],
) {
    let rows = y_stripe
        .chunks(layout.y_stride)
        .zip(uv_stripe.chunks(layout.uv_stride))
        .zip(out_stripe.chunks_exact_mut(layout.out_row_bytes));
    for ((y_row, uv_row), out_row) in rows {
        let (Some(y_row), Some(uv_row)) = (
            y_row.get(..layout.y_row_bytes),
            uv_row.get(..layout.uv_row_bytes),
        ) else {
            return;
        };
        // One step is two horizontally adjacent pixels sharing one CbCr pair.
        let pairs = y_row
            .as_chunks::<{ 2 * SAMPLE_BYTES }>()
            .0
            .iter()
            .zip(uv_row.as_chunks::<{ 2 * SAMPLE_BYTES }>().0.iter())
            .zip(out_row.as_chunks_mut::<{ 2 * BGRA_BYTES }>().0.iter_mut());
        if FULL {
            for ((&[y0a, y0b, y1a, y1b], &[ua, ub, va, vb]), out_pair) in pairs {
                let u = i32::from(u16::from_ne_bytes([ua, ub])) - 32_768;
                let v = i32::from(u16::from_ne_bytes([va, vb])) - 32_768;
                let red = P422_FULL_KRV * v;
                let green = -P422_FULL_KGU * u - P422_FULL_KGV * v;
                let blue = P422_FULL_KBU * u;
                let y0 = i32::from(u16::from_ne_bytes([y0a, y0b])) * P422_FULL_KY;
                let y1 = i32::from(u16::from_ne_bytes([y1a, y1b])) * P422_FULL_KY;
                *out_pair = [
                    round_clamp_u8::<P422_FULL_SHIFT>(y0 + blue, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y0 + green, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y0 + red, P422_FULL_HALF),
                    255,
                    round_clamp_u8::<P422_FULL_SHIFT>(y1 + blue, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y1 + green, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y1 + red, P422_FULL_HALF),
                    255,
                ];
            }
        } else {
            for ((&[y0a, y0b, y1a, y1b], &[ua, ub, va, vb]), out_pair) in pairs {
                let u = i32::from(u16::from_ne_bytes([ua, ub]) >> 6) - 512;
                let v = i32::from(u16::from_ne_bytes([va, vb]) >> 6) - 512;
                let red = P422_VIDEO_KRV * v;
                let green = -P422_VIDEO_KGU * u - P422_VIDEO_KGV * v;
                let blue = P422_VIDEO_KBU * u;
                let y0 = (i32::from(u16::from_ne_bytes([y0a, y0b]) >> 6) - 64).clamp(0, 876)
                    * P422_VIDEO_KY;
                let y1 = (i32::from(u16::from_ne_bytes([y1a, y1b]) >> 6) - 64).clamp(0, 876)
                    * P422_VIDEO_KY;
                *out_pair = [
                    round_clamp_u8::<FIX_SHIFT>(y0 + blue, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y0 + green, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y0 + red, FIX_HALF),
                    255,
                    round_clamp_u8::<FIX_SHIFT>(y1 + blue, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y1 + green, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y1 + red, FIX_HALF),
                    255,
                ];
            }
        }
    }
}

#[inline]
fn convert_p010_stripe<const FULL: bool>(
    layout: PlaneLayout,
    y_stripe: &[u8],
    uv_stripe: &[u8],
    out_stripe: &mut [u8],
) {
    let mut y_rows = y_stripe.chunks(layout.y_stride);
    let mut out_rows = out_stripe.chunks_exact_mut(layout.out_row_bytes);
    for uv_row in uv_stripe.chunks(layout.uv_stride) {
        let (Some(y_row0), Some(y_row1), Some(out_row0), Some(out_row1)) = (
            y_rows.next(),
            y_rows.next(),
            out_rows.next(),
            out_rows.next(),
        ) else {
            return;
        };
        let (Some(y_row0), Some(y_row1), Some(uv_row)) = (
            y_row0.get(..layout.y_row_bytes),
            y_row1.get(..layout.y_row_bytes),
            uv_row.get(..layout.uv_row_bytes),
        ) else {
            return;
        };
        // One step is a 2x2 pixel block sharing one CbCr pair.
        let blocks = y_row0
            .as_chunks::<{ 2 * SAMPLE_BYTES }>()
            .0
            .iter()
            .zip(y_row1.as_chunks::<{ 2 * SAMPLE_BYTES }>().0.iter())
            .zip(uv_row.as_chunks::<{ 2 * SAMPLE_BYTES }>().0.iter())
            .zip(
                out_row0
                    .as_chunks_mut::<{ 2 * BGRA_BYTES }>()
                    .0
                    .iter_mut()
                    .zip(out_row1.as_chunks_mut::<{ 2 * BGRA_BYTES }>().0.iter_mut()),
            );
        if FULL {
            for (
                ((&[y00a, y00b, y10a, y10b], &[y01a, y01b, y11a, y11b]), &[ua, ub, va, vb]),
                (out0, out1),
            ) in blocks
            {
                let u = i32::from(u16::from_ne_bytes([ua, ub])) - 32_768;
                let v = i32::from(u16::from_ne_bytes([va, vb])) - 32_768;
                let red = P422_FULL_KRV * v;
                let green = -P422_FULL_KGU * u - P422_FULL_KGV * v;
                let blue = P422_FULL_KBU * u;
                let y00 = i32::from(u16::from_ne_bytes([y00a, y00b])) * P422_FULL_KY;
                let y10 = i32::from(u16::from_ne_bytes([y10a, y10b])) * P422_FULL_KY;
                let y01 = i32::from(u16::from_ne_bytes([y01a, y01b])) * P422_FULL_KY;
                let y11 = i32::from(u16::from_ne_bytes([y11a, y11b])) * P422_FULL_KY;
                *out0 = [
                    round_clamp_u8::<P422_FULL_SHIFT>(y00 + blue, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y00 + green, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y00 + red, P422_FULL_HALF),
                    255,
                    round_clamp_u8::<P422_FULL_SHIFT>(y10 + blue, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y10 + green, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y10 + red, P422_FULL_HALF),
                    255,
                ];
                *out1 = [
                    round_clamp_u8::<P422_FULL_SHIFT>(y01 + blue, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y01 + green, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y01 + red, P422_FULL_HALF),
                    255,
                    round_clamp_u8::<P422_FULL_SHIFT>(y11 + blue, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y11 + green, P422_FULL_HALF),
                    round_clamp_u8::<P422_FULL_SHIFT>(y11 + red, P422_FULL_HALF),
                    255,
                ];
            }
        } else {
            for (
                ((&[y00a, y00b, y10a, y10b], &[y01a, y01b, y11a, y11b]), &[ua, ub, va, vb]),
                (out0, out1),
            ) in blocks
            {
                let u = i32::from(u16::from_ne_bytes([ua, ub]) >> 6) - 512;
                let v = i32::from(u16::from_ne_bytes([va, vb]) >> 6) - 512;
                let red = P422_VIDEO_KRV * v;
                let green = -P422_VIDEO_KGU * u - P422_VIDEO_KGV * v;
                let blue = P422_VIDEO_KBU * u;
                let y00 = (i32::from(u16::from_ne_bytes([y00a, y00b]) >> 6) - 64).clamp(0, 876)
                    * P422_VIDEO_KY;
                let y10 = (i32::from(u16::from_ne_bytes([y10a, y10b]) >> 6) - 64).clamp(0, 876)
                    * P422_VIDEO_KY;
                let y01 = (i32::from(u16::from_ne_bytes([y01a, y01b]) >> 6) - 64).clamp(0, 876)
                    * P422_VIDEO_KY;
                let y11 = (i32::from(u16::from_ne_bytes([y11a, y11b]) >> 6) - 64).clamp(0, 876)
                    * P422_VIDEO_KY;
                *out0 = [
                    round_clamp_u8::<FIX_SHIFT>(y00 + blue, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y00 + green, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y00 + red, FIX_HALF),
                    255,
                    round_clamp_u8::<FIX_SHIFT>(y10 + blue, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y10 + green, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y10 + red, FIX_HALF),
                    255,
                ];
                *out1 = [
                    round_clamp_u8::<FIX_SHIFT>(y01 + blue, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y01 + green, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y01 + red, FIX_HALF),
                    255,
                    round_clamp_u8::<FIX_SHIFT>(y11 + blue, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y11 + green, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(y11 + red, FIX_HALF),
                    255,
                ];
            }
        }
    }
}

#[inline]
fn convert_p444_8_stripe<const FULL: bool>(
    layout: PlaneLayout,
    y_stripe: &[u8],
    uv_stripe: &[u8],
    out_stripe: &mut [u8],
) {
    let rows = y_stripe
        .chunks(layout.y_stride)
        .zip(uv_stripe.chunks(layout.uv_stride))
        .zip(out_stripe.chunks_exact_mut(layout.out_row_bytes));
    for ((y_row, uv_row), out_row) in rows {
        let (Some(y_row), Some(uv_row)) = (
            y_row.get(..layout.y_row_bytes),
            uv_row.get(..layout.uv_row_bytes),
        ) else {
            return;
        };
        let pixels = y_row
            .iter()
            .zip(uv_row.as_chunks::<2>().0.iter())
            .zip(out_row.as_chunks_mut::<BGRA_BYTES>().0.iter_mut());
        if FULL {
            for ((&y_sample, &[u_sample, v_sample]), pixel) in pixels {
                let y = i32::from(y_sample) << FIX_SHIFT;
                let u = i32::from(u_sample) * 2 - 255;
                let v = i32::from(v_sample) * 2 - 255;
                *pixel = [
                    round_clamp_u8::<FIX_SHIFT>(y + P444_FULL_KBU * u, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(
                        y - P444_FULL_KGU * u - P444_FULL_KGV * v,
                        FIX_HALF,
                    ),
                    round_clamp_u8::<FIX_SHIFT>(y + P444_FULL_KRV * v, FIX_HALF),
                    255,
                ];
            }
        } else {
            for ((&y_sample, &[u_sample, v_sample]), pixel) in pixels {
                let y = (i32::from(y_sample) - 16).clamp(0, 219) * P444_VIDEO_KY;
                let u = i32::from(u_sample) - 128;
                let v = i32::from(v_sample) - 128;
                *pixel = [
                    round_clamp_u8::<FIX_SHIFT>(y + P444_VIDEO_KBU * u, FIX_HALF),
                    round_clamp_u8::<FIX_SHIFT>(
                        y - P444_VIDEO_KGU * u - P444_VIDEO_KGV * v,
                        FIX_HALF,
                    ),
                    round_clamp_u8::<FIX_SHIFT>(y + P444_VIDEO_KRV * v, FIX_HALF),
                    255,
                ];
            }
        }
    }
}

/// Smallest plane length holding `rows` rows of `row_bytes` at `stride`.
fn required_plane_len(rows: usize, stride: usize, row_bytes: usize) -> Option<usize> {
    rows.checked_sub(1)?
        .checked_mul(stride)?
        .checked_add(row_bytes)
}

/// Validated geometry and output size for a `P422_10` CPU conversion.
struct ValidatedP422_10 {
    width: usize,
    height: usize,
    layout: PlaneLayout,
    out_len: usize,
    full: bool,
}

fn validate_p422_10(planes: Nv12PlanesRef<'_>) -> Result<ValidatedP422_10, String> {
    if planes.pixel_format != PixelFormat::P422_10 {
        return Err(format!(
            "P422_10 CPU conversion got {:?} planes",
            planes.pixel_format
        ));
    }
    let width = usize::try_from(planes.width)
        .map_err(|_| format!("P422_10 width {} exceeds usize", planes.width))?;
    let height = usize::try_from(planes.height)
        .map_err(|_| format!("P422_10 height {} exceeds usize", planes.height))?;
    if width == 0 || height == 0 || !width.is_multiple_of(2) {
        return Err(format!(
            "P422_10 CPU conversion requires a positive even width and positive height, got {}x{}",
            planes.width, planes.height
        ));
    }
    // Y: `width` samples per row. CbCr: `width / 2` interleaved pairs per row. Same byte count.
    let row_bytes = width.checked_mul(SAMPLE_BYTES).ok_or_else(|| {
        format!(
            "P422_10 row size overflows for {}x{}",
            planes.width, planes.height
        )
    })?;
    if planes.y_stride < row_bytes || planes.uv_stride < row_bytes {
        return Err(format!(
            "P422_10 strides (Y {}, CbCr {}) are shorter than one {row_bytes}-byte row",
            planes.y_stride, planes.uv_stride
        ));
    }
    let y_needed = required_plane_len(height, planes.y_stride, row_bytes);
    let uv_needed = required_plane_len(height, planes.uv_stride, row_bytes);
    let (Some(y_needed), Some(uv_needed)) = (y_needed, uv_needed) else {
        return Err(format!(
            "P422_10 plane size overflows for {}x{}",
            planes.width, planes.height
        ));
    };
    if planes.y_plane.len() < y_needed || planes.uv_plane.len() < uv_needed {
        return Err(format!(
            "P422_10 planes are truncated for {}x{}: Y {} of {y_needed} bytes, CbCr {} of {uv_needed} bytes",
            planes.width,
            planes.height,
            planes.y_plane.len(),
            planes.uv_plane.len()
        ));
    }
    let out_row_bytes = width.checked_mul(BGRA_BYTES);
    let out_len = out_row_bytes.and_then(|row| row.checked_mul(height));
    let (Some(out_row_bytes), Some(out_len)) = (out_row_bytes, out_len) else {
        return Err(format!(
            "P422_10 BGRA output size overflows for {}x{}",
            planes.width, planes.height
        ));
    };

    Ok(ValidatedP422_10 {
        width,
        height,
        layout: PlaneLayout {
            y_stride: planes.y_stride,
            uv_stride: planes.uv_stride,
            y_row_bytes: row_bytes,
            uv_row_bytes: row_bytes,
            out_row_bytes,
        },
        out_len,
        full: matches!(planes.matrix, ColorMatrix::Bt709Full),
    })
}

/// Validate `P422_10` planes and return the required tightly packed BGRA8 byte length.
pub(crate) fn p422_10_output_len(planes: Nv12PlanesRef<'_>) -> Result<usize, String> {
    validate_p422_10(planes).map(|validated| validated.out_len)
}

/// Convert `P422_10` planes into tightly packed BGRA8 (`width * height * 4` bytes, alpha 255)
/// written directly into `dst`, using the BT.709 full-range or video-range matrix in
/// `planes.matrix`.
///
/// Reuses `dst`'s existing allocation without reallocating (or zero-filling when `dst.len()`
/// already equals `width * height * 4`). Returns an error, without panicking or modifying `dst`,
/// for a non-`P422_10` format, a zero dimension, an odd width (4:2:2 chroma pairs need an even
/// width), strides shorter than one row, or planes shorter than the dimensions need. An odd
/// height is valid because 4:2:2 has one chroma row per luma row.
pub(crate) fn p422_10_to_bgra_into(
    planes: Nv12PlanesRef<'_>,
    dst: &mut Vec<u8>,
) -> Result<(), String> {
    let validated = validate_p422_10(planes)?;
    if dst.len() != validated.out_len {
        dst.clear();
        dst.resize(validated.out_len, 0);
    }
    let format = StripeFormat::P422_10 {
        full: validated.full,
    };
    run_row_stripes(
        format,
        validated.width,
        validated.height,
        validated.layout,
        planes.y_plane,
        planes.uv_plane,
        dst,
    );
    Ok(())
}

/// Convert `P422_10` planes to tightly packed BGRA8 (`width * height * 4` bytes, alpha 255).
/// Thin wrapper around [`p422_10_to_bgra_into`] retained for tests.
#[cfg(test)]
pub(crate) fn p422_10_to_bgra(planes: Nv12PlanesRef<'_>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    p422_10_to_bgra_into(planes, &mut out)?;
    Ok(out)
}

/// Validated geometry and output size for a `P010` CPU conversion.
struct ValidatedP010 {
    width: usize,
    height: usize,
    layout: PlaneLayout,
    out_len: usize,
    full: bool,
}

fn validate_p010(planes: Nv12PlanesRef<'_>) -> Result<ValidatedP010, String> {
    if planes.pixel_format != PixelFormat::P010 {
        return Err(format!(
            "P010 CPU conversion got {:?} planes",
            planes.pixel_format
        ));
    }
    let width = usize::try_from(planes.width)
        .map_err(|_| format!("P010 width {} exceeds usize", planes.width))?;
    let height = usize::try_from(planes.height)
        .map_err(|_| format!("P010 height {} exceeds usize", planes.height))?;
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(format!(
            "P010 CPU conversion requires positive even dimensions, got {}x{}",
            planes.width, planes.height
        ));
    }
    // Y: `width` u16 samples per row. CbCr: `width / 2` interleaved pairs of u16 per row (`width * 2` bytes).
    let row_bytes = width.checked_mul(SAMPLE_BYTES).ok_or_else(|| {
        format!(
            "P010 row size overflows for {}x{}",
            planes.width, planes.height
        )
    })?;
    let uv_height = height / 2;
    if planes.y_stride < row_bytes || planes.uv_stride < row_bytes {
        return Err(format!(
            "P010 strides (Y {}, CbCr {}) are shorter than one {row_bytes}-byte row",
            planes.y_stride, planes.uv_stride
        ));
    }
    let y_needed = required_plane_len(height, planes.y_stride, row_bytes);
    let uv_needed = required_plane_len(uv_height, planes.uv_stride, row_bytes);
    let (Some(y_needed), Some(uv_needed)) = (y_needed, uv_needed) else {
        return Err(format!(
            "P010 plane size overflows for {}x{}",
            planes.width, planes.height
        ));
    };
    if planes.y_plane.len() < y_needed || planes.uv_plane.len() < uv_needed {
        return Err(format!(
            "P010 planes are truncated for {}x{}: Y {} of {y_needed} bytes, CbCr {} of {uv_needed} bytes",
            planes.width,
            planes.height,
            planes.y_plane.len(),
            planes.uv_plane.len()
        ));
    }
    let out_row_bytes = width.checked_mul(BGRA_BYTES);
    let out_len = out_row_bytes.and_then(|row| row.checked_mul(height));
    let (Some(out_row_bytes), Some(out_len)) = (out_row_bytes, out_len) else {
        return Err(format!(
            "P010 BGRA output size overflows for {}x{}",
            planes.width, planes.height
        ));
    };

    Ok(ValidatedP010 {
        width,
        height,
        layout: PlaneLayout {
            y_stride: planes.y_stride,
            uv_stride: planes.uv_stride,
            y_row_bytes: row_bytes,
            uv_row_bytes: row_bytes,
            out_row_bytes,
        },
        out_len,
        full: matches!(planes.matrix, ColorMatrix::Bt709Full),
    })
}

/// Validate `P010` planes and return the required tightly packed BGRA8 byte length.
pub(crate) fn p010_output_len(planes: Nv12PlanesRef<'_>) -> Result<usize, String> {
    validate_p010(planes).map(|validated| validated.out_len)
}

/// Convert 10-bit 4:2:0 biplanar `P010` (`'xf20'` / `P010_10LE`, 10 bits in the MSBs of each
/// native-endian `u16`) planes into tightly packed BGRA8 (`width * height * 4` bytes, alpha 255)
/// written directly into `dst`, using the BT.709 full-range or video-range matrix in
/// `planes.matrix`.
///
/// Reuses `dst`'s existing allocation without reallocating (or zero-filling when `dst.len()`
/// already equals `width * height * 4`). Returns an error without panicking or modifying `dst`
/// for a non-`P010` format, zero or odd dimensions, strides shorter than one row, or planes
/// shorter than the dimensions require.
pub(crate) fn p010_to_bgra_into(
    planes: Nv12PlanesRef<'_>,
    dst: &mut Vec<u8>,
) -> Result<(), String> {
    let validated = validate_p010(planes)?;
    if dst.len() != validated.out_len {
        dst.clear();
        dst.resize(validated.out_len, 0);
    }
    let format = StripeFormat::P010 {
        full: validated.full,
    };
    run_row_stripes(
        format,
        validated.width,
        validated.height,
        validated.layout,
        planes.y_plane,
        planes.uv_plane,
        dst,
    );
    Ok(())
}

/// Convert 10-bit 4:2:0 biplanar `P010` planes into tightly packed BGRA8 written into `out`.
/// Thin wrapper around [`p010_to_bgra_into`] retained for tests.
#[cfg(test)]
pub(crate) fn p010_to_bgra(planes: Nv12PlanesRef<'_>, out: &mut Vec<u8>) -> Result<(), String> {
    p010_to_bgra_into(planes, out)
}

/// Validated geometry and output size for a `P444_8` CPU conversion.
struct ValidatedP444_8 {
    width: usize,
    height: usize,
    layout: PlaneLayout,
    out_len: usize,
    full: bool,
}

fn validate_p444_8(planes: Nv12PlanesRef<'_>) -> Result<ValidatedP444_8, String> {
    if planes.pixel_format != PixelFormat::P444_8 {
        return Err(format!(
            "P444_8 CPU conversion got {:?} planes",
            planes.pixel_format
        ));
    }
    let width = usize::try_from(planes.width)
        .map_err(|_| format!("P444_8 width {} exceeds usize", planes.width))?;
    let height = usize::try_from(planes.height)
        .map_err(|_| format!("P444_8 height {} exceeds usize", planes.height))?;
    if width == 0 || height == 0 {
        return Err(format!(
            "P444_8 CPU conversion requires positive dimensions, got {}x{}",
            planes.width, planes.height
        ));
    }
    let y_row_bytes = width;
    let uv_row_bytes = width.checked_mul(2).ok_or_else(|| {
        format!(
            "P444_8 chroma row size overflows for {}x{}",
            planes.width, planes.height
        )
    })?;
    if planes.y_stride < y_row_bytes || planes.uv_stride < uv_row_bytes {
        return Err(format!(
            "P444_8 strides (Y {}, CbCr {}) are shorter than ({y_row_bytes}, {uv_row_bytes})",
            planes.y_stride, planes.uv_stride
        ));
    }
    let y_needed = required_plane_len(height, planes.y_stride, y_row_bytes);
    let uv_needed = required_plane_len(height, planes.uv_stride, uv_row_bytes);
    let (Some(y_needed), Some(uv_needed)) = (y_needed, uv_needed) else {
        return Err(format!(
            "P444_8 plane size overflows for {}x{}",
            planes.width, planes.height
        ));
    };
    if planes.y_plane.len() < y_needed || planes.uv_plane.len() < uv_needed {
        return Err(format!(
            "P444_8 planes are truncated for {}x{}: Y {} of {y_needed} bytes, CbCr {} of {uv_needed} bytes",
            planes.width,
            planes.height,
            planes.y_plane.len(),
            planes.uv_plane.len()
        ));
    }
    let out_row_bytes = width.checked_mul(BGRA_BYTES);
    let out_len = out_row_bytes.and_then(|row| row.checked_mul(height));
    let (Some(out_row_bytes), Some(out_len)) = (out_row_bytes, out_len) else {
        return Err(format!(
            "P444_8 BGRA output size overflows for {}x{}",
            planes.width, planes.height
        ));
    };

    Ok(ValidatedP444_8 {
        width,
        height,
        layout: PlaneLayout {
            y_stride: planes.y_stride,
            uv_stride: planes.uv_stride,
            y_row_bytes,
            uv_row_bytes,
            out_row_bytes,
        },
        out_len,
        full: matches!(planes.matrix, ColorMatrix::Bt709Full),
    })
}

/// Validate `P444_8` planes and return the required tightly packed BGRA8 byte length.
pub(crate) fn p444_8_output_len(planes: Nv12PlanesRef<'_>) -> Result<usize, String> {
    validate_p444_8(planes).map(|validated| validated.out_len)
}

/// Convert 8-bit 4:4:4 biplanar `P444_8` (`'444f'`) planes into tightly packed BGRA8
/// (`width * height * 4` bytes, alpha 255) written directly into `dst`, using the BT.709 matrix
/// in `planes.matrix`.
///
/// Reuses `dst`'s existing allocation without reallocating (or zero-filling when `dst.len()`
/// already equals `width * height * 4`). Returns an error without panicking or modifying `dst`
/// for a non-`P444_8` format, zero dimensions, short strides, or truncated planes.
pub(crate) fn p444_8_to_bgra_into(
    planes: Nv12PlanesRef<'_>,
    dst: &mut Vec<u8>,
) -> Result<(), String> {
    let validated = validate_p444_8(planes)?;
    if dst.len() != validated.out_len {
        dst.clear();
        dst.resize(validated.out_len, 0);
    }
    let format = StripeFormat::P444_8 {
        full: validated.full,
    };
    run_row_stripes(
        format,
        validated.width,
        validated.height,
        validated.layout,
        planes.y_plane,
        planes.uv_plane,
        dst,
    );
    Ok(())
}

/// Convert 8-bit 4:4:4 biplanar `P444_8` (`'444f'`) planes to tightly packed BGRA8
/// (`width * height * 4` bytes, alpha 255). Thin wrapper around [`p444_8_to_bgra_into`] retained
/// for tests.
#[cfg(test)]
pub(crate) fn p444_8_to_bgra(planes: Nv12PlanesRef<'_>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    p444_8_to_bgra_into(planes, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugged_in_media::{
        Nv12Buffer, generate_test_card_with_format, nv12_to_rgba_bt709, rgba_to_p422_10_bt709_full,
    };

    /// Build a `P422_10` buffer where every pixel has the same 10-bit Y, Cb and Cr code.
    fn solid_p422(
        width: u32,
        height: u32,
        matrix: ColorMatrix,
        (y, cb, cr): (u16, u16, u16),
    ) -> Nv12Buffer {
        let mut buf = Nv12Buffer::with_format(width, height, PixelFormat::P422_10, matrix);
        for sample in buf.y_plane.as_chunks_mut::<2>().0 {
            *sample = (y << 6).to_ne_bytes();
        }
        for pair in buf.uv_plane.as_chunks_mut::<4>().0 {
            pair[..2].copy_from_slice(&(cb << 6).to_ne_bytes());
            pair[2..].copy_from_slice(&(cr << 6).to_ne_bytes());
        }
        buf
    }

    fn assert_all_pixels(bgra: &[u8], expected: [u8; 4]) {
        assert!(!bgra.is_empty());
        for &pixel in bgra.as_chunks::<4>().0 {
            assert_eq!(pixel, expected);
        }
    }

    #[test]
    fn a07_p422_10_full_range_grey_levels_convert_exactly() {
        let white = solid_p422(4, 2, ColorMatrix::Bt709Full, (1023, 512, 512));
        let bgra = p422_10_to_bgra(white.planes()).expect("white");
        assert_eq!(bgra.len(), 4 * 2 * 4);
        assert_all_pixels(&bgra, [255, 255, 255, 255]);

        let black = solid_p422(4, 2, ColorMatrix::Bt709Full, (0, 512, 512));
        assert_all_pixels(
            &p422_10_to_bgra(black.planes()).expect("black"),
            [0, 0, 0, 255],
        );

        // Mid grey: 512 << 6 = 32768 -> 32768 / 65535 * 255 = 127.5 -> 128.
        let grey = solid_p422(4, 2, ColorMatrix::Bt709Full, (512, 512, 512));
        assert_all_pixels(
            &p422_10_to_bgra(grey.planes()).expect("grey"),
            [128, 128, 128, 255],
        );
    }

    #[test]
    fn a07_p422_10_video_range_maps_64_to_black_and_940_to_white() {
        let white = solid_p422(2, 2, ColorMatrix::Bt709Video, (940, 512, 512));
        assert_all_pixels(
            &p422_10_to_bgra(white.planes()).expect("video white"),
            [255, 255, 255, 255],
        );
        let black = solid_p422(2, 2, ColorMatrix::Bt709Video, (64, 512, 512));
        assert_all_pixels(
            &p422_10_to_bgra(black.planes()).expect("video black"),
            [0, 0, 0, 255],
        );
        // Below-black and above-white codes clamp instead of wrapping.
        let sub_black = solid_p422(2, 2, ColorMatrix::Bt709Video, (0, 512, 512));
        assert_all_pixels(
            &p422_10_to_bgra(sub_black.planes()).expect("sub black"),
            [0, 0, 0, 255],
        );
        let super_white = solid_p422(2, 2, ColorMatrix::Bt709Video, (1023, 512, 512));
        assert_all_pixels(
            &p422_10_to_bgra(super_white.planes()).expect("super white"),
            [255, 255, 255, 255],
        );
        // The same 940 code read as full range is not white: the matrix is honoured.
        let full = solid_p422(2, 2, ColorMatrix::Bt709Full, (940, 512, 512));
        let bgra = p422_10_to_bgra(full.planes()).expect("full 940");
        assert_eq!(bgra[..4], [234u8, 234, 234, 255]);
    }

    #[test]
    fn a07_p422_10_primaries_land_in_the_right_bgra_channels() {
        // Encode pure RGB primaries with the media crate's forward transform, then check that
        // the channel order out of the CPU path is B, G, R, A.
        for (rgb, name) in [
            ([255u8, 0, 0], "red"),
            ([0, 255, 0], "green"),
            ([0, 0, 255], "blue"),
        ] {
            let rgba: Vec<u8> = (0..4 * 2)
                .flat_map(|_| [rgb[0], rgb[1], rgb[2], 255])
                .collect();
            let buf = rgba_to_p422_10_bt709_full(&rgba, 4, 2);
            let bgra = p422_10_to_bgra(buf.planes()).expect(name);
            for &pixel in bgra.as_chunks::<4>().0 {
                assert!(pixel[2].abs_diff(rgb[0]) <= 2, "{name} R {pixel:?}");
                assert!(pixel[1].abs_diff(rgb[1]) <= 2, "{name} G {pixel:?}");
                assert!(pixel[0].abs_diff(rgb[2]) <= 2, "{name} B {pixel:?}");
                assert_eq!(pixel[3], 255);
            }
        }
    }

    #[test]
    fn a07_p422_10_matches_media_reference_for_both_matrices_and_padded_strides() {
        let (card, _) = generate_test_card_with_format(320, 240, 3, PixelFormat::P422_10);
        for matrix in [ColorMatrix::Bt709Full, ColorMatrix::Bt709Video] {
            let planes = Nv12PlanesRef {
                matrix,
                ..card.planes()
            };
            let bgra = p422_10_to_bgra(planes).expect("convert test card");
            let reference = nv12_to_rgba_bt709(planes);
            assert_eq!(bgra.len(), reference.len());
            for (&ours, &theirs) in bgra
                .as_chunks::<4>()
                .0
                .iter()
                .zip(reference.as_chunks::<4>().0.iter())
            {
                assert!(ours[0].abs_diff(theirs[2]) <= 1, "B {ours:?} vs {theirs:?}");
                assert!(ours[1].abs_diff(theirs[1]) <= 1, "G {ours:?} vs {theirs:?}");
                assert!(ours[2].abs_diff(theirs[0]) <= 1, "R {ours:?} vs {theirs:?}");
                assert_eq!(ours[3], 255);
            }
        }

        // Re-pack the same picture with 6 bytes of row padding (as IOSurface rows have) and an
        // unpadded last row. The output must be byte-identical to the tight layout.
        let tight = p422_10_to_bgra(card.planes()).expect("tight");
        let pad = 6usize;
        let row_bytes = card.y_stride;
        let stride = row_bytes + pad;
        let repack = |plane: &[u8]| {
            let mut out = Vec::new();
            let mut rows = plane.chunks_exact(row_bytes).peekable();
            while let Some(row) = rows.next() {
                out.extend_from_slice(row);
                if rows.peek().is_some() {
                    out.extend(std::iter::repeat_n(0xAB, pad));
                }
            }
            out
        };
        let y_padded = repack(&card.y_plane);
        let uv_padded = repack(&card.uv_plane);
        let padded = p422_10_to_bgra(Nv12PlanesRef {
            y_plane: &y_padded,
            y_stride: stride,
            uv_plane: &uv_padded,
            uv_stride: stride,
            ..card.planes()
        })
        .expect("padded strides");
        assert_eq!(padded, tight);
    }

    #[test]
    fn a07_p422_10_odd_height_and_minimum_size_convert() {
        // 4:2:2 has full vertical chroma resolution, so an odd height is well formed.
        let y_plane: Vec<u8> = (0..2 * 3)
            .flat_map(|_| (1023u16 << 6).to_ne_bytes())
            .collect();
        let uv_plane: Vec<u8> = (0..2 * 3)
            .flat_map(|_| (512u16 << 6).to_ne_bytes())
            .collect();
        let planes = Nv12PlanesRef {
            width: 2,
            height: 3,
            y_plane: &y_plane,
            y_stride: 4,
            uv_plane: &uv_plane,
            uv_stride: 4,
            pixel_format: PixelFormat::P422_10,
            matrix: ColorMatrix::Bt709Full,
        };
        let bgra = p422_10_to_bgra(planes).expect("2x3");
        assert_eq!(bgra.len(), 2 * 3 * 4);
        assert_all_pixels(&bgra, [255, 255, 255, 255]);

        let one_row = Nv12PlanesRef {
            height: 1,
            ..planes
        };
        assert_eq!(p422_10_to_bgra(one_row).expect("2x1").len(), 2 * 4);
    }

    #[test]
    fn a07_p422_10_invalid_dimensions_and_truncated_planes_error_without_panic() {
        let good = solid_p422(4, 2, ColorMatrix::Bt709Full, (512, 512, 512));
        let planes = good.planes();
        assert!(p422_10_to_bgra(planes).is_ok());

        let reject = |planes: Nv12PlanesRef<'_>, why: &str| {
            assert!(p422_10_to_bgra(planes).is_err(), "{why} must be rejected");
        };
        reject(
            Nv12PlanesRef {
                pixel_format: PixelFormat::Nv12,
                ..planes
            },
            "8-bit NV12 planes",
        );
        reject(Nv12PlanesRef { width: 0, ..planes }, "zero width");
        reject(
            Nv12PlanesRef {
                height: 0,
                ..planes
            },
            "zero height",
        );
        reject(Nv12PlanesRef { width: 3, ..planes }, "odd width");
        reject(Nv12PlanesRef { width: 1, ..planes }, "width 1");
        reject(
            Nv12PlanesRef { width: 6, ..planes },
            "width wider than the stride",
        );
        reject(
            Nv12PlanesRef {
                height: 3,
                ..planes
            },
            "height taller than the planes",
        );
        reject(
            Nv12PlanesRef {
                width: u32::MAX - 1,
                height: u32::MAX,
                ..planes
            },
            "huge dimensions",
        );
        reject(
            Nv12PlanesRef {
                y_stride: 0,
                ..planes
            },
            "zero Y stride",
        );
        reject(
            Nv12PlanesRef {
                uv_stride: 7,
                ..planes
            },
            "short CbCr stride",
        );
        reject(
            Nv12PlanesRef {
                y_stride: usize::MAX,
                ..planes
            },
            "overflowing Y stride",
        );
        reject(
            Nv12PlanesRef {
                y_plane: &planes.y_plane[..planes.y_plane.len() - 1],
                ..planes
            },
            "truncated Y plane",
        );
        reject(
            Nv12PlanesRef {
                uv_plane: &planes.uv_plane[..planes.uv_plane.len() - 1],
                ..planes
            },
            "truncated CbCr plane",
        );
        reject(
            Nv12PlanesRef {
                y_plane: &[],
                uv_plane: &[],
                ..planes
            },
            "empty planes",
        );
        // An 8-bit NV12 buffer mislabelled as P422_10 is half the size and must not be read.
        let nv12 = Nv12Buffer::new(4, 2, ColorMatrix::Bt709Full);
        reject(
            Nv12PlanesRef {
                pixel_format: PixelFormat::P422_10,
                ..nv12.planes()
            },
            "NV12-sized planes labelled P422_10",
        );
    }

    #[test]
    fn p444_8_matches_media_reference_and_rejects_bad_planes() {
        let (card, _ref_rgba) = generate_test_card_with_format(320, 240, 5, PixelFormat::P444_8);
        let bgra = p444_8_to_bgra(card.planes()).expect("P444_8 CPU conversion");
        let media_rgba = nv12_to_rgba_bt709(card.planes());
        assert_eq!(bgra.len(), media_rgba.len());
        let mut max_diff = 0u8;
        for (b, r) in bgra
            .as_chunks::<4>()
            .0
            .iter()
            .zip(media_rgba.as_chunks::<4>().0.iter())
        {
            max_diff = max_diff
                .max(b[0].abs_diff(r[2]))
                .max(b[1].abs_diff(r[1]))
                .max(b[2].abs_diff(r[0]))
                .max(b[3].abs_diff(r[3]));
        }
        assert!(max_diff <= 1, "P444_8 BGRA max channel diff {max_diff} > 1");

        // NV12 planes mislabelled as P444_8 must fail cleanly instead of reading out of bounds.
        let nv12 = Nv12Buffer::new(8, 4, ColorMatrix::Bt709Full);
        let err = p444_8_to_bgra(Nv12PlanesRef {
            pixel_format: PixelFormat::P444_8,
            ..nv12.planes()
        })
        .expect_err("NV12 planes mislabelled as P444_8 must fail");
        assert!(!err.is_empty());
    }

    /// Reference scalar float BT.709 conversion matching the original pre-fixed-point formulas.
    fn ref_unit_to_u8(value: f32) -> u8 {
        (value.clamp(0.0, 1.0) * 255.0).round() as u8
    }

    fn ref_p422_10_pixel(y: u16, u: u16, v: u16, matrix: ColorMatrix) -> [u8; 4] {
        let (yf, uf, vf) = match matrix {
            ColorMatrix::Bt709Full => (
                f32::from(y) / 65535.0,
                f32::from(u) / 65535.0 - 0.5,
                f32::from(v) / 65535.0 - 0.5,
            ),
            ColorMatrix::Bt709Video => (
                (f32::from(y >> 6) - 64.0).clamp(0.0, 876.0) / 876.0,
                (f32::from(u >> 6) - 512.0) / 896.0,
                (f32::from(v >> 6) - 512.0) / 896.0,
            ),
        };
        [
            ref_unit_to_u8(yf + 1.8556 * uf),
            ref_unit_to_u8(yf - 0.1873 * uf - 0.4681 * vf),
            ref_unit_to_u8(yf + 1.5748 * vf),
            255,
        ]
    }

    fn ref_p444_8_pixel(y: u8, u: u8, v: u8, matrix: ColorMatrix) -> [u8; 4] {
        let (yf, uf, vf) = match matrix {
            ColorMatrix::Bt709Full => (
                f32::from(y) / 255.0,
                f32::from(u) / 255.0 - 0.5,
                f32::from(v) / 255.0 - 0.5,
            ),
            ColorMatrix::Bt709Video => (
                (f32::from(y) - 16.0).clamp(0.0, 219.0) / 219.0,
                (f32::from(u) - 128.0) / 224.0,
                (f32::from(v) - 128.0) / 224.0,
            ),
        };
        [
            ref_unit_to_u8(yf + 1.8556 * uf),
            ref_unit_to_u8(yf - 0.1873 * uf - 0.4681 * vf),
            ref_unit_to_u8(yf + 1.5748 * vf),
            255,
        ]
    }

    #[test]
    fn fixed_point_bt709_matches_reference_across_small_odd_and_multi_stripe_dimensions() {
        let p422_dims = [(2u32, 1u32), (6, 3), (320, 257), (324, 512)];
        for (width, height) in p422_dims {
            let w = width as usize;
            let h = height as usize;
            let row_bytes = w * 2;
            let mut y_plane = vec![0u8; row_bytes * h];
            let mut uv_plane = vec![0u8; row_bytes * h];
            for row in 0..h {
                for x in 0..w {
                    // Spread across full 10-bit range including sub-black and super-white codes.
                    let y10 = ((row * 37 + x * 19) % 1024) as u16;
                    let idx = row * row_bytes + x * 2;
                    y_plane[idx..idx + 2].copy_from_slice(&(y10 << 6).to_ne_bytes());
                }
                for x in (0..w).step_by(2) {
                    let u10 = ((row * 53 + x * 29) % 1024) as u16;
                    let v10 = ((row * 41 + x * 67) % 1024) as u16;
                    let idx = row * row_bytes + x * 2;
                    uv_plane[idx..idx + 2].copy_from_slice(&(u10 << 6).to_ne_bytes());
                    uv_plane[idx + 2..idx + 4].copy_from_slice(&(v10 << 6).to_ne_bytes());
                }
            }
            for matrix in [ColorMatrix::Bt709Full, ColorMatrix::Bt709Video] {
                let planes = Nv12PlanesRef {
                    width,
                    height,
                    y_plane: &y_plane,
                    y_stride: row_bytes,
                    uv_plane: &uv_plane,
                    uv_stride: row_bytes,
                    pixel_format: PixelFormat::P422_10,
                    matrix,
                };
                let bgra = p422_10_to_bgra(planes).expect("P422_10 fixed-point");
                assert_eq!(bgra.len(), w * h * 4);
                let mut max_diff = 0u8;
                for row in 0..h {
                    let y_row = &y_plane[row * row_bytes..];
                    let uv_row = &uv_plane[row * row_bytes..];
                    let out_row = &bgra[row * w * 4..];
                    for x in (0..w).step_by(2) {
                        let u = u16::from_ne_bytes([uv_row[x * 2], uv_row[x * 2 + 1]]);
                        let v = u16::from_ne_bytes([uv_row[x * 2 + 2], uv_row[x * 2 + 3]]);
                        for dx in 0..2 {
                            let y =
                                u16::from_ne_bytes([y_row[(x + dx) * 2], y_row[(x + dx) * 2 + 1]]);
                            let expected = ref_p422_10_pixel(y, u, v, matrix);
                            let px = &out_row[(x + dx) * 4..(x + dx) * 4 + 4];
                            for c in 0..4 {
                                max_diff = max_diff.max(px[c].abs_diff(expected[c]));
                            }
                            assert_eq!(px[3], 255);
                        }
                    }
                }
                assert!(
                    max_diff <= 1,
                    "P422_10 {matrix:?} {width}x{height} max diff {max_diff} > 1"
                );
            }
        }

        let p444_dims = [(1u32, 1u32), (5, 3), (319, 257), (320, 512)];
        for (width, height) in p444_dims {
            let w = width as usize;
            let h = height as usize;
            let y_stride = w;
            let uv_stride = w * 2;
            let mut y_plane = vec![0u8; y_stride * h];
            let mut uv_plane = vec![0u8; uv_stride * h];
            for row in 0..h {
                for x in 0..w {
                    y_plane[row * y_stride + x] = ((row * 37 + x * 19) % 256) as u8;
                    let idx = row * uv_stride + x * 2;
                    uv_plane[idx] = ((row * 53 + x * 29) % 256) as u8;
                    uv_plane[idx + 1] = ((row * 41 + x * 67) % 256) as u8;
                }
            }
            for matrix in [ColorMatrix::Bt709Full, ColorMatrix::Bt709Video] {
                let planes = Nv12PlanesRef {
                    width,
                    height,
                    y_plane: &y_plane,
                    y_stride,
                    uv_plane: &uv_plane,
                    uv_stride,
                    pixel_format: PixelFormat::P444_8,
                    matrix,
                };
                let bgra = p444_8_to_bgra(planes).expect("P444_8 fixed-point");
                assert_eq!(bgra.len(), w * h * 4);
                let mut max_diff = 0u8;
                for row in 0..h {
                    let y_row = &y_plane[row * y_stride..];
                    let uv_row = &uv_plane[row * uv_stride..];
                    let out_row = &bgra[row * w * 4..];
                    for x in 0..w {
                        let expected =
                            ref_p444_8_pixel(y_row[x], uv_row[x * 2], uv_row[x * 2 + 1], matrix);
                        let px = &out_row[x * 4..x * 4 + 4];
                        for c in 0..4 {
                            max_diff = max_diff.max(px[c].abs_diff(expected[c]));
                        }
                        assert_eq!(px[3], 255);
                    }
                }
                assert!(
                    max_diff <= 1,
                    "P444_8 {matrix:?} {width}x{height} max diff {max_diff} > 1"
                );
            }
        }
    }

    #[test]
    fn thread_gating_keeps_small_and_narrow_frames_serial() {
        assert_eq!(convert_thread_count(2, 256), 1);
        assert_eq!(convert_thread_count(16, 1080), 1);
        assert_eq!(convert_thread_count(320, 240), 1);
        assert_eq!(convert_thread_count(512, 511), 1);
        assert_eq!(convert_thread_count(4096, 63), 1);

        let avail = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1);
        let expected = avail.min(MAX_CONVERT_THREADS);
        assert_eq!(convert_thread_count(512, 512), expected);
        assert_eq!(convert_thread_count(4096, 64), expected);
        assert_eq!(convert_thread_count(1920, 1080), expected);
    }

    #[test]
    fn parallel_pool_matches_serial_and_reuses_workers_across_frames() {
        let width = 512u32;
        let height = 512u32;
        let w = width as usize;
        let h = height as usize;
        let row_bytes = w * 2;
        let mut y_plane = vec![0u8; row_bytes * h];
        let mut uv_plane = vec![0u8; row_bytes * h];
        for row in 0..h {
            for x in 0..w {
                let y10 = ((row * 31 + x * 17) % 1024) as u16;
                let idx = row * row_bytes + x * 2;
                y_plane[idx..idx + 2].copy_from_slice(&(y10 << 6).to_ne_bytes());
            }
            for x in (0..w).step_by(2) {
                let u10 = ((row * 43 + x * 23) % 1024) as u16;
                let v10 = ((row * 59 + x * 71) % 1024) as u16;
                let idx = row * row_bytes + x * 2;
                uv_plane[idx..idx + 2].copy_from_slice(&(u10 << 6).to_ne_bytes());
                uv_plane[idx + 2..idx + 4].copy_from_slice(&(v10 << 6).to_ne_bytes());
            }
        }
        let planes = Nv12PlanesRef {
            width,
            height,
            y_plane: &y_plane,
            y_stride: row_bytes,
            uv_plane: &uv_plane,
            uv_stride: row_bytes,
            pixel_format: PixelFormat::P422_10,
            matrix: ColorMatrix::Bt709Full,
        };
        let layout = PlaneLayout {
            y_stride: row_bytes,
            uv_stride: row_bytes,
            y_row_bytes: row_bytes,
            uv_row_bytes: row_bytes,
            out_row_bytes: w * BGRA_BYTES,
        };
        let mut serial_out = vec![0u8; w * h * BGRA_BYTES];
        convert_p422_10_stripe::<true>(layout, &y_plane, &uv_plane, &mut serial_out);

        let before = {
            let pool = lock_pool_for_test();
            (pool.workers.len(), pool.dispatched_jobs)
        };
        let first = p422_10_to_bgra(planes).expect("first large frame");
        let after_first = {
            let pool = lock_pool_for_test();
            (pool.workers.len(), pool.dispatched_jobs)
        };
        let second = p422_10_to_bgra(planes).expect("second large frame");
        let after_second = {
            let pool = lock_pool_for_test();
            (pool.workers.len(), pool.dispatched_jobs)
        };

        assert_eq!(first, serial_out);
        assert_eq!(second, serial_out);
        assert_eq!(after_first.0, before.0, "pool worker count stays fixed");
        assert_eq!(after_second.0, before.0, "pool worker count stays fixed");
        if before.0 > 0 {
            assert!(
                after_first.1 >= before.1 + before.0,
                "first large frame dispatches stripes to pooled workers"
            );
            assert!(
                after_second.1 >= after_first.1 + before.0,
                "second large frame reuses pooled workers"
            );
        }

        // Narrow frame stays serial and does not dispatch to the pool.
        let narrow_y = vec![0u8; 2 * 2 * 256];
        let narrow_uv = vec![0u8; 2 * 2 * 256];
        let narrow = Nv12PlanesRef {
            width: 2,
            height: 256,
            y_plane: &narrow_y,
            y_stride: 4,
            uv_plane: &narrow_uv,
            uv_stride: 4,
            pixel_format: PixelFormat::P422_10,
            matrix: ColorMatrix::Bt709Full,
        };
        assert_eq!(p422_10_to_bgra(narrow).expect("2x256").len(), 2 * 256 * 4);
        let after_narrow = lock_pool_for_test().dispatched_jobs;
        assert_eq!(after_narrow, after_second.1, "2x256 must run serially");
    }

    fn solid_p010(
        width: u32,
        height: u32,
        matrix: ColorMatrix,
        (y, cb, cr): (u16, u16, u16),
    ) -> Nv12Buffer {
        let mut buf = Nv12Buffer::with_format(width, height, PixelFormat::P010, matrix);
        for sample in buf.y_plane.as_chunks_mut::<2>().0 {
            *sample = (y << 6).to_ne_bytes();
        }
        for pair in buf.uv_plane.as_chunks_mut::<4>().0 {
            pair[..2].copy_from_slice(&(cb << 6).to_ne_bytes());
            pair[2..].copy_from_slice(&(cr << 6).to_ne_bytes());
        }
        buf
    }

    #[test]
    fn p010_full_and_video_range_endpoints_and_primaries_convert_accurately() {
        let mut out = Vec::new();
        let white = solid_p010(4, 4, ColorMatrix::Bt709Full, (1023, 512, 512));
        p010_to_bgra(white.planes(), &mut out).expect("P010 full white");
        assert_eq!(out.len(), 4 * 4 * 4);
        assert_all_pixels(&out, [255, 255, 255, 255]);

        let black = solid_p010(4, 4, ColorMatrix::Bt709Full, (0, 512, 512));
        p010_to_bgra(black.planes(), &mut out).expect("P010 full black");
        assert_all_pixels(&out, [0, 0, 0, 255]);

        let grey = solid_p010(4, 4, ColorMatrix::Bt709Full, (512, 512, 512));
        p010_to_bgra(grey.planes(), &mut out).expect("P010 full grey");
        assert_all_pixels(&out, [128, 128, 128, 255]);

        let vid_white = solid_p010(2, 2, ColorMatrix::Bt709Video, (940, 512, 512));
        p010_to_bgra(vid_white.planes(), &mut out).expect("P010 video white");
        assert_all_pixels(&out, [255, 255, 255, 255]);

        let vid_black = solid_p010(2, 2, ColorMatrix::Bt709Video, (64, 512, 512));
        p010_to_bgra(vid_black.planes(), &mut out).expect("P010 video black");
        assert_all_pixels(&out, [0, 0, 0, 255]);

        let sub_black = solid_p010(2, 2, ColorMatrix::Bt709Video, (0, 512, 512));
        p010_to_bgra(sub_black.planes(), &mut out).expect("P010 video sub-black");
        assert_all_pixels(&out, [0, 0, 0, 255]);

        let super_white = solid_p010(2, 2, ColorMatrix::Bt709Video, (1023, 512, 512));
        p010_to_bgra(super_white.planes(), &mut out).expect("P010 video super-white");
        assert_all_pixels(&out, [255, 255, 255, 255]);

        // Same 940 code read as full range is not white: matrix is honoured.
        let full_940 = solid_p010(2, 2, ColorMatrix::Bt709Full, (940, 512, 512));
        p010_to_bgra(full_940.planes(), &mut out).expect("P010 full 940");
        assert_eq!(out[..4], [234u8, 234, 234, 255]);

        // Verify BT.709 primaries land in B, G, R, A channel order.
        for (rgb, name) in [
            ([255u8, 0, 0], "red"),
            ([0, 255, 0], "green"),
            ([0, 0, 255], "blue"),
        ] {
            let rgba: Vec<u8> = (0..4 * 4)
                .flat_map(|_| [rgb[0], rgb[1], rgb[2], 255])
                .collect();
            let buf = plugged_in_media::pattern::rgba_to_p010_bt709_full(&rgba, 4, 4);
            p010_to_bgra(buf.planes(), &mut out).expect(name);
            for &pixel in out.as_chunks::<4>().0 {
                assert!(pixel[2].abs_diff(rgb[0]) <= 2, "{name} R {pixel:?}");
                assert!(pixel[1].abs_diff(rgb[1]) <= 2, "{name} G {pixel:?}");
                assert!(pixel[0].abs_diff(rgb[2]) <= 2, "{name} B {pixel:?}");
                assert_eq!(pixel[3], 255);
            }
        }
    }

    #[test]
    fn p010_matches_float_and_media_reference_across_odd_stripe_and_padded_layouts() {
        let (card, _) = generate_test_card_with_format(320, 240, 9, PixelFormat::P010);
        let mut tight = Vec::new();
        for matrix in [ColorMatrix::Bt709Full, ColorMatrix::Bt709Video] {
            let planes = Nv12PlanesRef {
                matrix,
                ..card.planes()
            };
            p010_to_bgra(planes, &mut tight).expect("P010 test card");
            let reference = nv12_to_rgba_bt709(planes);
            assert_eq!(tight.len(), reference.len());
            for (&ours, &theirs) in tight
                .as_chunks::<4>()
                .0
                .iter()
                .zip(reference.as_chunks::<4>().0.iter())
            {
                assert!(ours[0].abs_diff(theirs[2]) <= 1, "B {ours:?} vs {theirs:?}");
                assert!(ours[1].abs_diff(theirs[1]) <= 1, "G {ours:?} vs {theirs:?}");
                assert!(ours[2].abs_diff(theirs[0]) <= 1, "R {ours:?} vs {theirs:?}");
                assert_eq!(ours[3], 255);
            }
        }

        // Re-pack with padded strides (different Y vs UV padding) and an exact unpadded final row.
        p010_to_bgra(card.planes(), &mut tight).expect("tight P010");
        let row_bytes = card.y_stride;
        let repack = |plane: &[u8], pad: usize| {
            let mut out = Vec::new();
            let mut rows = plane.chunks_exact(row_bytes).peekable();
            while let Some(row) = rows.next() {
                out.extend_from_slice(row);
                if rows.peek().is_some() {
                    out.extend(std::iter::repeat_n(0xCD, pad));
                }
            }
            out
        };
        let y_pad = 6usize;
        let uv_pad = 10usize;
        let y_padded = repack(&card.y_plane, y_pad);
        let uv_padded = repack(&card.uv_plane, uv_pad);
        let mut padded = Vec::new();
        p010_to_bgra(
            Nv12PlanesRef {
                y_plane: &y_padded,
                y_stride: row_bytes + y_pad,
                uv_plane: &uv_padded,
                uv_stride: row_bytes + uv_pad,
                ..card.planes()
            },
            &mut padded,
        )
        .expect("padded P010");
        assert_eq!(padded, tight);

        // Compare against scalar float reference across small, odd-stripe-count, and parallel frames.
        for (width, height) in [(2u32, 2u32), (6, 6), (320, 258), (512, 514)] {
            let w = width as usize;
            let h = height as usize;
            let row_bytes = w * 2;
            let uv_h = h / 2;
            let mut y_plane = vec![0u8; row_bytes * h];
            let mut uv_plane = vec![0u8; row_bytes * uv_h];
            for row in 0..h {
                for x in 0..w {
                    let y10 = ((row * 37 + x * 19) % 1024) as u16;
                    let idx = row * row_bytes + x * 2;
                    y_plane[idx..idx + 2].copy_from_slice(&(y10 << 6).to_ne_bytes());
                }
            }
            for cy in 0..uv_h {
                for x in (0..w).step_by(2) {
                    let u10 = ((cy * 53 + x * 29) % 1024) as u16;
                    let v10 = ((cy * 41 + x * 67) % 1024) as u16;
                    let idx = cy * row_bytes + x * 2;
                    uv_plane[idx..idx + 2].copy_from_slice(&(u10 << 6).to_ne_bytes());
                    uv_plane[idx + 2..idx + 4].copy_from_slice(&(v10 << 6).to_ne_bytes());
                }
            }
            for matrix in [ColorMatrix::Bt709Full, ColorMatrix::Bt709Video] {
                let planes = Nv12PlanesRef {
                    width,
                    height,
                    y_plane: &y_plane,
                    y_stride: row_bytes,
                    uv_plane: &uv_plane,
                    uv_stride: row_bytes,
                    pixel_format: PixelFormat::P010,
                    matrix,
                };
                let mut bgra = Vec::new();
                p010_to_bgra(planes, &mut bgra).expect("P010 fixed-point");
                assert_eq!(bgra.len(), w * h * 4);
                let mut max_diff = 0u8;
                for row in 0..h {
                    let y_row = &y_plane[row * row_bytes..];
                    let uv_row = &uv_plane[(row / 2) * row_bytes..];
                    let out_row = &bgra[row * w * 4..];
                    for x in (0..w).step_by(2) {
                        let u = u16::from_ne_bytes([uv_row[x * 2], uv_row[x * 2 + 1]]);
                        let v = u16::from_ne_bytes([uv_row[x * 2 + 2], uv_row[x * 2 + 3]]);
                        for dx in 0..2 {
                            let y =
                                u16::from_ne_bytes([y_row[(x + dx) * 2], y_row[(x + dx) * 2 + 1]]);
                            let expected = ref_p422_10_pixel(y, u, v, matrix);
                            let px = &out_row[(x + dx) * 4..(x + dx) * 4 + 4];
                            for c in 0..4 {
                                max_diff = max_diff.max(px[c].abs_diff(expected[c]));
                            }
                            assert_eq!(px[3], 255);
                        }
                    }
                }
                assert!(
                    max_diff <= 1,
                    "P010 {matrix:?} {width}x{height} max diff {max_diff} > 1"
                );
            }
        }
    }

    #[test]
    fn p010_parallel_pool_matches_serial_with_even_chroma_stripe_splits() {
        let width = 512u32;
        let height = 514u32; // Not divisible by common thread counts, tests even-row split!
        let w = width as usize;
        let h = height as usize;
        let row_bytes = w * 2;
        let uv_h = h / 2;
        let mut y_plane = vec![0u8; row_bytes * h];
        let mut uv_plane = vec![0u8; row_bytes * uv_h];
        for row in 0..h {
            for x in 0..w {
                let y10 = ((row * 29 + x * 13) % 1024) as u16;
                let idx = row * row_bytes + x * 2;
                y_plane[idx..idx + 2].copy_from_slice(&(y10 << 6).to_ne_bytes());
            }
        }
        for cy in 0..uv_h {
            for x in (0..w).step_by(2) {
                let u10 = ((cy * 47 + x * 31) % 1024) as u16;
                let v10 = ((cy * 61 + x * 73) % 1024) as u16;
                let idx = cy * row_bytes + x * 2;
                uv_plane[idx..idx + 2].copy_from_slice(&(u10 << 6).to_ne_bytes());
                uv_plane[idx + 2..idx + 4].copy_from_slice(&(v10 << 6).to_ne_bytes());
            }
        }
        let planes = Nv12PlanesRef {
            width,
            height,
            y_plane: &y_plane,
            y_stride: row_bytes,
            uv_plane: &uv_plane,
            uv_stride: row_bytes,
            pixel_format: PixelFormat::P010,
            matrix: ColorMatrix::Bt709Video,
        };
        let layout = PlaneLayout {
            y_stride: row_bytes,
            uv_stride: row_bytes,
            y_row_bytes: row_bytes,
            uv_row_bytes: row_bytes,
            out_row_bytes: w * BGRA_BYTES,
        };
        let mut serial_out = vec![0u8; w * h * BGRA_BYTES];
        convert_p010_stripe::<false>(layout, &y_plane, &uv_plane, &mut serial_out);

        let before = {
            let pool = lock_pool_for_test();
            (pool.workers.len(), pool.dispatched_jobs)
        };
        let mut parallel_out = Vec::new();
        p010_to_bgra(planes, &mut parallel_out).expect("parallel P010");
        let after = {
            let pool = lock_pool_for_test();
            (pool.workers.len(), pool.dispatched_jobs)
        };

        assert_eq!(parallel_out, serial_out);
        assert_eq!(after.0, before.0, "pool worker count stays fixed");
        if before.0 > 0 {
            assert!(
                after.1 >= before.1 + before.0,
                "large P010 frame dispatches stripes to pooled workers"
            );
        }
    }

    #[test]
    fn p010_invalid_dimensions_strides_format_and_truncated_planes_error_without_modifying_out() {
        let good = solid_p010(4, 4, ColorMatrix::Bt709Full, (512, 512, 512));
        let planes = good.planes();
        let sentinel = vec![0xEEu8; 7];

        let reject = |bad: Nv12PlanesRef<'_>, why: &str| {
            let mut out = sentinel.clone();
            assert!(p010_to_bgra(bad, &mut out).is_err(), "{why} must fail");
            assert_eq!(out, sentinel, "{why} must leave out untouched");
        };

        reject(
            Nv12PlanesRef {
                pixel_format: PixelFormat::P422_10,
                ..planes
            },
            "P422_10 format mismatch",
        );
        reject(
            Nv12PlanesRef {
                pixel_format: PixelFormat::Nv12,
                ..planes
            },
            "NV12 format mismatch",
        );
        reject(Nv12PlanesRef { width: 0, ..planes }, "zero width");
        reject(
            Nv12PlanesRef {
                height: 0,
                ..planes
            },
            "zero height",
        );
        reject(Nv12PlanesRef { width: 3, ..planes }, "odd width");
        reject(
            Nv12PlanesRef {
                height: 3,
                ..planes
            },
            "odd height",
        );
        reject(
            Nv12PlanesRef {
                y_stride: 7,
                ..planes
            },
            "short Y stride",
        );
        reject(
            Nv12PlanesRef {
                uv_stride: 7,
                ..planes
            },
            "short UV stride",
        );
        reject(
            Nv12PlanesRef {
                y_stride: usize::MAX,
                ..planes
            },
            "overflowing Y stride",
        );
        reject(
            Nv12PlanesRef {
                y_plane: &planes.y_plane[..planes.y_plane.len() - 1],
                ..planes
            },
            "truncated Y plane",
        );
        reject(
            Nv12PlanesRef {
                uv_plane: &planes.uv_plane[..planes.uv_plane.len() - 1],
                ..planes
            },
            "truncated UV plane",
        );
        reject(
            Nv12PlanesRef {
                y_plane: &[],
                uv_plane: &[],
                ..planes
            },
            "empty planes",
        );
        let nv12 = Nv12Buffer::new(4, 4, ColorMatrix::Bt709Full);
        reject(
            Nv12PlanesRef {
                pixel_format: PixelFormat::P010,
                ..nv12.planes()
            },
            "NV12-sized planes labelled P010",
        );
    }

    #[test]
    fn p010_to_bgra_into_reuses_buffer_and_matches_p010_to_bgra_for_full_and_video() {
        let width = 320u32;
        let height = 240u32;
        let expected_len = (width as usize) * (height as usize) * BGRA_BYTES;

        let mut dst = Vec::new();
        let (first, _) = generate_test_card_with_format(width, height, 1, PixelFormat::P010);
        p010_to_bgra_into(first.planes(), &mut dst).expect("warm P010 full");
        let warm_ptr = dst.as_ptr() as usize;
        let warm_cap = dst.capacity();
        assert_eq!(dst.len(), expected_len);

        // Overwrite with a non-zero sentinel to confirm same-length reuse overwrites every byte.
        dst.fill(0x5A);

        for (frame_id, matrix) in [
            (2, ColorMatrix::Bt709Full),
            (3, ColorMatrix::Bt709Video),
            (4, ColorMatrix::Bt709Full),
            (5, ColorMatrix::Bt709Video),
        ] {
            let (card, _) =
                generate_test_card_with_format(width, height, frame_id, PixelFormat::P010);
            let planes = Nv12PlanesRef {
                matrix,
                ..card.planes()
            };
            let mut reference = Vec::new();
            p010_to_bgra(planes, &mut reference).expect("reference p010_to_bgra");

            p010_to_bgra_into(planes, &mut dst).expect("reused p010_to_bgra_into");
            assert_eq!(
                dst.as_ptr() as usize,
                warm_ptr,
                "frame {frame_id} ({matrix:?}) must reuse buffer pointer"
            );
            assert_eq!(
                dst.capacity(),
                warm_cap,
                "frame {frame_id} ({matrix:?}) must keep buffer capacity"
            );
            assert_eq!(
                dst, reference,
                "frame {frame_id} ({matrix:?}) must be bit-identical to p010_to_bgra"
            );
        }
    }

    #[test]
    fn p422_10_and_p444_8_to_bgra_into_reuse_dst_and_preserve_on_error() {
        let (width, height) = (320u32, 240u32);
        let expected_len = (width * height * 4) as usize;

        for format in [PixelFormat::P422_10, PixelFormat::P444_8] {
            let (first, _) = generate_test_card_with_format(width, height, 1, format);
            let out_len = match format {
                PixelFormat::P422_10 => p422_10_output_len(first.planes()).expect("p422 len"),
                PixelFormat::P444_8 => p444_8_output_len(first.planes()).expect("p444 len"),
                _ => unreachable!(),
            };
            assert_eq!(out_len, expected_len);

            let mut dst = Vec::with_capacity(out_len);
            match format {
                PixelFormat::P422_10 => {
                    p422_10_to_bgra_into(first.planes(), &mut dst).expect("warm p422");
                }
                PixelFormat::P444_8 => {
                    p444_8_to_bgra_into(first.planes(), &mut dst).expect("warm p444");
                }
                _ => unreachable!(),
            }
            let warm_ptr = dst.as_ptr() as usize;
            let warm_cap = dst.capacity();

            for (frame_id, matrix) in [(2, ColorMatrix::Bt709Full), (3, ColorMatrix::Bt709Video)] {
                let (card, _) = generate_test_card_with_format(width, height, frame_id, format);
                let planes = Nv12PlanesRef {
                    matrix,
                    ..card.planes()
                };
                let reference = match format {
                    PixelFormat::P422_10 => p422_10_to_bgra(planes).expect("ref p422"),
                    PixelFormat::P444_8 => p444_8_to_bgra(planes).expect("ref p444"),
                    _ => unreachable!(),
                };
                match format {
                    PixelFormat::P422_10 => {
                        p422_10_to_bgra_into(planes, &mut dst).expect("reuse p422");
                    }
                    PixelFormat::P444_8 => {
                        p444_8_to_bgra_into(planes, &mut dst).expect("reuse p444");
                    }
                    _ => unreachable!(),
                }
                assert_eq!(dst.as_ptr() as usize, warm_ptr, "{format:?} reused ptr");
                assert_eq!(dst.capacity(), warm_cap, "{format:?} reused cap");
                assert_eq!(dst, reference, "{format:?} matches reference");
            }

            // Validation error must leave `dst` untouched.
            let snapshot = dst.clone();
            let bad = Nv12PlanesRef {
                pixel_format: PixelFormat::Nv12,
                ..first.planes()
            };
            let res = match format {
                PixelFormat::P422_10 => p422_10_to_bgra_into(bad, &mut dst),
                PixelFormat::P444_8 => p444_8_to_bgra_into(bad, &mut dst),
                _ => unreachable!(),
            };
            assert!(res.is_err(), "{format:?} must reject NV12 planes");
            assert_eq!(dst, snapshot, "{format:?} error must leave dst intact");
        }
    }
}
