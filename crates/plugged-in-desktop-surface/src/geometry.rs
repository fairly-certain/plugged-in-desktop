//! Pure letterbox geometry mapping for `SurfaceFit::Fit` video viewports and hardware cursor
//! overlays (`MouseAbs` `0..=65535` normalization).

/// Axis-aligned rectangle in logical element-local coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FitRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Computes the exact letterboxed content rectangle for `SurfaceFit::Fit` inside a container
/// of size `(container_w, container_h)` showing a stream of `(stream_w, stream_h)`.
#[must_use]
pub fn fit_rect(container_w: f32, container_h: f32, stream_w: u32, stream_h: u32) -> FitRect {
    if !container_w.is_finite()
        || !container_h.is_finite()
        || container_w <= 0.0
        || container_h <= 0.0
        || stream_w == 0
        || stream_h == 0
    {
        return FitRect::default();
    }
    let sw = stream_w as f32;
    let sh = stream_h as f32;
    let scale = (container_w / sw).min(container_h / sh);
    let w = sw * scale;
    let h = sh * scale;
    let x = (container_w - w) * 0.5;
    let y = (container_h - h) * 0.5;
    FitRect { x, y, w, h }
}

/// Maps an element-local pointer coordinate `(local_x, local_y)` through the `SurfaceFit::Fit`
/// letterbox into normalized `[0.0, 1.0]` stream coordinates and `MouseAbs` `0..=65535` integers.
///
/// Returns `None` for non-finite coordinates, degenerate stream/container dimensions, or pointers
/// falling inside the letterbox/pillarbox bars outside the fitted video surface.
#[must_use]
pub fn local_to_stream_norm(
    local_x: f32,
    local_y: f32,
    container_w: f32,
    container_h: f32,
    stream_w: u32,
    stream_h: u32,
) -> Option<(f32, f32, u16, u16)> {
    if !local_x.is_finite() || !local_y.is_finite() {
        return None;
    }
    let r = fit_rect(container_w, container_h, stream_w, stream_h);
    if r.w <= 1.0 || r.h <= 1.0 {
        return None;
    }
    if local_x < r.x || local_x > r.x + r.w || local_y < r.y || local_y > r.y + r.h {
        return None;
    }
    let nx = ((local_x - r.x) / r.w).clamp(0.0, 1.0);
    let ny = ((local_y - r.y) / r.h).clamp(0.0, 1.0);
    let ax = (nx * 65535.0).round() as u16;
    let ay = (ny * 65535.0).round() as u16;
    Some((nx, ny, ax, ay))
}

/// Maps normalized `[0.0, 1.0]` cursor coordinates back into element-local pixels inside `FitRect`.
#[cfg(test)]
#[must_use]
fn norm_to_local(
    norm_x: f32,
    norm_y: f32,
    container_w: f32,
    container_h: f32,
    stream_w: u32,
    stream_h: u32,
) -> (f32, f32) {
    let r = fit_rect(container_w, container_h, stream_w, stream_h);
    let nx = if norm_x.is_finite() {
        norm_x.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let ny = if norm_y.is_finite() {
        norm_y.clamp(0.0, 1.0)
    } else {
        0.5
    };
    (r.x + nx * r.w, r.y + ny * r.h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_rect_pillarboxes_and_letterboxes_accurately() {
        // Wide container (2000x1000) showing 16:9 (1920x1080) -> pillarboxed.
        let r = fit_rect(2000.0, 1000.0, 1920, 1080);
        assert!((r.h - 1000.0).abs() < 0.01);
        assert!((r.w - 1777.78).abs() < 0.1);
        assert!((r.x - 111.11).abs() < 0.1);
        assert!((r.y - 0.0).abs() < 0.01);

        // Center of container maps to exact center (0.5, 0.5) / (~32768, ~32768).
        let (nx, ny, ax, ay) =
            local_to_stream_norm(1000.0, 500.0, 2000.0, 1000.0, 1920, 1080).expect("valid norm");
        assert!((nx - 0.5).abs() < 0.001);
        assert!((ny - 0.5).abs() < 0.001);
        assert!(ax.abs_diff(32768) <= 1);
        assert!(ay.abs_diff(32768) <= 1);

        // Inverse maps back to exact center.
        let (lx, ly) = norm_to_local(0.5, 0.5, 2000.0, 1000.0, 1920, 1080);
        assert!((lx - 1000.0).abs() < 0.1);
        assert!((ly - 500.0).abs() < 0.1);
    }

    #[test]
    fn a_resize_moves_input_with_the_fitted_video() {
        let (width, height) = (1920, 1080);
        let before = local_to_stream_norm(1000.0, 100.0, 2000.0, 1000.0, width, height);
        // At the same height, the narrow viewport has a top letterbox bar.
        let after = local_to_stream_norm(300.0, 100.0, 600.0, 1000.0, width, height);
        assert!(before.is_some());
        assert_eq!(after, None);

        let centre = local_to_stream_norm(300.0, 500.0, 600.0, 1000.0, width, height)
            .expect("centre remains within the video");
        assert!((centre.0 - 0.5).abs() < 0.001);
        assert!((centre.1 - 0.5).abs() < 0.001);
    }

    #[test]
    fn local_to_stream_norm_rejects_nan_letterbox_and_degenerate_dims() {
        assert_eq!(
            local_to_stream_norm(f32::NAN, 500.0, 2000.0, 1000.0, 1920, 1080),
            None
        );
        assert_eq!(
            local_to_stream_norm(10.0, 500.0, 2000.0, 1000.0, 1920, 1080),
            None
        );
        assert_eq!(
            local_to_stream_norm(500.0, 500.0, 2000.0, 1000.0, 0, 1080),
            None
        );
        assert_eq!(local_to_stream_norm(0.5, 0.5, 1.0, 1.0, 1920, 1080), None);
        assert_eq!(
            local_to_stream_norm(-10.0, -10.0, 2000.0, 1000.0, 1920, 1080),
            None
        );
    }
}
