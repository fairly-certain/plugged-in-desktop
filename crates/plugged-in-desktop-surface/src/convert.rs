//! CPU colour conversion for frames that have no GPU renderer available.
//!
//! [`p422_10_to_bgra`] converts 10-bit 4:2:2 biplanar `P422_10` (`'xf22'` / `P210`, 10 bits in
//! the MSBs of each native-endian `u16`) into packed BGRA8 for `NativeSurface::push_bytes`. It
//! mirrors `plugged_in_media::nv12_to_rgba_bt709`, validates every dimension, stride and plane
//! length up front, and never indexes outside the planes.

use plugged_in_media::{ColorMatrix, Nv12PlanesRef, PixelFormat};

/// Bytes per `P422_10` sample (`u16`).
const SAMPLE_BYTES: usize = 2;
/// Bytes per output BGRA8 pixel.
const BGRA_BYTES: usize = 4;

#[inline]
fn unit_to_u8(value: f32) -> u8 {
    // The clamp keeps the rounded value inside 0..=255, so the cast cannot truncate.
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Normalised BT.709 luma in `0.0..=1.0` from one MSB-aligned 10-bit sample.
#[inline]
fn luma(sample: u16, matrix: ColorMatrix) -> f32 {
    match matrix {
        ColorMatrix::Bt709Full => f32::from(sample) / 65535.0,
        ColorMatrix::Bt709Video => (f32::from(sample >> 6) - 64.0).clamp(0.0, 876.0) / 876.0,
    }
}

/// Normalised BT.709 chroma centred on `0.0` from one MSB-aligned 10-bit sample.
#[inline]
fn chroma(sample: u16, matrix: ColorMatrix) -> f32 {
    match matrix {
        ColorMatrix::Bt709Full => f32::from(sample) / 65535.0 - 0.5,
        ColorMatrix::Bt709Video => (f32::from(sample >> 6) - 512.0) / 896.0,
    }
}

/// Smallest plane length holding `rows` rows of `row_bytes` at `stride`.
fn required_plane_len(rows: usize, stride: usize, row_bytes: usize) -> Option<usize> {
    rows.checked_sub(1)?
        .checked_mul(stride)?
        .checked_add(row_bytes)
}

/// Convert `P422_10` planes to tightly packed BGRA8 (`width * height * 4` bytes, alpha 255)
/// using the BT.709 full-range or video-range matrix in `planes.matrix`.
///
/// Returns an error, without panicking, for a non-`P422_10` format, a zero dimension, an odd
/// width (4:2:2 chroma pairs need an even width), strides shorter than one row, or planes shorter
/// than the dimensions need. An odd height is valid because 4:2:2 has one chroma row per luma
/// row.
pub(crate) fn p422_10_to_bgra(planes: Nv12PlanesRef<'_>) -> Result<Vec<u8>, String> {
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

    let matrix = planes.matrix;
    let mut out = vec![0u8; out_len];
    // Strides are at least `row_bytes >= 4`, so `chunks` never gets a zero size. The length
    // checks above guarantee each of the first `height` chunks holds at least `row_bytes`.
    let rows = planes
        .y_plane
        .chunks(planes.y_stride)
        .zip(planes.uv_plane.chunks(planes.uv_stride))
        .zip(out.chunks_exact_mut(out_row_bytes));
    for ((y_row, uv_row), out_row) in rows {
        let (Some(y_row), Some(uv_row)) = (y_row.get(..row_bytes), uv_row.get(..row_bytes)) else {
            return Err("P422_10 plane row is shorter than validated".to_owned());
        };
        // One step is two horizontally adjacent pixels sharing one CbCr pair.
        let pairs = y_row
            .as_chunks::<{ 2 * SAMPLE_BYTES }>()
            .0
            .iter()
            .zip(uv_row.as_chunks::<{ 2 * SAMPLE_BYTES }>().0.iter())
            .zip(out_row.as_chunks_mut::<{ 2 * BGRA_BYTES }>().0.iter_mut());
        for ((&[y0a, y0b, y1a, y1b], &[ua, ub, va, vb]), out_pair) in pairs {
            let u = chroma(u16::from_ne_bytes([ua, ub]), matrix);
            let v = chroma(u16::from_ne_bytes([va, vb]), matrix);
            let red = 1.5748 * v;
            let green = -0.1873 * u - 0.4681 * v;
            let blue = 1.8556 * u;
            let lumas = [
                luma(u16::from_ne_bytes([y0a, y0b]), matrix),
                luma(u16::from_ne_bytes([y1a, y1b]), matrix),
            ];
            for (y, pixel) in lumas
                .into_iter()
                .zip(out_pair.as_chunks_mut::<BGRA_BYTES>().0.iter_mut())
            {
                *pixel = [
                    unit_to_u8(y + blue),
                    unit_to_u8(y + green),
                    unit_to_u8(y + red),
                    255,
                ];
            }
        }
    }
    Ok(out)
}

/// Normalised BT.709 luma in `0.0..=1.0` from one 8-bit sample.
#[inline]
fn luma8(sample: u8, matrix: ColorMatrix) -> f32 {
    match matrix {
        ColorMatrix::Bt709Full => f32::from(sample) / 255.0,
        ColorMatrix::Bt709Video => (f32::from(sample) - 16.0).clamp(0.0, 219.0) / 219.0,
    }
}

/// Normalised BT.709 chroma centred on `0.0` from one 8-bit sample.
#[inline]
fn chroma8(sample: u8, matrix: ColorMatrix) -> f32 {
    match matrix {
        ColorMatrix::Bt709Full => f32::from(sample) / 255.0 - 0.5,
        ColorMatrix::Bt709Video => (f32::from(sample) - 128.0) / 224.0,
    }
}

/// Convert 8-bit 4:4:4 biplanar `P444_8` (`'444f'`) planes to tightly packed BGRA8
/// (`width * height * 4` bytes, alpha 255) using the BT.709 matrix in `planes.matrix`.
pub(crate) fn p444_8_to_bgra(planes: Nv12PlanesRef<'_>) -> Result<Vec<u8>, String> {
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

    let matrix = planes.matrix;
    let mut out = vec![0u8; out_len];
    let rows = planes
        .y_plane
        .chunks(planes.y_stride)
        .zip(planes.uv_plane.chunks(planes.uv_stride))
        .zip(out.chunks_exact_mut(out_row_bytes));
    for ((y_row, uv_row), out_row) in rows {
        let (Some(y_row), Some(uv_row)) = (y_row.get(..y_row_bytes), uv_row.get(..uv_row_bytes))
        else {
            return Err("P444_8 plane row is shorter than validated".to_owned());
        };
        let pixels = y_row
            .iter()
            .zip(uv_row.as_chunks::<2>().0.iter())
            .zip(out_row.as_chunks_mut::<BGRA_BYTES>().0.iter_mut());
        for ((&y_sample, &[u_sample, v_sample]), pixel) in pixels {
            let y = luma8(y_sample, matrix);
            let u = chroma8(u_sample, matrix);
            let v = chroma8(v_sample, matrix);
            *pixel = [
                unit_to_u8(y + 1.8556 * u),
                unit_to_u8(y - 0.1873 * u - 0.4681 * v),
                unit_to_u8(y + 1.5748 * v),
                255,
            ];
        }
    }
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
}
