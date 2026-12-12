//! Keep one synthetic frame alive for diagnostic comparisons after both seats stop.
//! Never select a production colour range by comparing it to the test card.
use plugged_in_media::{
    ColorMatrix, FrameBacking, VideoFrame, generate_test_card, nv12_to_rgba_bt709_full,
    verify_rendered_rgba,
};
use plugged_in_wgpu::HeadlessVideoRenderer;
use serde_json::json;

pub(super) struct Sample {
    frame: VideoFrame,
    rendered: Vec<u8>,
}

impl Sample {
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
        let metrics = |pixels: &[u8]| {
            let score = verify_rendered_rgba(&reference, pixels, w, h, id);
            json!({"psnr_db":score.psnr_db, "barcode":score.barcode_ok, "max_bar_error":score.max_colorbar_err})
        };
        let report = json!({
            "schema":"synthetic_colour.v1", "frame":id,
            "source_nv12_cpu":metrics(&cpu), "source_nv12_gpu":metrics(&clean),
            "decoded_range":format!("{declared:?}"), "decoded_gpu":metrics(&self.rendered),
            "alternate_range":format!("{alternate:?}"), "alternate_gpu":metrics(&other)
        });
        println!("{report}");
        Ok(())
    }
}
