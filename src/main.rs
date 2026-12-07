//! Plugged-In Desktop — native Rune GPU video viewer, multi-monitor topology canvas,
//! pure `seat.sock` client for single-owner `plugged-in-agent`, and live display streamer.
//!
//! Run live receiver window:
//!   `cargo run --release -- --listen 0.0.0.0:24940`
//!
//! Run live host+viewer (bidirectional or loopback synthetic):
//!   `cargo run --release -- --listen 0.0.0.0:24940 --host 192.168.0.65:24940 --source display`
//!
//! Run automated agentic harness benchmark:
//!   `cargo run --release -- --listen 0.0.0.0:24940 --trace-out /tmp/viewer.trace.jsonl \
//!     --flight-out /tmp/viewer.flight.jsonl --bench-duration 15 \
//!     --drive-input rapid_mouse_sweep --noop-injector`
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

use std::f64::consts::TAU;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use plugged_in_protocol::{InputEvent, InputKind, ScrollPhase};
use plugged_in_session::SessionConfig;
use rune::{App, AppHandle, AppSpec, NativeSurface};

use crate::state::{HostSourceMode, SessionCommand, SessionHandle, ViewerState};
use crate::theme::METRICS;

/// Deterministic synthetic input workload driven over `ScreenShareHandle` during `--bench-duration`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriveWorkload {
    RapidMouseSweep,
    BurstScrollAndType,
}

impl DriveWorkload {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "rapid_mouse_sweep" | "mouse_sweep" => Ok(Self::RapidMouseSweep),
            "burst_scroll_and_type" | "scroll_and_type" => Ok(Self::BurstScrollAndType),
            other => Err(format!(
                "unknown --drive-input workload {other:?} (expected rapid_mouse_sweep|burst_scroll_and_type)"
            )),
        }
    }
}

#[derive(Debug)]
struct CliConfig {
    session: SessionConfig,
    flight_out: Option<PathBuf>,
    bench_duration: Option<Duration>,
    drive_input: Option<DriveWorkload>,
}

const USAGE: &str = "Usage: plugged-in-desktop \
[--listen <ip:port>] [--host <ip:port>] [--source display|virtual|synthetic] \
[--trace-out <path.jsonl>] [--flight-out <path.jsonl>] \
[--bench-duration <secs>] [--drive-input rapid_mouse_sweep|burst_scroll_and_type] \
[--noop-injector]";

fn is_headless_cli() -> bool {
    std::env::args().skip(1).any(|arg| {
        matches!(
            arg.as_str(),
            "--snap" | "--list-scenes" | "--tree" | "--script" | "--help" | "-h"
        )
    })
}

fn next_flag_value<'a>(args: &'a [String], i: usize, flag: &str) -> Result<&'a str, String> {
    args.get(i + 1)
        .filter(|s| !s.starts_with("--"))
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_cli_from(args: &[String]) -> Result<CliConfig, String> {
    let mut listen_addr = SocketAddr::from(([0, 0, 0, 0], 24940));
    let mut host_target = None;
    let mut host_source = HostSourceMode::Display;
    let mut trace_out: Option<PathBuf> = None;
    let mut flight_out: Option<PathBuf> = None;
    let mut bench_duration: Option<Duration> = None;
    let mut drive_input: Option<DriveWorkload> = None;
    let mut use_noop_injector = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                let addr_str = next_flag_value(args, i, "--listen")?;
                match addr_str.parse::<SocketAddr>() {
                    Ok(addr) if addr.port() < u16::MAX => listen_addr = addr,
                    Ok(_) => {
                        return Err("--listen port must be < 65535 (media uses port + 1)".into());
                    }
                    Err(e) => {
                        return Err(format!("invalid --listen address {addr_str:?}: {e}"));
                    }
                }
                i += 2;
            }
            "--host" => {
                let addr_str = next_flag_value(args, i, "--host")?;
                match addr_str.parse::<SocketAddr>() {
                    Ok(addr) if addr.port() < u16::MAX => host_target = Some(addr),
                    Ok(_) => {
                        return Err("--host port must be < 65535 (media uses port + 1)".into());
                    }
                    Err(e) => {
                        return Err(format!("invalid --host address {addr_str:?}: {e}"));
                    }
                }
                i += 2;
            }
            "--source" => {
                let src = next_flag_value(args, i, "--source")?;
                match src {
                    "display" | "monitor" => host_source = HostSourceMode::Display,
                    "virtual" | "sidecar" => host_source = HostSourceMode::Virtual,
                    "synthetic" | "test" => host_source = HostSourceMode::Synthetic,
                    other => {
                        return Err(format!(
                            "unknown --source {other:?} (expected display|virtual|synthetic)"
                        ));
                    }
                }
                i += 2;
            }
            "--trace-out" => {
                let path = next_flag_value(args, i, "--trace-out")?;
                trace_out = Some(PathBuf::from(path));
                i += 2;
            }
            "--flight-out" => {
                let path = next_flag_value(args, i, "--flight-out")?;
                flight_out = Some(PathBuf::from(path));
                i += 2;
            }
            "--bench-duration" => {
                let raw = next_flag_value(args, i, "--bench-duration")?;
                let secs: f64 = raw
                    .parse()
                    .map_err(|e| format!("invalid --bench-duration {raw:?}: {e}"))?;
                if !secs.is_finite() || secs <= 0.0 {
                    return Err("--bench-duration must be a positive number of seconds".into());
                }
                bench_duration = Some(Duration::from_secs_f64(secs));
                i += 2;
            }
            "--drive-input" => {
                let raw = next_flag_value(args, i, "--drive-input")?;
                drive_input = Some(DriveWorkload::parse(raw)?);
                i += 2;
            }
            "--noop-injector" => {
                use_noop_injector = true;
                i += 1;
            }
            other => {
                return Err(format!("unknown flag {other:?}"));
            }
        }
    }

    let mut cfg = SessionConfig::new(listen_addr);
    cfg.initial_host_target = host_target;
    cfg.initial_host_source = host_source;
    cfg.use_noop_injector = use_noop_injector;
    if let Some(path) = trace_out {
        cfg = cfg.with_trace_out(path);
    }

    Ok(CliConfig {
        session: cfg,
        flight_out,
        bench_duration,
        drive_input,
    })
}

