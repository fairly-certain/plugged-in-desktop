//! Plugged-In Desktop — native Rune GPU video viewer, multi-monitor topology canvas,
//! pure `seat.sock` client for single-owner `plugged-in-agent`, and live display streamer.
//!
//! Production seat mode (default, no flags): binds NO network listener. Screens arrive only as
//! `plugged-in-agent` (`seat.sock`) authorized `ViewerSessionGrant` dual-channel pinned sessions
//! (Seat Wire Protocol v2, ADR-004):
//!   `cargo run --release`
//!
//! Explicit opt-in CLI harness (legacy direct session; media leg on an ephemeral port or
//! `--media-listen`, never `port + 1`):
//!   `cargo run --release -- --listen 0.0.0.0:24940`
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

mod capture;
mod host_timings;
mod io_fabric_worker;
mod keymap;
mod link_hud;
mod receiver;
mod rune_trace;
#[cfg(target_os = "linux")]
mod share_sound;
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
use plugged_in_session::{ReceiverVideoCapability, SessionConfig};
use rune::{App, AppHandle, AppSpec, KeyboardDispatch, NativeSurface, PointerDispatch};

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
    /// Explicit CLI harness session; `None` (production seat mode) binds no UDP sockets.
    session: Option<SessionConfig>,
    flight_out: Option<PathBuf>,
    rune_trace_out: Option<PathBuf>,
    bench_duration: Option<Duration>,
    drive_input: Option<DriveWorkload>,
    no_hud: bool,
}

/// Harness default listen address, used only when another harness flag opts in without `--listen`.
const HARNESS_DEFAULT_LISTEN: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 24940);

const USAGE: &str = "Usage: plugged-in-desktop \
[--listen <ip:port> [--media-listen <ip:port>]] [--host <ip:port> [--host-media <ip:port>]] \
[--source display|virtual|synthetic] [--max-fps <1..=120>] \
[--trace-out <path.jsonl>] [--flight-out <path.jsonl>] [--rune-trace-out <path.json>] \
[--bench-duration <secs>] [--drive-input rapid_mouse_sweep|burst_scroll_and_type] \
[--noop-injector] [--no-hud]";

/// Resolve the desktop receiver's hardware decoder capability, defaulting to 4K120 HEVC
/// (matching Apple Silicon VideoToolbox / Linux VA-API / Windows D3D11 desktop decoders)
/// while honoring an explicit `--max-fps` ceiling.
fn desktop_receiver_video_capability(max_fps: Option<u32>) -> ReceiverVideoCapability {
    match max_fps {
        None => ReceiverVideoCapability::hevc_4k120(),
        Some(fps) => {
            let clamped = fps.clamp(1, 120);
            let base = if clamped > 60 {
                ReceiverVideoCapability::hevc_4k120()
            } else {
                ReceiverVideoCapability::hevc_4k60()
            };
            ReceiverVideoCapability {
                max_fps: clamped,
                ..base
            }
        }
    }
}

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

fn parse_addr_flag(args: &[String], i: usize, flag: &str) -> Result<SocketAddr, String> {
    let raw = next_flag_value(args, i, flag)?;
    let addr = raw
        .parse::<SocketAddr>()
        .map_err(|e| format!("invalid {flag} address {raw:?}: {e}"))?;
    if addr.port() == 0 {
        return Err(format!("{flag} port must be non-zero"));
    }
    Ok(addr)
}

