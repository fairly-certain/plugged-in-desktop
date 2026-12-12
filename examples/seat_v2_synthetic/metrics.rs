//! Match the binary-only plugged-in-bench::oracles::compare_golden_pair.
use plugged_in_media::verify_rendered_rgba;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug)]
pub(super) struct Metrics {
    psnr_db: f64,
    ssim: f64,
    barcode: bool,
    max_bar_error: u8,
}

impl Metrics {
    pub(super) fn measure(reference: &[u8], pixels: &[u8], w: u32, h: u32, id: u32) -> Self {
        let score = verify_rendered_rgba(reference, pixels, w, h, id);
        Self {
            // The media oracle uses a different sentinel for zero MSE.
            psnr_db: if score.mae_rgb == 0.0 {
                99.99
            } else {
                score.psnr_db.min(99.99)
            },
            ssim: luma_ssim(reference, pixels, w as usize, h as usize),
            barcode: score.barcode_ok,
            max_bar_error: score.max_colorbar_err,
        }
    }

    pub(super) fn passes(self) -> bool {
        self.psnr_db >= 38.0 && self.ssim >= 0.97 && self.barcode && self.max_bar_error <= 8
    }

    pub(super) fn json(self) -> Value {
        json!({"psnr_db":self.psnr_db, "ssim":self.ssim, "barcode":self.barcode, "max_bar_error":self.max_bar_error})
    }
}

fn luma(pixel: &[u8]) -> f64 {
    0.2126 * f64::from(pixel[0]) + 0.7152 * f64::from(pixel[1]) + 0.0722 * f64::from(pixel[2])
}

fn luma_ssim(reference: &[u8], pixels: &[u8], width: usize, height: usize) -> f64 {
    const C1: f64 = (0.01 * 255.0) * (0.01 * 255.0);
    const C2: f64 = (0.03 * 255.0) * (0.03 * 255.0);
    let mut total = 0.0;
    // Ignore partial blocks. Keep only one block of luma in memory.
    for by in 0..height / 8 {
        for bx in 0..width / 8 {
            let mut pairs = [(0.0, 0.0); 64];
            let (mut sx, mut sy) = (0.0, 0.0);
            for (i, pair) in pairs.iter_mut().enumerate() {
                let offset = ((by * 8 + i / 8) * width + bx * 8 + i % 8) * 4;
                *pair = (luma(&reference[offset..]), luma(&pixels[offset..]));
                sx += pair.0;
                sy += pair.1;
            }
            let (mx, my) = (sx / 64.0, sy / 64.0);
            let (mut vx, mut vy, mut cov) = (0.0, 0.0, 0.0);
            for (x, y) in pairs {
                let (dx, dy) = (x - mx, y - my);
                vx += dx * dx;
                vy += dy * dy;
                cov += dx * dy;
            }
            let numerator = (2.0 * mx * my + C1) * (2.0 * (cov / 63.0) + C2);
            let denominator = (mx * mx + my * my + C1) * (vx / 63.0 + vy / 63.0 + C2);
            total += (numerator / denominator).clamp(-1.0, 1.0);
        }
    }
    total / ((width / 8) * (height / 8)).max(1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_limit_is_required_and_inclusive() {
        let limit = Metrics {
            psnr_db: 38.0,
            ssim: 0.97,
            barcode: true,
            max_bar_error: 8,
        };
        assert!(limit.passes());
        assert!(
            !Metrics {
                psnr_db: 37.999,
                ..limit
            }
            .passes()
        );
        assert!(
            !Metrics {
                ssim: 0.96999,
                ..limit
            }
            .passes()
        );
        assert!(
            !Metrics {
                barcode: false,
                ..limit
            }
            .passes()
        );
        assert!(
            !Metrics {
                max_bar_error: 9,
                ..limit
            }
            .passes()
        );
    }

    #[test]
    fn ssim_averages_complete_blocks_with_sample_variance() {
        let reference = vec![0; 17 * 9 * 4];
        let mut pixels = vec![255; reference.len()];
        for y in 0..8 {
            for x in 0..16 {
                let offset = (y * 17 + x) * 4;
                pixels[offset..offset + 3].copy_from_slice(&[
                    if x < 8 && y < 4 { 100 } else { 0 },
                    0,
                    0,
                ]);
            }
        }
        // Half red against black in block one, identical black in block two.
        let mean = 0.2126 * 50.0;
        let variance = 64.0 * mean * mean / 63.0;
        let first = 6.5025 * 58.5225 / ((mean * mean + 6.5025) * (variance + 58.5225));
        assert!((luma_ssim(&reference, &pixels, 17, 9) - (first + 1.0) / 2.0).abs() < 1e-12);
    }
}
