//! Plugged-In Desktop — thin native Rune GPU video viewer & peer telemetry HUD.
//!
//! Run live receiver window:
//!   `cargo run --release -- --listen 0.0.0.0:24940`
//!
//! Render headless fixture scenes without network sockets:
//!   `cargo run -- --list-scenes`
//!   `cargo run -- --snap /tmp/plugged-in-viewer-live.png --scene viewer-live --theme dark`

#![forbid(unsafe_code)]

mod receiver;
mod state;
mod theme;
mod ui;

use std::net::SocketAddr;

use rune::{App, AppSpec, NativeSurface};

use crate::state::ViewerState;
use crate::theme::METRICS;

fn is_headless_cli() -> bool {
    std::env::args().skip(1).any(|arg| {
        matches!(
            arg.as_str(),
            "--snap"
                | "--list-scenes"
                | "--tree"
                | "--script"
                | "--check"
                | "--inspect"
                | "--dump"
                | "--help"
                | "-h"
        )
    })
}

fn parse_listen_addr() -> SocketAddr {
    let args: Vec<String> = std::env::args().skip(1).collect();
    for i in 0..args.len() {
        if args[i] == "--listen"
            && let Some(addr_str) = args.get(i + 1)
            && let Ok(addr) = addr_str.parse::<SocketAddr>()
        {
            return addr;
        }
    }
    SocketAddr::from(([0, 0, 0, 0], 24940))
}

fn main() {
    let mut spec = AppSpec::new(
        "Plugged-In",
        (METRICS.window_w, METRICS.window_h),
        ViewerState::default,
        ui::view,
    );
    spec.min_size = Some((760.0, 480.0));
    spec.fonts = rune_theme_opencode::FONTS;
    spec.families = rune_theme_opencode::FAMILIES;
    spec.scenes = &[
        ("viewer-live", |s| *s = ViewerState::scene_viewer_live()),
        ("viewer-idle", |s| *s = ViewerState::scene_viewer_idle()),
        ("viewer-degraded", |s| *s = ViewerState::scene_viewer_degraded()),
        ("connect", |s| *s = ViewerState::scene_connect()),
    ];

    if is_headless_cli() {
        rune::run(spec);
        return;
    }

    let listen_addr = parse_listen_addr();
    let app = App::new(spec);
    let handle = app.handle();
    let surface = NativeSurface::new();
    receiver::spawn_receiver(listen_addr, surface.clone(), handle);

    app.init(move || ViewerState::live(surface, listen_addr.to_string()))
        .run();
}