fn parse_cli_from(args: &[String]) -> Result<CliConfig, String> {
    let mut listen_addr: Option<SocketAddr> = None;
    let mut media_listen: Option<SocketAddr> = None;
    let mut host_target: Option<SocketAddr> = None;
    let mut host_media: Option<SocketAddr> = None;
    let mut host_source = HostSourceMode::Display;
    let mut max_fps: Option<u32> = None;
    let mut trace_out: Option<PathBuf> = None;
    let mut flight_out: Option<PathBuf> = None;
    let mut rune_trace_out: Option<PathBuf> = None;
    let mut bench_duration: Option<Duration> = None;
    let mut drive_input: Option<DriveWorkload> = None;
    let mut use_noop_injector = false;
    let mut no_hud = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                listen_addr = Some(parse_addr_flag(args, i, "--listen")?);
                i += 2;
            }
            "--media-listen" => {
                media_listen = Some(parse_addr_flag(args, i, "--media-listen")?);
                i += 2;
            }
            "--host" => {
                host_target = Some(parse_addr_flag(args, i, "--host")?);
                i += 2;
            }
            "--host-media" => {
                host_media = Some(parse_addr_flag(args, i, "--host-media")?);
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
            "--max-fps" => {
                let raw = next_flag_value(args, i, "--max-fps")?;
                let parsed: u32 = raw
                    .parse()
                    .map_err(|e| format!("invalid --max-fps {raw:?}: {e}"))?;
                if parsed == 0 || parsed > 120 {
                    return Err("--max-fps must be between 1 and 120".into());
                }
                max_fps = Some(parsed);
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
            "--rune-trace-out" => {
                let path = next_flag_value(args, i, "--rune-trace-out")?;
                rune_trace_out = Some(PathBuf::from(path));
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
            "--no-hud" => {
                no_hud = true;
                i += 1;
            }
            other => {
                return Err(format!("unknown flag {other:?}"));
            }
        }
    }

    if media_listen.is_some() && listen_addr.is_none() {
        return Err("--media-listen requires --listen".into());
    }
    if host_media.is_some() && host_target.is_none() {
        return Err("--host-media requires --host".into());
    }

    // Only explicit harness flags open direct listeners; production seat mode binds none.
    let harness_requested = listen_addr.is_some()
        || host_target.is_some()
        || bench_duration.is_some()
        || drive_input.is_some()
        || trace_out.is_some();
    let session = harness_requested.then(|| {
        let mut cfg = SessionConfig::new(listen_addr.unwrap_or(HARNESS_DEFAULT_LISTEN))
            .with_receiver_video_capability(desktop_receiver_video_capability(max_fps));
        cfg.initial_host_target = host_target;
        cfg.initial_host_source = host_source;
        cfg.use_noop_injector = use_noop_injector;
        if let Some(bind) = media_listen {
            cfg = cfg.with_media_listen_addr(bind);
        }
        if let Some(target) = host_media {
            cfg = cfg.with_initial_host_media_target(target);
        }
        if let Some(path) = trace_out {
            cfg = cfg.with_trace_out(path);
        }
        cfg
    });

    Ok(CliConfig {
        session,
        flight_out,
        rune_trace_out,
        bench_duration,
        drive_input,
        no_hud,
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
#[expect(
    clippy::disallowed_methods,
    reason = "home(bench): synthetic CLI input workload paces event cadence"
)]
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

#[expect(
    clippy::disallowed_methods,
    reason = "home(bench): `plugged-in-input-driver` and `plugged-in-bench-timer` named thread spawns plus their settle/duration/flush sleeps; the timer joins the driver"
)]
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
    #[cfg(target_os = "linux")]
    if std::env::args().skip(1).eq(["--check-sound-seat"]) {
        if let Err(error) = share_sound::require_idle_seat() {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(target_os = "linux")]
    if std::env::args().skip(1).eq(["--share-sound"]) {
        if let Err(reason) = share_sound::run() {
            eprintln!("{reason}");
            std::process::exit(1);
        }
        return;
    }
    if std::env::args().skip(1).eq(["--host-frame-timings"]) {
        if let Err(reason) = host_timings::export() {
            eprintln!("{reason}");
            std::process::exit(1);
        }
        return;
    }
    let mut spec = AppSpec::new(
        "Plugged-In",
        (METRICS.window_w, METRICS.window_h),
        ViewerState::default,
        ui::view,
    );
    spec.min_size = Some((840.0, 520.0));
    spec.poll = Some(capture::poll_viewer);
    spec.on_key = Some(ui::handle_shortcut);
    spec.setup = Some(|s, waker| {
        if let Some(session) = &s.session {
            let _ = session.host.waker.set(waker.clone());
        }
        s.rt_bridge.set_waker(waker.clone());
        s.surface.set_waker(waker);
    });
    spec.fonts = rune_theme_opencode::FONTS;
    spec.families = rune_theme_opencode::FAMILIES;
    spec.scenes = &[
        ("viewer-live", |s| *s = ViewerState::scene_viewer_live()),
        ("viewer-idle", |s| *s = ViewerState::scene_viewer_idle()),
        ("viewer-degraded", |s| {
            *s = ViewerState::scene_viewer_degraded()
        }),
        ("viewer-relayed", |s| {
            *s = ViewerState::scene_viewer_relayed()
        }),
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
    // Immediate input dispatch drains keystrokes and pointer clicks on receipt without waiting for
    // the next display-link vblank (~8.3 ms P50 / ~15.8 ms P95 saved on every interactive event),
    // while keeping visual presentation display-link paced (no per-frame `wake_urgent` or
    // `frame_latency(1)`, which would bypass `PresentDrain` or starve 60/120 Hz Metal drawables).
    //
    // Closing the window quits the app, and Rune then runs `on_close` followed by `on_quit`.
    // Both run the same synchronous, bounded teardown; the second call does nothing.
    let app = App::new(spec)
        .trim_c_heap_at_rest(true)
        .keyboard_dispatch(KeyboardDispatch::Immediate)
        .pointer_dispatch(PointerDispatch::Immediate)
        .on_focus(|s, focused, tx| {
            s.on_window_focus(focused);
            s.flush_pointer_mode(tx);
        })
        .on_close(|s, _| {
            let _ = s.teardown_for_exit();
        })
        .on_quit(|s, _| {
            let _ = s.teardown_for_exit();
        });
    let rune_trace = cli
        .rune_trace_out
        .map(|path| rune_trace::RuneTraceHandle::new(path, "plugged-in-desktop"));
    let app = if let Some(ref trace) = rune_trace {
        let obs = trace.clone();
        app.on_frame_observation_when(trace.gate(), move |event| obs.observe(event))
    } else {
        app
    };
    let handle = app.handle();
    let surface = NativeSurface::new();
    let listen_label = cli.session.as_ref().map(|c| c.listen_addr.to_string());
    let host_label = cli
        .session
        .as_ref()
        .and_then(|c| c.initial_host_target)
        .map(|a| a.to_string());
    let host_source = cli
        .session
        .as_ref()
        .map_or(HostSourceMode::Display, |c| c.initial_host_source);
    let flight_out = cli.flight_out.clone();
    let session = receiver::spawn_session(cli.session, surface.clone(), handle.clone());
    let io_worker = io_fabric_worker::spawn(handle.clone());

    spawn_bench_harness(
        cli.bench_duration,
        cli.drive_input,
        cli.flight_out,
        session.clone(),
        handle,
    );

    let show_hud = !cli.no_hud;
    let init_trace = rune_trace.clone();
    app.init(move || {
        ViewerState::live(
            surface,
            listen_label,
            host_label,
            host_source,
            flight_out,
            session,
        )
        .with_io_fabric_worker(io_worker)
        .with_show_hud(show_hud)
        .with_rune_trace(init_trace)
    })
    .run();
    if let Some(trace) = rune_trace {
        trace.flush_to_stderr();
    }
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
            "--rune-trace-out",
            "/tmp/viewer.rune.json",
            "--bench-duration",
            "12.5",
            "--drive-input",
            "rapid_mouse_sweep",
            "--noop-injector",
        ]))
        .expect("parse full agentic CLI");

        let session = cli
            .session
            .as_ref()
            .expect("harness flags opt into a session");
        assert_eq!(
            session.listen_addr,
            "127.0.0.1:25000".parse().expect("addr")
        );
        assert_eq!(
            session.initial_host_target,
            Some("127.0.0.1:25010".parse().expect("addr"))
        );
        assert_eq!(session.initial_host_source, HostSourceMode::Synthetic);
        assert_eq!(
            session.trace_out_path.as_deref(),
            Some(std::path::Path::new("/tmp/viewer.trace.jsonl"))
        );
        assert!(session.use_noop_injector);
        assert_eq!(session.media_listen_addr, None);
        assert_eq!(session.initial_host_media_target, None);
        assert_eq!(
            cli.flight_out.as_deref(),
            Some(std::path::Path::new("/tmp/viewer.flight.jsonl"))
        );
        assert_eq!(
            cli.rune_trace_out.as_deref(),
            Some(std::path::Path::new("/tmp/viewer.rune.json"))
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
        assert!(parse_cli_from(&s(&["--rune-trace-out"])).is_err());
        assert!(parse_cli_from(&s(&["--listen", "127.0.0.1:0"])).is_err());
        assert!(parse_cli_from(&s(&["--host", "127.0.0.1:0"])).is_err());
        assert!(parse_cli_from(&s(&["--listen", "not-an-addr"])).is_err());
        assert!(parse_cli_from(&s(&["--media-listen", "127.0.0.1:25001"])).is_err());
        assert!(parse_cli_from(&s(&["--host-media", "127.0.0.1:25011"])).is_err());
    }

    #[test]
    fn default_cli_is_production_seat_mode_without_listeners() {
        let cli = parse_cli_from(&[]).expect("empty CLI parses");
        assert!(
            cli.session.is_none(),
            "no default :24940/:24941 listener may be configured"
        );
        // Flags that do not open sockets keep production seat mode.
        let cli = parse_cli_from(&s(&["--source", "synthetic", "--noop-injector"]))
            .expect("non-socket flags parse");
        assert!(cli.session.is_none());
        let cli = parse_cli_from(&s(&["--flight-out", "/tmp/f.jsonl"])).expect("flight-out");
        assert!(cli.session.is_none());
        let cli = parse_cli_from(&s(&["--rune-trace-out", "/tmp/r.json"])).expect("rune-trace-out");
        assert!(cli.session.is_none());
        assert_eq!(
            cli.rune_trace_out.as_deref(),
            Some(std::path::Path::new("/tmp/r.json"))
        );
    }

    #[test]
    fn parse_cli_accepts_top_port_and_explicit_media_legs() {
        // No `port + 1` media rule: 65535 is a valid control port.
        let cli = parse_cli_from(&s(&[
            "--listen",
            "127.0.0.1:65535",
            "--media-listen",
            "127.0.0.1:25001",
            "--host",
            "127.0.0.1:65535",
            "--host-media",
            "127.0.0.1:25011",
        ]))
        .expect("explicit media legs");
        let session = cli.session.expect("harness session");
        assert_eq!(
            session.listen_addr,
            "127.0.0.1:65535".parse().expect("addr")
        );
        assert_eq!(
            session.media_listen_addr,
            Some("127.0.0.1:25001".parse().expect("addr"))
        );
        assert_eq!(
            session.initial_host_media_target,
            Some("127.0.0.1:25011".parse().expect("addr"))
        );
    }

    #[test]
    fn bench_flags_opt_into_harness_on_default_listen() {
        let cli = parse_cli_from(&s(&["--bench-duration", "1"])).expect("bench");
        let session = cli.session.expect("bench needs the harness session");
        assert_eq!(session.listen_addr, HARNESS_DEFAULT_LISTEN);
    }

    #[test]
    fn parse_cli_no_hud_works_in_seat_and_harness_modes() {
        let default_cli = parse_cli_from(&[]).expect("default CLI");
        assert!(!default_cli.no_hud);
        assert!(default_cli.session.is_none());

        // Standalone seat mode: `--no-hud` must not open any listener.
        let seat_cli = parse_cli_from(&s(&["--no-hud"])).expect("seat --no-hud");
        assert!(seat_cli.no_hud);
        assert!(seat_cli.session.is_none());

        // Explicit CLI harness mode: `--no-hud` combines cleanly with `--listen`.
        let harness_cli =
            parse_cli_from(&s(&["--listen", "127.0.0.1:25000", "--no-hud"])).expect("harness");
        assert!(harness_cli.no_hud);
        let session = harness_cli.session.expect("harness session");
        assert_eq!(
            session.listen_addr,
            "127.0.0.1:25000".parse().expect("addr")
        );
        assert_eq!(
            session.receiver_video_capability,
            Some(ReceiverVideoCapability::hevc_4k120())
        );
    }

    #[test]
    fn parse_cli_max_fps_advertises_ceiling_and_rejects_invalid_values() {
        assert!(parse_cli_from(&s(&["--max-fps", "0"])).is_err());
        assert!(parse_cli_from(&s(&["--max-fps", "121"])).is_err());
        assert!(parse_cli_from(&s(&["--max-fps", "abc"])).is_err());

        // Standalone seat mode: `--max-fps` alone does not open harness listeners.
        let seat_cli = parse_cli_from(&s(&["--max-fps", "60"])).expect("seat --max-fps");
        assert!(seat_cli.session.is_none());

        let harness_60 = parse_cli_from(&s(&["--listen", "127.0.0.1:25000", "--max-fps", "60"]))
            .expect("harness 60");
        assert_eq!(
            harness_60
                .session
                .expect("session")
                .receiver_video_capability,
            Some(ReceiverVideoCapability::hevc_4k60())
        );

        let harness_120 = parse_cli_from(&s(&["--listen", "127.0.0.1:25000", "--max-fps", "120"]))
            .expect("harness 120");
        assert_eq!(
            harness_120
                .session
                .expect("session")
                .receiver_video_capability,
            Some(ReceiverVideoCapability::hevc_4k120())
        );
    }
}
