//! Keep one synthetic frame alive for diagnostic comparisons after both seats stop.
//! Never select a production colour range by comparing it to the test card.
use crate::metrics::Metrics;
use plugged_in_media::{
    ColorMatrix, FrameBacking, VideoFrame, generate_test_card, nv12_to_rgba_bt709_full,
};
use plugged_in_wgpu::HeadlessVideoRenderer;
use serde_json::json;

pub(super) struct Sample {
    frame: VideoFrame,
    rendered: Vec<u8>,
}

impl Sample {
    pub(super) fn timestamps_us(&self) -> (u64, u64) {
        (self.frame.capture_ts_us, self.frame.decode_done_us)
    }

    pub(super) fn capture(frame: &VideoFrame, rendered: Vec<u8>) -> Self {
        let backing = match &frame.backing {
            FrameBacking::CpuNv12(buf) => FrameBacking::CpuNv12(buf.clone()),
            FrameBacking::LinuxDmabuf(buf) => FrameBacking::LinuxDmabuf(buf.clone()),
        };
        Self {
            frame: VideoFrame { backing, ..*frame },
            rendered,
        }
    }

    pub(super) fn compare(
        mut self,
        renderer: &mut HeadlessVideoRenderer,
        first: Readback,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (w, h, id) = (self.frame.width, self.frame.height, self.frame.frame_id);
        let (nv12, reference) = generate_test_card(w, h, id);
        let cpu = nv12_to_rgba_bt709_full(nv12.planes());
        let declared = self.frame.matrix;
        let alternate = match declared {
            ColorMatrix::Bt709Full => ColorMatrix::Bt709Video,
            ColorMatrix::Bt709Video => ColorMatrix::Bt709Full,
        };
        self.frame.matrix = alternate;
        if let FrameBacking::CpuNv12(buf) = &mut self.frame.backing {
            buf.matrix = alternate;
        }
        renderer.render_frame(&self.frame)?;
        let other = renderer.readback_rgba()?;
        let source = VideoFrame {
            backing: FrameBacking::CpuNv12(nv12),
            matrix: ColorMatrix::Bt709Full,
            ..self.frame
        };
        renderer.render_frame(&source)?;
        let clean = renderer.readback_rgba()?;
        let first_score = first.measure();
        let metrics = |pixels: &[u8]| Metrics::measure(&reference, pixels, w, h, id);
        let scores = Scores {
            first: first_score,
            decoded: metrics(&self.rendered),
            alternate: metrics(&other),
        };
        let passed = scores.passes();
        let report = json!({
            "schema":"synthetic_colour.v1", "frame":id,
            "first_frame":first.id, "first_decoded_gpu":scores.first.json(),
            "source_nv12_cpu":metrics(&cpu).json(), "source_nv12_gpu":metrics(&clean).json(),
            "decoded_range":format!("{declared:?}"), "decoded_gpu":scores.decoded.json(),
            "alternate_range":format!("{alternate:?}"), "alternate_gpu":scores.alternate.json(),
            "quality_passed":passed
        });
        println!("{report}");
        if !passed {
            return Err("decoded GPU quality failed: require PSNR >= 38 dB, SSIM >= 0.97, matching barcode and max bar error <= 8 on both frames".into());
        }
        Ok(())
    }
}

// Save only the pixels so the decoder can reuse the first surface immediately.
pub(super) struct Readback {
    id: u32,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl Readback {
    pub(super) fn capture(frame: &VideoFrame, rgba: Vec<u8>) -> Self {
        Self {
            id: frame.frame_id,
            width: frame.width,
            height: frame.height,
            rgba,
        }
    }

    fn measure(&self) -> Metrics {
        let (_, reference) = generate_test_card(self.width, self.height, self.id);
        Metrics::measure(&reference, &self.rgba, self.width, self.height, self.id)
    }
}

struct Scores {
    first: Metrics,
    decoded: Metrics,
    alternate: Metrics,
}

impl Scores {
    fn passes(&self) -> bool {
        self.first.passes() && self.decoded.passes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternate_cannot_rescue_or_veto_live_readbacks() {
        let (_, card) = generate_test_card(640, 360, 42);
        let mut shifted = card.clone();
        for pixel in shifted.chunks_exact_mut(4) {
            for channel in &mut pixel[..3] {
                *channel = 16 + (u16::from(*channel) * 219 / 255) as u8;
            }
        }
        let good = Metrics::measure(&card, &card, 640, 360, 42);
        let bad = Metrics::measure(&card, &shifted, 640, 360, 42);
        assert_eq!(
            plugged_in_media::decode_barcode_rgba(&shifted, 640, 360),
            Some(42)
        );
        assert!(
            !Scores {
                first: good,
                decoded: bad,
                alternate: good
            }
            .passes()
        );
        assert!(
            !Scores {
                first: bad,
                decoded: good,
                alternate: good
            }
            .passes()
        );
        assert!(
            Scores {
                first: good,
                decoded: good,
                alternate: bad
            }
            .passes()
        );
    }
}
