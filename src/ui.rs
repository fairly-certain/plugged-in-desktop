//! Thin Rune UI for `plugged-in-desktop` mounting `NativeSurface` + minimal telemetry HUD.

use rune::{ColorScheme, Cx, El, KeyEvent, SurfaceFit, Tx, col, el, row, text};

use crate::state::{ConnectionStatus, ViewerState};
use crate::theme::{METRICS, Paint};

fn is_dark(state: &ViewerState, cx: &Cx<ViewerState>) -> bool {
    match state.appearance {
        ColorScheme::Dark => true,
        ColorScheme::Light => false,
        ColorScheme::System => cx.system_dark(),
    }
}

pub(crate) fn handle_shortcut(state: &mut ViewerState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if ev.is_command('i') {
        state.show_hud = !state.show_hud;
        return true;
    }
    if ev.is_command('t') {
        state.appearance = match state.appearance {
            ColorScheme::Dark => ColorScheme::Light,
            _ => ColorScheme::Dark,
        };
        return true;
    }
    false
}

fn badge(label: &str, fg: rune::Color, bg: rune::Color, p: Paint) -> El {
    el().fill(bg)
        .radius(4.0)
        .padding(4.0)
        .child(text(label).font(p.mono_metric()).color(fg))
}

fn hud_bar(state: &ViewerState, p: Paint) -> El {
    let t = &state.telemetry;
    let status_colors = match state.status {
        ConnectionStatus::Live => p.success(),
        ConnectionStatus::IdleSkipping => p.info(),
        ConnectionStatus::Degraded => p.warning(),
        ConnectionStatus::Waiting => p.info(),
    };
    let zc_label = if t.zero_copy {
        "ZERO-COPY GPU"
    } else {
        "GPU UPLOAD"
    };
    let zc_colors = if t.zero_copy { p.success() } else { p.warning() };

    let metrics_line = format!(
        "{}x{} @ {:.0} fps  |  {:.2} Mbps  |  dec {:.2} ms  |  gpu {:.2} ms  |  frames {}  |  FEC {}",
        t.width,
        t.height,
        t.fps,
        t.bitrate_mbps,
        t.decode_ms,
        t.gpu_ms,
        t.frames_rendered,
        t.fec_recovered,
    );

    row()
        .key("hud-bar")
        .w_full()
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_md)
        .child(
            col()
                .grow(1.0)
                .gap(METRICS.gap_xs)
                .child(
                    row()
                        .items_center()
                        .gap(METRICS.gap_sm)
                        .child(text("Plugged-In Viewer").font(p.title()).color(p.text()))
                        .child(badge(state.status.label(), status_colors.fg, status_colors.bg, p))
                        .child(badge(zc_label, zc_colors.fg, zc_colors.bg, p)),
                )
                .child(
                    text(format!(
                        "{}  •  {}  •  {}",
                        t.peer_label, t.transport_label, t.gpu_label
                    ))
                    .font(p.mono_metric())
                    .color(p.muted()),
                ),
        )
        .child(
            col()
                .gap(METRICS.gap_xs)
                .child(text(&t.codec_label).font(p.mono_metric()).color(p.text()))
                .child(text(metrics_line).font(p.mono_metric()).color(p.muted())),
        )
}

fn viewport(state: &ViewerState, p: Paint) -> El {
    if state.status == ConnectionStatus::Waiting {
        return col()
            .key("viewer-waiting")
            .w_full()
            .grow(1.0)
            .fill(p.bg_subtle())
            .border(1.0, p.border())
            .radius(METRICS.radius)
            .padding(METRICS.pad_outer)
            .gap(METRICS.gap_sm)
            .child(
                text("Ready for remote display stream")
                    .font(p.title())
                    .color(p.text()),
            )
            .child(
                text(format!(
                    "Start a sender with: plugged-in-bench video-send <this-ip>:{} --fps 60 --frames 600",
                    state.listen_addr.split(':').next_back().unwrap_or("24940")
                ))
                .font(p.mono_metric())
                .color(p.muted()),
            )
            .child(
                text("Zero-copy IOSurface (macOS) & Vulkan DMA-BUF + Nv12Renderer (Linux) armed.")
                    .font(p.mono_metric())
                    .color(p.muted()),
            );
    }

    el().key("viewer-surface-frame")
        .w_full()
        .grow(1.0)
        .fill(p.bg_subtle())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .child(
            el().key("native-video-surface")
                .w_full()
                .h_full()
                .native_surface(&state.surface, SurfaceFit::Fit),
        )
}

pub(crate) fn view(state: &ViewerState, cx: &mut Cx<ViewerState>) -> El {
    let p = Paint::new(is_dark(state, cx));

    let mut root = col()
        .key("plugged-in-viewer-root")
        .w_full()
        .h_full()
        .fill(p.bg_shell())
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_sm)
        .on_key_preview(handle_shortcut);

    if state.show_hud {
        root = root.child(hud_bar(state, p));
    }
    root = root.child(viewport(state, p));

    rune_kit::root(root, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn viewer_scenes_render_cleanly_in_rune_runtime() {
        let mut rt = Runtime::new(
            ViewerState::scene_viewer_live(),
            view,
            (1280.0, 780.0),
            Env::default(),
        );
        let _ = rt.frame(0.0);
        assert!(rt.find("hud-bar").is_some());
        assert!(rt.find("native-video-surface").is_some());

        let mut rt_wait = Runtime::new(
            ViewerState::scene_connect(),
            view,
            (1280.0, 780.0),
            Env::default(),
        );
        let _ = rt_wait.frame(0.0);
        assert!(rt_wait.find("viewer-waiting").is_some());
    }
}