fn parse_cli() -> CliConfig {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_cli_from(&args) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Error: {err}");
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

/// Generate a deterministic synthetic input stream over `SessionHandle` until `stop` is raised.
fn run_synthetic_input_workload(
    workload: DriveWorkload,
    session: &SessionHandle,
    stop: &AtomicBool,
) {
    let start = Instant::now();
    let mut seq: u64 = 1;
    let mut drag_down = false;
    // Safe printable HID keycodes (a, b, c, d, e, f, Space).
    const TYPE_KEYS: [u16; 7] = [0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x2C];
    let mut key_idx: usize = 0;

    while !stop.load(Ordering::Acquire) {
        let elapsed_s = start.elapsed().as_secs_f64();
        let now_us = plugged_in_media::now_monotonic_us();
        match workload {
            DriveWorkload::RapidMouseSweep => {
                // 250 Hz figure-8 + circular sweep in normalized [0..65535] coordinates.
                let phase = elapsed_s * 1.6 * TAU;
                let nx = (0.5 + 0.36 * phase.sin()).clamp(0.02, 0.98);
                let ny = (0.5 + 0.32 * (phase * 2.0).sin()).clamp(0.02, 0.98);
                let ax = (nx * 65535.0).round() as i32;
                let ay = (ny * 65535.0).round() as i32;
                session.send(SessionCommand::ForwardInput(InputEvent::new(
                    seq,
                    now_us,
                    InputKind::MouseAbs,
                    0,
                    ax,
                    ay,
                )));
                seq = seq.wrapping_add(1);

                // Toggle drag state every ~500 ms to exercise button + move interleaving.
                let want_drag = ((elapsed_s * 2.0) as u64).is_multiple_of(2);
                if want_drag != drag_down {
                    drag_down = want_drag;
                    session.send(SessionCommand::ForwardInput(InputEvent::new(
                        seq,
                        plugged_in_media::now_monotonic_us(),
                        InputKind::MouseButton,
                        0,
                        i32::from(drag_down),
                        0,
                    )));
                    seq = seq.wrapping_add(1);
                }
                std::thread::sleep(Duration::from_millis(4));
            }
            DriveWorkload::BurstScrollAndType => {
                // Alternate continuous trackpad scroll bursts with clean KeyDown+KeyUp pairs.
                let step = seq % 20;
                if step < 12 {
                    let phase = if step == 0 {
                        ScrollPhase::Began as u16
                    } else if step == 11 {
                        ScrollPhase::Ended as u16
                    } else {
                        ScrollPhase::Changed as u16
                    };
                    let dy = if (elapsed_s as u64).is_multiple_of(2) {
                        -256 * 6
                    } else {
                        256 * 6
                    };
                    session.send(SessionCommand::ForwardInput(InputEvent::new(
                        seq,
                        now_us,
                        InputKind::ScrollContinuous,
                        phase,
                        0,
                        dy,
                    )));
                    seq = seq.wrapping_add(1);
                    std::thread::sleep(Duration::from_millis(8));
                } else {
                    let hid = TYPE_KEYS[key_idx % TYPE_KEYS.len()];
                    key_idx = key_idx.wrapping_add(1);
                    session.send(SessionCommand::ForwardInput(InputEvent::new(
                        seq,
                        now_us,
                        InputKind::KeyDown,
                        hid,
                        1,
                        0,
                    )));
                    seq = seq.wrapping_add(1);
                    std::thread::sleep(Duration::from_millis(12));
                    session.send(SessionCommand::ForwardInput(InputEvent::new(
                        seq,
                        plugged_in_media::now_monotonic_us(),
                        InputKind::KeyUp,
                        hid,
                        0,
                        0,
                    )));
                    seq = seq.wrapping_add(1);
                    std::thread::sleep(Duration::from_millis(8));
                }
            }
        }
    }

    // Safety invariant: always release all buttons/keys before exiting workload.
    session.send(SessionCommand::ReleaseAllNow);
}

fn spawn_bench_harness(
    bench_duration: Option<Duration>,
    drive_input: Option<DriveWorkload>,
    flight_out: Option<PathBuf>,
    session: SessionHandle,
    handle: AppHandle<ViewerState>,
) {
    if bench_duration.is_none() && drive_input.is_none() {
        return;
    }

    let stop_driver = Arc::new(AtomicBool::new(false));
    let driver_join = drive_input.map(|workload| {
        let sess = session.clone();
        let stop = Arc::clone(&stop_driver);
        std::thread::Builder::new()
            .name("plugged-in-input-driver".into())
            .spawn(move || {
                // Brief settle window so QUIC Control+Media handshake completes first.
                let settle_deadline = Instant::now() + Duration::from_millis(400);
                while !stop.load(Ordering::Acquire) && Instant::now() < settle_deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
                if !stop.load(Ordering::Acquire) {
                    run_synthetic_input_workload(workload, &sess, &stop);
                }
            })
            .ok()
    });

    if let Some(duration) = bench_duration {
        let _ = std::thread::Builder::new()
            .name("plugged-in-bench-timer".into())
            .spawn(move || {
                std::thread::sleep(duration);
                stop_driver.store(true, Ordering::Release);
                if let Some(Some(join)) = driver_join {
                    let _ = join.join();
                }
                session.send(SessionCommand::ReleaseAllNow);
                if let Some(path) = flight_out {
                    session.dump_flight_recorder(path, "bench_duration_complete");
                }
                session.shutdown();
                // Allow background session thread to finish flushing JSONL trace + flight dump.
                std::thread::sleep(Duration::from_millis(250));
                handle.quit();
            });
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

    let cli = parse_cli();
    let app = App::new(spec);
    let handle = app.handle();
    let surface = NativeSurface::new();
    let listen_label = cli.session.listen_addr.to_string();
    let host_label = cli.session.initial_host_target.map(|a| a.to_string());
    let host_source = cli.session.initial_host_source;
    let flight_out = cli.flight_out.clone();
    let session = receiver::spawn_session(cli.session, surface.clone(), handle.clone());

    spawn_bench_harness(
        cli.bench_duration,
        cli.drive_input,
        cli.flight_out,
        session.clone(),
        handle,
    );

    app.init(move || {
        ViewerState::live(
            surface,
            listen_label,
            host_label,
            host_source,
            flight_out,
            session,
        )
    })
    .run();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn parse_cli_supports_all_agentic_harness_flags() {
        let cli = parse_cli_from(&s(&[
            "--listen",
            "127.0.0.1:25000",
            "--host",
            "127.0.0.1:25010",
            "--source",
            "synthetic",
            "--trace-out",
            "/tmp/viewer.trace.jsonl",
            "--flight-out",
            "/tmp/viewer.flight.jsonl",
            "--bench-duration",
            "12.5",
            "--drive-input",
            "rapid_mouse_sweep",
            "--noop-injector",
        ]))
        .expect("parse full agentic CLI");

        assert_eq!(cli.session.listen_addr, "127.0.0.1:25000".parse().expect("addr"));
        assert_eq!(
            cli.session.initial_host_target,
            Some("127.0.0.1:25010".parse().expect("addr"))
        );
        assert_eq!(cli.session.initial_host_source, HostSourceMode::Synthetic);
        assert_eq!(
            cli.session.trace_out_path.as_deref(),
            Some(std::path::Path::new("/tmp/viewer.trace.jsonl"))
        );
        assert!(cli.session.use_noop_injector);
        assert_eq!(
            cli.flight_out.as_deref(),
            Some(std::path::Path::new("/tmp/viewer.flight.jsonl"))
        );
        assert_eq!(cli.bench_duration, Some(Duration::from_millis(12_500)));
        assert_eq!(cli.drive_input, Some(DriveWorkload::RapidMouseSweep));
    }

    #[test]
    fn parse_cli_rejects_invalid_workload_and_duration() {
        assert!(parse_cli_from(&s(&["--drive-input", "unknown_workload"])).is_err());
        assert!(parse_cli_from(&s(&["--bench-duration", "0"])).is_err());
        assert!(parse_cli_from(&s(&["--bench-duration", "-5"])).is_err());
        assert!(parse_cli_from(&s(&["--trace-out"])).is_err());
        assert!(parse_cli_from(&s(&["--flight-out"])).is_err());
        assert!(parse_cli_from(&s(&["--listen", "127.0.0.1:65535"])).is_err());
    }
}
