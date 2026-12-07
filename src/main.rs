//! Plugged-In Desktop — native Rune GPU video viewer, multi-monitor topology canvas,
//! pure `seat.sock` client for single-owner `plugged-in-agent`, and live display streamer.
//!
//! Run live receiver window:
//!   `cargo run --release -- --listen 0.0.0.0:24940`
//!
//! Run live host+viewer (bidirectional or loopback synthetic):
//!   `cargo run --release -- --listen 0.0.0.0:24940 --host 192.168.0.65:24940 --source display`
//!
//! Render headless fixture scenes without network sockets:
//!   `cargo run -- --list-scenes`
//!   `cargo run -- --snap /tmp/plugged-in-topology.png --scene topology --theme dark`

#![forbid(unsafe_code)]

mod geometry;
mod keymap;
mod receiver;
mod state;
mod theme;
mod ui;

use std::net::SocketAddr;

use plugged_in_session::SessionConfig;
use rune::{App, AppSpec, NativeSurface};

use crate::state::{HostSourceMode, ViewerState};
use crate::theme::METRICS;

fn is_headless_cli() -> bool {
    std::env::args().skip(1).any(|arg| {
        matches!(
            arg.as_str(),
            "--snap" | "--list-scenes" | "--tree" | "--script" | "--help" | "-h"
        )
    })
}

fn parse_cli() -> SessionConfig {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut listen_addr = SocketAddr::from(([0, 0, 0, 0], 24940));
    let mut host_target = None;
    let mut host_source = HostSourceMode::Display;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                let Some(addr_str) = args.get(i + 1).filter(|s| !s.starts_with("--")) else {
                    eprintln!("Error: --listen requires an <ip:port> argument");
                    std::process::exit(2);
                };
                match addr_str.parse::<SocketAddr>() {
                    Ok(addr) if addr.port() < u16::MAX => listen_addr = addr,
                    Ok(_) => {
                        eprintln!("Error: --listen port must be < 65535 (media uses port + 1)");
                        std::process::exit(2);
                    }
                    Err(e) => {
                        eprintln!("Error: invalid --listen address {addr_str:?}: {e}");
                        std::process::exit(2);
                    }
                }
                i += 2;
            }
            "--host" => {
                let Some(addr_str) = args.get(i + 1).filter(|s| !s.starts_with("--")) else {
                    eprintln!("Error: --host requires a <peer_ip:port> argument");
                    std::process::exit(2);
                };
                match addr_str.parse::<SocketAddr>() {
                    Ok(addr) if addr.port() < u16::MAX => host_target = Some(addr),
                    Ok(_) => {
                        eprintln!("Error: --host port must be < 65535 (media uses port + 1)");
                        std::process::exit(2);
                    }
                    Err(e) => {
                        eprintln!("Error: invalid --host address {addr_str:?}: {e}");
                        std::process::exit(2);
                    }
                }
                i += 2;
            }
            "--source" => {
                let Some(src) = args.get(i + 1).filter(|s| !s.starts_with("--")) else {
                    eprintln!("Error: --source requires display|virtual|synthetic");
                    std::process::exit(2);
                };
                match src.as_str() {
                    "display" | "monitor" => host_source = HostSourceMode::Display,
                    "virtual" | "sidecar" => host_source = HostSourceMode::Virtual,
                    "synthetic" | "test" => host_source = HostSourceMode::Synthetic,
                    other => {
                        eprintln!(
                            "Error: unknown --source {other:?} (expected display|virtual|synthetic)"
                        );
                        std::process::exit(2);
                    }
                }
                i += 2;
            }
            other => {
                eprintln!("Error: unknown flag {other:?}");
                eprintln!(
                    "Usage: plugged-in-desktop [--listen <ip:port>] [--host <ip:port>] [--source display|virtual|synthetic]"
                );
                std::process::exit(2);
            }
        }
    }

    SessionConfig {
        listen_addr,
        initial_host_target: host_target,
        initial_host_source: host_source,
        use_noop_injector: false,
    }
}

fn main() {
    let mut spec = AppSpec::new(
        "Plugged-In",
        (METRICS.window_w, METRICS.window_h),
        ViewerState::default,
        ui::view,
    );
    spec.min_size = Some((840.0, 520.0));
    spec.on_key = Some(ui::handle_shortcut);
    spec.fonts = rune_theme_opencode::FONTS;
    spec.families = rune_theme_opencode::FAMILIES;
    spec.scenes = &[
        ("viewer-live", |s| *s = ViewerState::scene_viewer_live()),
        ("viewer-idle", |s| *s = ViewerState::scene_viewer_idle()),
        ("viewer-degraded", |s| *s = ViewerState::scene_viewer_degraded()),
        ("topology", |s| *s = ViewerState::scene_topology()),
        ("peers", |s| *s = ViewerState::scene_peers()),
        ("onboarding", |s| *s = ViewerState::scene_onboarding()),
        ("connect", |s| *s = ViewerState::scene_connect()),
    ];

    if is_headless_cli() {
        rune::run(spec);
        return;
    }

    let cfg = parse_cli();
    let app = App::new(spec);
    let handle = app.handle();
    let surface = NativeSurface::new();
    let listen_label = cfg.listen_addr.to_string();
    let host_label = cfg.initial_host_target.map(|a| a.to_string());
    let host_source = cfg.initial_host_source;
    let session = receiver::spawn_session(cfg, surface.clone(), handle);

    app.init(move || ViewerState::live(surface, listen_label, host_label, host_source, session))
        .run();
}
