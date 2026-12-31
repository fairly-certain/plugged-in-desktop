//! Full daily-driver Rune desktop shell for `plugged-in-desktop`:
//! - Top navigation & live transport/focus status bar
//! - Full-bleed Viewer (`NativeSurface` + interactive input-over-video capture + pinned HUD
//!   overlay that never resizes video + hardware cursor overlay)
//! - Multi-Monitor Topology Canvas (proportional local+remote display layout, drag/seam
//!   selector, Sidecar Virtual Display toggle)
//! - Peers & Link Control (pure `seat.sock` client for single-owner `plugged-in-agent`, live
//!   active KVM session status, focus toggle, Stop button, ABR/FEC, Host Stream source selector)
//! - Progressive macOS TCC (`Plugged-In Agent.app` + macOS 27 `Device Control and Data Access`)
//!   & Linux Wayland Portal Permissions Onboarding.

use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use plugged_in_desktop_surface::capture::{CaptureTier, is_release_chord};
use plugged_in_desktop_surface::cursor::CanvasCursorKind;
use plugged_in_desktop_surface::geometry::{fit_rect, local_to_stream_norm};
use plugged_in_desktop_surface::wheel::{
    WheelEncodeOutcome, WheelGesturePhase, WheelInput, WheelRouting, WheelWireAction,
    encode_wheel_event,
};
use plugged_in_protocol::{
    CarrierTier, CursorShape, Edge, InputKind, KeyboardProfile, PermissionEntry, PermissionKind,
    PermissionStatus, QualityPreset, ScrollPhase, SeatReadiness, StressPreset,
};
use rune::{
    ColorScheme, Cursor, Cx, Drag, DropFeedback, El, GesturePhase, Key, KeyEvent, MagnifyEvent,
    Mods, Phase, PhysicalInput, PhysicalKeyCode, PointerEvent, SurfaceFit, Tx, WheelEvent, col, el,
    row, text,
};
use rune_kit::{Button, ButtonVariant, TextInput};

use crate::capture::{has_super_or_mac_cmd, is_typing_physical_key};
use crate::keymap::keycode_to_hid;
use plugged_in_session::{StressStage, WaterfallSnapshot};

use crate::link_hud::{CAPPED_RECOVERY_MAX_FPS, CAPPED_RECOVERY_MAX_MBPS, LinkRoute, breaches_cap};
use crate::state::{
    ConnectionStatus, FileDropDecision, HostSourceMode, ReconnectUiState, SessionCommand, ShellTab,
    ViewerState, format_byte_count, format_entry_count,
};
use crate::theme::{METRICS, Paint};

fn is_dark(state: &ViewerState, cx: &Cx<ViewerState>) -> bool {
    match state.appearance {
        ColorScheme::Dark => true,
        ColorScheme::Light => false,
        ColorScheme::System => cx.system_dark(),
    }
}

pub(crate) fn handle_shortcut(state: &mut ViewerState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // Universal capture release chord (`⌃⌥Esc` / `⌃⌥⇧Esc`): always acts locally and never
    // forwards `Escape` to the remote host.
    if is_release_chord(
        ev.mods.ctrl,
        ev.mods.alt,
        has_super_or_mac_cmd(ev.mods),
        ev.key == Key::Escape,
    ) {
        if !tx.key_repeat() {
            state.release_capture(Some(tx), plugged_in_media::now_monotonic_us());
        }
        return true;
    }
    // While Tier 2 (`KeyboardCaptured`) or Tier 3 (`PointerLocked`) is active, suppress all local
    // shell shortcuts so app chords (`Cmd+1..4`, `Cmd+I`, `Cmd+T`, `Cmd+Shift+L/D/...`) flow
    // cleanly to the remote host.
    if state.capture.is_captured() {
        return false;
    }
    if tx.key_repeat() {
        return false;
    }
    // `set_tab` releases everything held on the host before the canvas unmounts.
    if ev.is_command('1') {
        state.set_tab(ShellTab::Viewer);
        state.flush_pointer_mode(tx);
        return true;
    }
    if ev.is_command('2') {
        state.set_tab(ShellTab::Topology);
        state.flush_pointer_mode(tx);
        return true;
    }
    if ev.is_command('3') {
        state.set_tab(ShellTab::Peers);
        state.flush_pointer_mode(tx);
        return true;
    }
    if ev.is_command('4') {
        state.set_tab(ShellTab::Onboarding);
        state.flush_pointer_mode(tx);
        return true;
    }
    if ev.is_command('i') {
        state.show_hud = !state.show_hud;
        state.sync_diagnostics_ticker_mode();
        state.sync_input_events_sent();
        return true;
    }
    if ev.is_command('d') && ev.mods.shift {
        let _ = state.dump_flight_recorder("manual_hotkey");
        return true;
    }
    if ev.is_command('l') && ev.mods.shift {
        state.waterfall.toggle();
        state.sync_diagnostics_ticker_mode();
        return true;
    }
    if ev.mods.shift
        && let Some(action) = ['r', 'n', 'k', 'x', 'e']
            .into_iter()
            .find(|c| ev.is_command(*c))
    {
        return apply_stress_hotkey(state, action);
    }
    if ev.is_command('t') {
        state.appearance = match state.appearance {
            ColorScheme::Dark => ColorScheme::Light,
            _ => ColorScheme::Dark,
        };
        return true;
    }
    if ev.key == Key::Escape
        && !ev.mods.ctrl
        && !ev.mods.alt
        && !ev.mods.shift
        && !has_super_or_mac_cmd(ev.mods)
        && state.notice.is_some()
        && !state.shows_disconnect_card()
    {
        state.notice = None;
        return true;
    }
    false
}

/// `Cmd/Ctrl+Shift+R|N|K` start the `path_roam` / `netem_loss_2pct` / `abr_keyframe_sweep`
/// stress presets, `+X` stops the run, `+E` exports the flight-recorder bundle.
fn apply_stress_hotkey(state: &mut ViewerState, key: char) -> bool {
    match key {
        'r' => state.start_stress(StressPreset::PathRoam),
        'n' => state.start_stress(StressPreset::NetemLoss2Pct),
        'k' => state.start_stress(StressPreset::AbrKeyframeSweep),
        'x' => state.stop_stress(),
        'e' => {
            let _ = state.export_flight_bundle();
        }
        _ => return false,
    }
    true
}

fn badge(label: &str, fg: rune::Color, bg: rune::Color, p: Paint) -> El {
    el().fill(bg)
        .radius(4.0)
        .px(7.0)
        .py(3.0)
        .child(text(label).font(p.mono_metric()).color(fg))
}

/// A shortcut as the platform writes it: `⌘1` on macOS, `Ctrl+1` elsewhere. `handle_shortcut`
/// and `local_shortcut` take Cmd on macOS and Ctrl elsewhere.
fn shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⌘{key}")
    } else {
        format!("Ctrl+{key}")
    }
}

/// A shortcut that also takes Shift: `⇧⌘L` on macOS, `Ctrl+Shift+L` elsewhere.
fn shift_shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⇧⌘{key}")
    } else {
        format!("Ctrl+Shift+{key}")
    }
}

/// One line listing the shell's keyboard shortcuts, so they can be found without the source.
fn shortcut_summary(show_flight_recorder: bool) -> String {
    if show_flight_recorder {
        format!(
            "Shortcuts: {} switch views · {} stream details · {} link diagnostics · {} save flight recorder · {} light or dark",
            shortcut("1–4"),
            shortcut("I"),
            shift_shortcut("L"),
            shift_shortcut("D"),
            shortcut("T"),
        )
    } else {
        format!(
            "Shortcuts: {} switch views · {} stream details · {} link diagnostics · {} light or dark",
            shortcut("1–4"),
            shortcut("I"),
            shift_shortcut("L"),
            shortcut("T"),
        )
    }
}

fn timing(ms: f64) -> String {
    if !ms.is_finite() || ms <= 0.0 {
        "unavailable".into()
    } else if ms < 0.1 {
        "<0.1 ms".into()
    } else {
        format!("{ms:.1} ms")
    }
}

/// Whole-millisecond RTT label matching `crate::receiver::rtt_bucket` so top-bar rebuilds and
/// rendered text never drift apart.
fn timing_whole_ms(ms: f64) -> String {
    match crate::receiver::rtt_bucket(ms) {
        None => "unavailable".into(),
        Some(0) => "<1 ms".into(),
        Some(whole) => format!("{whole} ms"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TopBarKey {
    dark: bool,
    tab_key: &'static str,
    focus_remote: bool,
    route_tier: u8,
    route_label: &'static str,
    recovery_pill: Option<&'static str>,
    rtt_bucket: Option<i64>,
    seat_agent_connected: bool,
    show_input_toolbar: bool,
    keyboard_profile: u8,
    quality_preset: u8,
    quality_supported: bool,
    interactive: bool,
    capture_tier: u8,
    macos_ax_trusted: bool,
    sound_handle_ptr: usize,
    sound_state: u8,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
type SoundSnapshot = (
    std::sync::Arc<plugged_in_session::PinnedViewerHandle>,
    Option<plugged_in_session::audio::SoundState>,
);

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sound_snapshot(state: &ViewerState) -> Option<SoundSnapshot> {
    let handle = sound_handle(state)?;
    let sound = handle.sound_state();
    Some((handle, sound))
}

fn top_bar_key(
    state: &ViewerState,
    p: Paint,
    #[cfg(any(target_os = "macos", target_os = "linux"))] sound_snap: Option<&SoundSnapshot>,
) -> TopBarKey {
    let route = display_route(state);
    let route_tier = match route.tier {
        CarrierTier::DirectLan => 0,
        CarrierTier::TailscaleDirect => 1,
        CarrierTier::TailscaleRelay => 2,
        CarrierTier::IrohDirect => 3,
        CarrierTier::IrohRelay { .. } => 4,
        CarrierTier::Idle => 5,
        CarrierTier::Unavailable => 6,
    };
    let show_input_toolbar = state.tab == ShellTab::Viewer
        && state.status != ConnectionStatus::Waiting
        && !state.shows_disconnect_card();
    let keyboard_profile = match state.keyboard_profile() {
        KeyboardProfile::MacToLinux => 0,
        KeyboardProfile::MacToLinuxTerminalCopy => 1,
        KeyboardProfile::Physical => 2,
    };
    let quality_preset = match state.quality_preset() {
        QualityPreset::Auto => 0,
        QualityPreset::CrispText => 1,
        QualityPreset::LowLatencyMotion => 2,
    };
    let capture_tier = match state.capture.tier() {
        CaptureTier::Uncaptured => 0,
        CaptureTier::KeyboardCaptured => 1,
        CaptureTier::PointerLocked => 2,
    };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let (sound_handle_ptr, sound_state) = match sound_snap {
        Some((h, sound)) => {
            use plugged_in_session::audio::SoundState;
            let code = match sound {
                None => 0,
                Some(SoundState::Off) => 1,
                Some(SoundState::Waiting) => 2,
                Some(SoundState::AwaitingHost) => 3,
                Some(SoundState::Receiving) => 4,
                Some(SoundState::Muted) => 5,
                Some(SoundState::Stopped) => 6,
                Some(SoundState::TimedOut) => 7,
                Some(SoundState::Unavailable) => 8,
                Some(SoundState::OutputFailed) => 9,
                Some(SoundState::CaptureFailed) => 10,
                Some(SoundState::Interrupted) => 11,
            };
            (std::sync::Arc::as_ptr(h) as usize, code)
        }
        None => (0, 0),
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let (sound_handle_ptr, sound_state) = (0usize, 0u8);
    TopBarKey {
        dark: p.dark,
        tab_key: state.tab.key(),
        focus_remote: state.focus_is_remote(),
        route_tier,
        route_label: route.label(),
        recovery_pill: route.recovery_pill(),
        rtt_bucket: crate::receiver::rtt_bucket(state.telemetry.rtt_ms),
        seat_agent_connected: state.seat_agent_connected,
        show_input_toolbar,
        keyboard_profile,
        quality_preset,
        quality_supported: state.seat_viewer.is_some(),
        interactive: state.input_gate_open(),
        capture_tier,
        macos_ax_trusted: state.macos_ax_trusted,
        sound_handle_ptr,
        sound_state,
    }
}

struct HashPermissionEntries<'a>(&'a [PermissionEntry]);

impl Hash for HashPermissionEntries<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.len().hash(state);
        for entry in self.0 {
            entry.kind.key().hash(state);
            match entry.status {
                PermissionStatus::Granted => 0u8.hash(state),
                PermissionStatus::Missing => 1u8.hash(state),
                PermissionStatus::NotApplicable => 2u8.hash(state),
            }
            entry.requires_relaunch.hash(state);
            entry.auto_registers_in_settings.hash(state);
            entry.title().hash(state);
            entry.detail.hash(state);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn sound_handle(
    state: &ViewerState,
) -> Option<std::sync::Arc<plugged_in_session::PinnedViewerHandle>> {
    state
        .session
        .as_ref()?
        .active_pinned_viewer()
        .as_ref()
        .map(|viewer| viewer.handle.clone())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sound_controls(sound_snap: Option<SoundSnapshot>, p: Paint) -> Option<(Option<El>, Option<El>)> {
    let (handle, sound) = sound_snap?;
    let sound = sound?;
    let controls = sound.controls();
    let button = controls.action.map(|action| {
        // Old UI callbacks must neither retain a disconnected viewer nor target its replacement.
        let original = std::sync::Arc::downgrade(&handle);
        Button::new(action.label)
            .variant(ButtonVariant::Neutral)
            .on_press(move |state: &mut ViewerState| {
                if let Some(current) = sound_handle(state)
                    && original.ptr_eq(&std::sync::Arc::downgrade(&current))
                    && current
                        .sound_state()
                        .and_then(|s| s.controls().action)
                        .is_some_and(|now| now.muted == action.muted)
                {
                    if matches!(
                        sound,
                        plugged_in_session::audio::SoundState::Waiting
                            | plugged_in_session::audio::SoundState::AwaitingHost
                    ) {
                        current.cancel_sound_request();
                    } else {
                        current.set_audio_muted(action.muted);
                    }
                }
            })
            .build(p.k)
            .key("screen-computer-sound")
    });
    let hint = controls.hint.map(|line| {
        text(line)
            .key("screen-sound-status")
            .role("status")
            .live_region(rune::LiveRegion::Polite)
            .font(p.body())
            .color(p.text())
            .wrap()
            .w_full()
    });
    Some((button, hint))
}

/// Maps the shared [`CanvasCursorKind`] vocabulary to native [`rune::Cursor`] shapes.
#[must_use]
const fn canvas_cursor_to_rune(kind: CanvasCursorKind) -> Cursor {
    match kind {
        CanvasCursorKind::Default | CanvasCursorKind::ContextMenu => Cursor::Default,
        CanvasCursorKind::Text => Cursor::Text,
        CanvasCursorKind::Pointer => Cursor::Pointer,
        CanvasCursorKind::Grab => Cursor::Grab,
        CanvasCursorKind::Grabbing => Cursor::Grabbing,
        CanvasCursorKind::Crosshair => Cursor::Crosshair,
        CanvasCursorKind::ResizeEw => Cursor::ResizeEw,
        CanvasCursorKind::ResizeNs => Cursor::ResizeNs,
        CanvasCursorKind::ResizeNwse => Cursor::ResizeNwse,
        CanvasCursorKind::ResizeNesw => Cursor::ResizeNesw,
        CanvasCursorKind::NotAllowed => Cursor::NotAllowed,
        CanvasCursorKind::Wait => Cursor::Wait,
        CanvasCursorKind::Copy => Cursor::Copy,
        CanvasCursorKind::Alias => Cursor::Alias,
        CanvasCursorKind::Hidden => Cursor::Hidden,
    }
}

/// Compact button label for the active viewer [`QualityPreset`].
#[must_use]
const fn quality_preset_label(preset: QualityPreset) -> &'static str {
    match preset {
        QualityPreset::Auto => "Quality: Auto",
        QualityPreset::CrispText => "Quality: Crisp text",
        QualityPreset::LowLatencyMotion => "Quality: Low latency",
    }
}

/// Compact button label for the active client-side [`KeyboardProfile`].
#[must_use]
const fn keyboard_profile_label(profile: KeyboardProfile) -> &'static str {
    match profile {
        KeyboardProfile::MacToLinux => "Keys: Mac → Linux",
        KeyboardProfile::MacToLinuxTerminalCopy => "Keys: Terminal ⌘C",
        KeyboardProfile::Physical => "Keys: 1:1 Gaming",
    }
}

fn viewer_input_toolbar_controls(state: &ViewerState, p: Paint) -> Option<El> {
    if state.tab != ShellTab::Viewer
        || state.status == ConnectionStatus::Waiting
        || state.shows_disconnect_card()
    {
        return None;
    }
    let profile_label = keyboard_profile_label(state.keyboard_profile());
    let quality_label = quality_preset_label(state.quality_preset());
    let quality_supported = state.seat_viewer.is_some();
    let interactive = state.input_gate_open();
    let tier = state.capture.tier();
    let keyboard_captured = tier == CaptureTier::KeyboardCaptured;
    let pointer_locked = tier == CaptureTier::PointerLocked;
    let capture_chord = if cfg!(target_os = "macos") {
        "⌃⌥K"
    } else {
        "Ctrl+Alt+K"
    };
    let lock_chord = if cfg!(target_os = "macos") {
        "⌃⌥M"
    } else {
        "Ctrl+Alt+M"
    };
    let release_chord = if cfg!(target_os = "macos") {
        "⌃⌥Esc"
    } else {
        "Ctrl+Alt+Esc"
    };

    let controls = row()
        .key("viewer-input-controls")
        .items_center()
        .gap(METRICS.gap_xs)
        .flex_wrap()
        .child(
            Button::new(profile_label)
                .variant(ButtonVariant::Neutral)
                .on_press(|s: &mut ViewerState, tx: &mut Tx| {
                    s.cycle_keyboard_profile();
                    if s.capture.is_captured() {
                        tx.focus("viewer-capture", false);
                    }
                })
                .build(p.k)
                .key("viewer-keyboard-profile")
                .help("Cycle keyboard shortcut translation profile (Mac → Linux, Terminal ⌘C, 1:1 Gaming)"),
        )
        .child(
            Button::new(quality_label)
                .variant(ButtonVariant::Neutral)
                .disabled(!quality_supported)
                .on_press(|s: &mut ViewerState, tx: &mut Tx| {
                    s.cycle_quality_preset();
                    if s.capture.is_captured() {
                        tx.focus("viewer-capture", false);
                    }
                })
                .build(p.k)
                .key("viewer-quality-preset")
                .help("Cycle video quality preset (Auto, Crisp text, Low latency). Requires an authorized pinned seat session; ABR congestion limits still apply."),
        )
        .child(
            Button::new("Activities (Super)")
                .variant(ButtonVariant::Neutral)
                .disabled(!interactive)
                .on_press(|s: &mut ViewerState, tx: &mut Tx| {
                    s.send_super_tap();
                    if s.capture.is_captured() {
                        tx.focus("viewer-capture", false);
                    }
                })
                .build(p.k)
                .key("viewer-send-super")
                .help("Send a Super (Activities) key tap to the remote desktop"),
        )
        .child(
            Button::new(if keyboard_captured {
                "Keys captured"
            } else {
                "Capture keys"
            })
            .variant(if keyboard_captured {
                ButtonVariant::Contrast
            } else {
                ButtonVariant::Neutral
            })
            .disabled(!interactive)
            .on_press(|s: &mut ViewerState, tx: &mut Tx| {
                let _ = s.toggle_keyboard_capture(tx, plugged_in_media::now_monotonic_us());
                if s.capture.is_captured() {
                    tx.focus("viewer-capture", false);
                }
            })
            .build(p.k)
            .key("viewer-capture-keyboard")
            .help(format!(
                "Toggle Tier 2 immersive keyboard capture ({capture_chord}; press {release_chord} to release)"
            )),
        )
        .child(
            Button::new(if pointer_locked {
                "FPS locked"
            } else {
                "Pointer lock"
            })
            .variant(if pointer_locked {
                ButtonVariant::Contrast
            } else {
                ButtonVariant::Neutral
            })
            .disabled(!interactive)
            .on_press(|s: &mut ViewerState, tx: &mut Tx| {
                let _ = s.toggle_pointer_lock(tx, plugged_in_media::now_monotonic_us());
                if s.capture.is_captured() {
                    tx.focus("viewer-capture", false);
                }
            })
            .build(p.k)
            .key("viewer-pointer-lock")
            .help(format!(
                "Toggle Tier 3 FPS pointer lock ({lock_chord}; Esc goes to remote; press {release_chord} to release)"
            )),
        );

    #[cfg(target_os = "macos")]
    let controls = if state.capture.is_captured() && !state.macos_ax_trusted {
        controls.child(
            Button::new("OS shortcuts (⌘Tab): Grant Accessibility")
                .variant(ButtonVariant::Neutral)
                .on_press(|s: &mut ViewerState, tx: &mut Tx| {
                    s.prompt_macos_accessibility_for_capture(tx);
                })
                .build(p.k)
                .key("viewer-grant-accessibility")
                .help("Optional: grant macOS Accessibility so ⌘Tab, ⌘Space, and ⌃Arrows forward to the remote host"),
        )
    } else {
        controls
    };

    Some(controls)
}

fn top_bar(state: &ViewerState, p: Paint) -> El {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let sound_snap = sound_snapshot(state);
    let key = top_bar_key(
        state,
        p,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        sound_snap.as_ref(),
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let sound_parts = sound_controls(sound_snap, p);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let (sound_button, sound_hint) = sound_parts.unwrap_or_default();
    let bar = rune::region_with("shell-top-bar", key, || {
        let t = &state.telemetry;
        let focus_remote = state.focus_is_remote();
        let focus_colors = if focus_remote { p.info() } else { p.success() };
        let (focus_label, focus_a11y) = if focus_remote {
            ("Focus: remote", "Keyboard and mouse focus: remote computer")
        } else {
            ("Focus: local", "Keyboard and mouse focus: this computer")
        };

        let mut tabs = row().gap(METRICS.gap_xs).items_center().flex_wrap();
        for (index, &tab) in ShellTab::ALL.iter().enumerate() {
            let active = state.tab == tab;
            tabs = tabs.child(
                Button::new(tab.label())
                    .variant(if active {
                        ButtonVariant::Contrast
                    } else {
                        ButtonVariant::Neutral
                    })
                    .on_press(move |s: &mut ViewerState, tx: &mut Tx| {
                        s.set_tab(tab);
                        s.flush_pointer_mode(tx);
                    })
                    .build(p.k)
                    .key(tab.key())
                    .help(format!(
                        "{} ({})",
                        tab.label(),
                        shortcut(&(index + 1).to_string())
                    ))
                    .shortcut_hint(shortcut(&(index + 1).to_string())),
            );
        }

        let rtt_text = timing_whole_ms(t.rtt_ms);
        // Two groups that wrap as a whole: navigation on the left, link status on the right.
        // A narrow window moves the status group under the tabs instead of squeezing both.
        let link_pills = row()
            .key("shell-top-bar-status")
            .items_center()
            .gap(METRICS.gap_xs)
            .flex_wrap()
            .min_w(0.0)
            .shrink()
            .child(carrier_badge(display_route(state), p))
            .children(relayed_pill(display_route(state), p))
            .child(
                badge(&format!("RTT {rtt_text}"), p.text(), p.bg_subtle(), p)
                    .key("rtt-badge")
                    .label(format!("Round-trip time {rtt_text}")),
            )
            .child(
                badge(focus_label, focus_colors.fg, focus_colors.bg, p)
                    .key("focus-badge")
                    .label(focus_a11y),
            );
        let host_sound_el: Option<El> = {
            #[cfg(target_os = "linux")]
            {
                state.seat_agent_connected.then(|| {
                    Button::new("Share sound")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState| {
                            #[expect(clippy::disallowed_methods, reason = "home(ui::top_bar): one-shot `plugged-in-share-sound` worker behind the Share sound button")]
                            if let Err(err) = std::thread::Builder::new()
                                .name("plugged-in-share-sound".into())
                                .spawn(|| {
                                    if let Err(error) = crate::share_sound::run() {
                                        eprintln!("{error}");
                                    }
                                })
                            {
                                let message = format!("Could not share computer sound. {err}");
                                eprintln!("{message}");
                                s.notice = Some(message);
                            }
                        })
                        .build(p.k)
                        .key("host-share-sound")
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                None::<El>
            }
        };
        let sound_el: Option<El> = {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                sound_button
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                None::<El>
            }
        };
        let input_toolbar = viewer_input_toolbar_controls(state, p);
        let has_controls_row =
            input_toolbar.is_some() || sound_el.is_some() || host_sound_el.is_some();
        // Keep navigation and link status pills on a wrapping row, and place viewer
        // input/sound controls in a second compact wrapping row so narrow windows
        // (`800×600`, `840×520`, `1024×700`) never clip pills off the right edge.
        let nav = row()
            .key("shell-top-bar-nav")
            .items_center()
            .gap(METRICS.gap_sm)
            .flex_wrap()
            .min_w(0.0)
            .shrink()
            .child(text("Plugged-In").font(p.title()).color(p.text()))
            .child(tabs);
        let header_row = row()
            .w_full()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap(METRICS.gap_sm)
            .child(nav)
            .child(link_pills);
        let mut bar = col()
            .key("shell-top-bar")
            .w_full()
            .fill(p.bg_panel())
            .border(1.0, p.border())
            .radius(METRICS.radius)
            .px(METRICS.pad_card)
            .py(8.0)
            .gap(METRICS.gap_xs)
            .child(header_row);
        if has_controls_row {
            bar = bar.child(
                row()
                    .key("shell-top-bar-controls")
                    .w_full()
                    .items_center()
                    .flex_wrap()
                    .min_w(0.0)
                    .gap(METRICS.gap_xs)
                    .children(input_toolbar)
                    .children(sound_el)
                    .children(host_sound_el),
            );
        }
        bar
    });
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(hint) = sound_hint {
        return col().w_full().gap(METRICS.gap_xs).child(bar).child(hint);
    }
    bar
}

/// Route displayed in the top-bar carrier pill. Before any peer connects in live
/// mode, report `Unavailable` instead of flashing a premature `Direct LAN` badge.
fn display_route(state: &ViewerState) -> &LinkRoute {
    static UNAVAILABLE: std::sync::LazyLock<LinkRoute> =
        std::sync::LazyLock::new(LinkRoute::default);
    if state.video_peer_connected || state.is_fixture_scene {
        &state.telemetry.route
    } else {
        &UNAVAILABLE
    }
}

/// Live carrier tier badge (`Direct LAN` / `Tailscale Direct` / `Tailscale Relay` /
/// `Iroh Direct` / `Iroh Relay` / `Unavailable`).
fn carrier_badge(route: &LinkRoute, p: Paint) -> El {
    let colors = match route.tier {
        CarrierTier::DirectLan => p.success(),
        CarrierTier::TailscaleDirect | CarrierTier::IrohDirect => p.info(),
        CarrierTier::TailscaleRelay | CarrierTier::IrohRelay { .. } => p.warning(),
        CarrierTier::Idle | CarrierTier::Unavailable => p.neutral(),
    };
    badge(route.label(), colors.fg, colors.bg, p).key("carrier-tier-badge")
}

/// `Relayed · Low-Bandwidth` pill, present only while `CappedRecovery` is active.
fn relayed_pill(route: &LinkRoute, p: Paint) -> Option<El> {
    let label = route.recovery_pill()?;
    let colors = p.warning();
    Some(
        el().fill(colors.bg)
            .border(1.0, colors.fg)
            .radius(999.0)
            .px(9.0)
            .py(3.0)
            .child(text(label).font(p.mono_metric()).color(colors.fg))
            .key("relayed-low-bandwidth-pill"),
    )
}

/// Bar height (px) for one waterfall metric, normalised against `full_scale`.
fn waterfall_bar_height(value: f64, full_scale: f64, max_px: f32) -> f32 {
    if !value.is_finite() || full_scale <= 0.0 {
        return 1.0;
    }
    ((value / full_scale).clamp(0.0, 1.0) as f32 * max_px).max(1.0)
}

fn waterfall_lane(
    title: &str,
    key: &'static str,
    samples: &[WaterfallSnapshot],
    metric: fn(&WaterfallSnapshot) -> f64,
    full_scale: f64,
    color: rune::Color,
    p: Paint,
) -> El {
    const LANE_PX: f32 = 28.0;
    let mut bars = row().gap(1.0).items_end().h(LANE_PX);
    for sample in samples {
        let fill = if breaches_cap(sample) {
            p.warning().fg
        } else if sample.active_stress_stage != StressStage::Idle {
            p.danger().fg
        } else {
            color
        };
        let value = metric(sample);
        if !value.is_finite() {
            bars = bars.child(el().size(4.0, LANE_PX));
            continue;
        }
        bars = bars.child(
            el().size(4.0, waterfall_bar_height(value, full_scale, LANE_PX))
                .fill(fill),
        );
    }
    col()
        .key(key)
        .gap(2.0)
        .child(text(title).font(p.mono_metric()).color(p.muted()))
        .child(bars)
}

/// Stress preset buttons + stop + flight-recorder bundle export.
fn stress_controls(stage: StressStage, p: Paint) -> El {
    let preset_button =
        |label: &'static str, key: &'static str, hotkey: &'static str, preset: StressPreset| {
            let active = stage.as_str() == preset.as_str();
            Button::new(label)
                .variant(if active {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Neutral
                })
                .on_press(move |s: &mut ViewerState| s.start_stress(preset))
                .build(p.k)
                .key(key)
                .help(format!(
                    "Start the stress test ({})",
                    shift_shortcut(hotkey)
                ))
                .shortcut_hint(shift_shortcut(hotkey))
        };
    row()
        .key("stress-controls")
        .gap(METRICS.gap_sm)
        .items_center()
        .flex_wrap()
        .child(preset_button(
            "Path roam",
            "stress-path-roam",
            "R",
            StressPreset::PathRoam,
        ))
        .child(preset_button(
            "2% packet loss",
            "stress-netem-loss-2pct",
            "N",
            StressPreset::NetemLoss2Pct,
        ))
        .child(preset_button(
            "Bitrate sweep",
            "stress-abr-keyframe-sweep",
            "K",
            StressPreset::AbrKeyframeSweep,
        ))
        .child(
            Button::new("Stop test")
                .variant(ButtonVariant::Neutral)
                .on_press(|s: &mut ViewerState| s.stop_stress())
                .build(p.k)
                .key("stress-stop")
                .help(format!("Stop the stress test ({})", shift_shortcut("X")))
                .shortcut_hint(shift_shortcut("X")),
        )
        .child(
            Button::new("Export bundle")
                .variant(ButtonVariant::Neutral)
                .on_press(|s: &mut ViewerState| {
                    let _ = s.export_flight_bundle();
                })
                .build(p.k)
                .key("flight-bundle-export")
                .help(format!(
                    "Export the flight-recorder bundle ({})",
                    shift_shortcut("E")
                ))
                .shortcut_hint(shift_shortcut("E")),
        )
        .child(
            Button::new("Copy summary")
                .variant(ButtonVariant::Neutral)
                .on_press(|s: &mut ViewerState, tx: &mut Tx| {
                    tx.copy(s.redacted_attempt_summary());
                    s.notice = Some("Copied redacted attempt summary.".into());
                })
                .build(p.k)
                .key("flight-summary-copy")
                .label("Copy a redacted screen attempt summary"),
        )
}

/// Toggleable 10 Hz waterfall diagnostics / stress HUD (Cmd/Ctrl+Shift+L).
fn waterfall_overlay(state: &ViewerState, p: Paint) -> El {
    let samples = state.waterfall.samples();
    let summary = crate::link_hud::WaterfallHud::summarise(&samples);
    let stress = state.waterfall.stress_snapshot();
    let route = &state.telemetry.route;
    let (bitrate_scale, fps_scale) = if route.is_capped_recovery() {
        (
            CAPPED_RECOVERY_MAX_MBPS * 1.5,
            CAPPED_RECOVERY_MAX_FPS * 1.5,
        )
    } else {
        (
            f64::from(state.telemetry.abr_target_kbps.max(1)) / 1000.0,
            120.0,
        )
    };
    let t = &state.telemetry;
    let caps_line = if route.is_capped_recovery() {
        format!(
            "Relay limits: {CAPPED_RECOVERY_MAX_MBPS:.1} Mbps · {CAPPED_RECOVERY_MAX_FPS:.0} fps"
        )
    } else {
        "Relay limits off".into()
    };
    let summary_line = if summary.samples == 0 {
        "Waiting for stream samples".into()
    } else {
        format!(
            "{} samples · {:.1} fps mean · {:.2} Mbps peak · {} idle · {} over cap",
            summary.samples,
            summary.fps_mean,
            summary.bitrate_peak_mbps,
            summary.idle_bins,
            summary.cap_breaches
        )
    };
    let rtt = match (summary.rtt_p50_ms, summary.rtt_p99_ms) {
        (Some(median), Some(tail)) => format!("RTT p50 {} · p99 {}", timing(median), timing(tail)),
        _ => "RTT unavailable".into(),
    };
    let drops = state
        .drop_events()
        .map_or_else(|| "unavailable".into(), |n| n.to_string());
    let recovery = if t.has_stats {
        format!(
            "FEC recovered {} · {}",
            t.fec_recovered,
            if t.needs_keyframe {
                "Waiting for keyframe"
            } else {
                "No keyframe pending"
            }
        )
    } else {
        "Recovery unavailable".into()
    };
    let recovery_line = format!("Drop events {drops} · {recovery}");
    let timing_line = format!(
        "GPU {} · Present {} · End-to-end latency unavailable",
        timing(t.gpu_ms),
        timing(t.present_ms)
    );
    fn sampled_ms(us: u32) -> f64 {
        if us == 0 {
            f64::NAN
        } else {
            f64::from(us) / 1000.0
        }
    }
    let breach_colors = if summary.samples == 0 || !route.is_capped_recovery() {
        p.neutral()
    } else if summary.cap_breaches == 0 {
        p.success()
    } else {
        p.warning()
    };
    let stage_colors = if stress.stage == StressStage::Idle {
        p.neutral()
    } else {
        p.danger()
    };

    let body = col()
        .w_full()
        .min_h(0.0)
        .max_h(210.0)
        .scroll(rune::ScrollSpec::default())
        .gap(METRICS.gap_sm)
        .child(
            text(format!(
                "{caps_line} · {} hides this panel",
                shift_shortcut("L")
            ))
            .font(p.mono_metric())
            .color(p.muted())
            .wrap()
            .w_full(),
        )
        .child(
            row()
                .gap(METRICS.gap_md)
                .flex_wrap()
                .child(waterfall_lane(
                    "Bitrate (Mbps)",
                    "waterfall-lane-bitrate",
                    &samples,
                    |s| f64::from(s.bitrate_kbps) / 1000.0,
                    bitrate_scale,
                    p.info().fg,
                    p,
                ))
                .child(waterfall_lane(
                    "Frames per second",
                    "waterfall-lane-fps",
                    &samples,
                    |s| f64::from(s.fps),
                    fps_scale,
                    p.success().fg,
                    p,
                )),
        )
        .child(
            row()
                .gap(METRICS.gap_md)
                .flex_wrap()
                .child(waterfall_lane(
                    &rtt,
                    "waterfall-lane-rtt",
                    &samples,
                    |s| sampled_ms(s.wire_rtt_us),
                    200.0,
                    p.muted(),
                    p,
                ))
                // Retain the fixture key while plotting measured decode time.
                .child(waterfall_lane(
                    &format!("Decode {}", timing(t.decode_ms)),
                    "waterfall-lane-total",
                    &samples,
                    |s| sampled_ms(s.decode_us),
                    20.0,
                    p.text(),
                    p,
                )),
        )
        .child(
            text(summary_line)
                .font(p.mono_metric())
                .color(p.text())
                .wrap()
                .w_full(),
        )
        .child(
            text(recovery_line)
                .key("viewer-recovery")
                .font(p.mono_metric())
                .color(p.text())
                .wrap()
                .w_full(),
        )
        .child(
            text(timing_line)
                .font(p.mono_metric())
                .color(p.muted())
                .wrap()
                .w_full(),
        );

    col()
        .key("waterfall-hud")
        .w_full()
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .padding(12.0)
        .gap(METRICS.gap_sm)
        .child(
            row()
                .w_full()
                .gap(METRICS.gap_sm)
                .items_center()
                .justify_between()
                .flex_wrap()
                .child(
                    row()
                        .gap(METRICS.gap_sm)
                        .items_center()
                        .flex_wrap()
                        .min_w(0.0)
                        .shrink()
                        .child(text("Link diagnostics").font(p.title()).color(p.text()))
                        .child(badge(
                            if summary.samples == 0 {
                                "Waiting for samples"
                            } else if !route.is_capped_recovery() {
                                "No relay limit"
                            } else if summary.cap_breaches == 0 {
                                "Within relay limits"
                            } else {
                                "Over relay limits"
                            },
                            breach_colors.fg,
                            breach_colors.bg,
                            p,
                        ))
                        .child(
                            badge(
                                &format!("Stress test: {}", stress.stage.as_str()),
                                stage_colors.fg,
                                stage_colors.bg,
                                p,
                            )
                            .key("stress-stage-badge"),
                        ),
                )
                .child(
                    Button::new("×")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState| {
                            s.waterfall.visible = false;
                            s.sync_diagnostics_ticker_mode();
                        })
                        .build(p.k)
                        .key("waterfall-hud-close")
                        .label("Close link diagnostics")
                        .help(format!("Close link diagnostics ({})", shift_shortcut("L"))),
                ),
        )
        .child(body)
        .child(stress_controls(stress.stage, p))
}

fn floating_hud_overlay(state: &ViewerState, p: Paint) -> El {
    let t = &state.telemetry;
    let status_colors = match state.status {
        ConnectionStatus::Live => p.success(),
        ConnectionStatus::IdleSkipping => p.info(),
        ConnectionStatus::Degraded | ConnectionStatus::Reconnecting => p.warning(),
        ConnectionStatus::Waiting => p.info(),
        ConnectionStatus::Disconnected => p.neutral(),
    };
    let zc_label = if t.frames_rendered == 0 {
        "Waiting for first frame"
    } else if t.zero_copy {
        "Zero-copy GPU"
    } else {
        "GPU upload"
    };
    let zc_colors = if t.zero_copy {
        p.success()
    } else {
        p.warning()
    };

    let metrics_line = if t.has_stats {
        format!(
            "{}×{} · {:.0} fps · {:.2} Mbps · Decode {} · GPU {} · Present {} · FEC recovered {} · Input events {}",
            t.width,
            t.height,
            t.fps,
            t.bitrate_mbps,
            timing(t.decode_ms),
            timing(t.gpu_ms),
            timing(t.present_ms),
            t.fec_recovered,
            state.input_events_sent
        )
    } else {
        "Waiting for stream statistics".into()
    };

    row()
        .key("hud-bar")
        .inert()
        .w_full()
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .px(12.0)
        .py(8.0)
        .gap(METRICS.gap_sm)
        .items_center()
        .flex_wrap()
        .child(badge(
            state.status.label(),
            status_colors.fg,
            status_colors.bg,
            p,
        ))
        .child(badge(zc_label, zc_colors.fg, zc_colors.bg, p))
        .child(
            col()
                .min_w(0.0)
                .shrink()
                .gap(2.0)
                .child(
                    text(format!(
                        "{} · {} · {}",
                        t.peer_label, t.codec_label, t.gpu_label
                    ))
                    .font(p.mono_metric())
                    .color(p.text())
                    .wrap()
                    .w_full(),
                )
                .child(
                    text(metrics_line)
                        .font(p.mono_metric())
                        .color(p.muted())
                        .wrap()
                        .w_full(),
                ),
        )
}

/// Subtle top-centre 2.2 s HUD pill shown when entering/exiting Tier 2 or Tier 3 capture.
fn capture_hud_pill(state: &ViewerState, p: Paint) -> Option<El> {
    let (msg, _) = state.capture_hud_message?;
    let accent = if state.capture.is_pointer_locked() {
        p.info()
    } else if state.capture.is_captured() {
        p.success()
    } else {
        p.neutral()
    };
    Some(
        row()
            .inert()
            .absolute(0.0, 14.0)
            .w_full()
            .justify_center()
            .child(
                el().key("viewer-capture-hud-pill")
                    .inert()
                    .fill(p.bg_panel())
                    .border(1.0, accent.fg)
                    .radius(999.0)
                    .px(14.0)
                    .py(6.0)
                    .child(text(msg).font(p.mono_metric()).color(p.text())),
            ),
    )
}

/// Formatted progress text and target `transfer_id` for the active outgoing `PIFS` transfer pill.
fn format_transfer_progress_label(state: &ViewerState) -> Option<(u64, String)> {
    let (&transfer_id, transfer) = state.file_drop.inflight_transfers.iter().next()?;
    let mut label = if transfer.total_bytes > 0 {
        let done = format_byte_count(transfer.bytes_transferred);
        let total = format_byte_count(transfer.total_bytes);
        if transfer.bytes_per_sec > 0 {
            format!(
                "Sending {done} / {total} ({}/s)",
                format_byte_count(transfer.bytes_per_sec)
            )
        } else {
            format!("Sending {done} / {total}")
        }
    } else if transfer.total_files > 0 {
        format!(
            "Sending {}/{} files",
            transfer.files_completed, transfer.total_files
        )
    } else {
        "Preparing transfer...".to_owned()
    };
    let extra = state.file_drop.inflight_transfers.len().saturating_sub(1);
    if extra > 0 {
        label.push_str(&format!(" (+{extra} more)"));
    }
    Some((transfer_id, label))
}

/// Top-right live transfer progress pill with a local Cancel action.
fn file_drop_progress_pill(state: &ViewerState, p: Paint) -> Option<El> {
    let (transfer_id, label) = format_transfer_progress_label(state)?;
    let accent = p.info();
    Some(
        row()
            .key("viewer-transfer-progress-pill")
            .role("status")
            .items_center()
            .gap(METRICS.gap_sm)
            .fill(p.bg_panel())
            .border(1.0, accent.fg)
            .radius(999.0)
            .pl(12.0)
            .pr(6.0)
            .py(4.0)
            .child(
                text(label)
                    .role("status")
                    .font(p.mono_metric())
                    .color(p.text()),
            )
            .child(
                Button::new("Cancel")
                    .variant(ButtonVariant::Neutral)
                    .on_press(move |s: &mut ViewerState| {
                        let _ = s.cancel_active_file_drop(transfer_id);
                    })
                    .build(p.k)
                    .key("viewer-transfer-cancel-btn"),
            ),
    )
}

/// Label text for the active Rung 2 on-demand `PIFS` share pill, if any mount is active.
fn file_drop_lazy_mount_pill_label(state: &ViewerState) -> Option<String> {
    let count = state.file_drop.active_lazy_mounts;
    if count == 0 {
        return None;
    }
    let confirmed = state.file_drop.confirmed_lazy_mount_ids.len().min(count);
    Some(if confirmed == 0 {
        format!("Sharing {count} on demand")
    } else if confirmed == count {
        format!("Mounted {count}")
    } else {
        format!("Sharing {count} on demand ({confirmed} mounted)")
    })
}

/// Non-intrusive clickable top-right pill shown while Rung 2 on-demand `PIFS` shares are active.
fn file_drop_lazy_mount_pill(state: &ViewerState, p: Paint) -> Option<El> {
    let label = file_drop_lazy_mount_pill_label(state)?;
    let accent = p.info();
    Some(
        row()
            .key("viewer-lazy-mount-pill")
            .cursor(Cursor::Pointer)
            .items_center()
            .gap(METRICS.gap_xs)
            .fill(p.bg_panel())
            .border(1.0, accent.fg)
            .radius(999.0)
            .px(12.0)
            .py(5.0)
            .on_press(|s: &mut ViewerState| {
                s.toggle_lazy_mount_popover();
            })
            .child(
                text(label)
                    .role("status")
                    .font(p.mono_metric())
                    .color(p.text()),
            ),
    )
}

/// Interactive mount-manager popover listing active Rung 2 shares with per-mount Unmount actions.
fn file_drop_lazy_mount_popover(state: &ViewerState, p: Paint) -> Option<El> {
    if !state.file_drop.mount_popover_open || state.file_drop.active_mounts.is_empty() {
        return None;
    }
    let accent = p.info();
    let mut panel = col()
        .key("viewer-lazy-mount-popover")
        .min_w(260.0)
        .max_w(380.0)
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .px(10.0)
        .py(10.0)
        .gap(METRICS.gap_xs)
        .child(
            text("Active on-demand shares")
                .font(p.body_strong())
                .color(p.text()),
        );
    for (&transfer_id, mount) in &state.file_drop.active_mounts {
        let badge = if mount.mount_confirmed {
            "Mounted"
        } else {
            "Sharing"
        };
        let meta = format!(
            "{} · {} · {badge}",
            format_entry_count(mount.total_entries),
            format_byte_count(mount.total_bytes),
        );
        let entry_row = row()
            .key(format!("viewer-lazy-mount-row-{transfer_id}"))
            .w_full()
            .items_center()
            .justify_between()
            .gap(METRICS.gap_sm)
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(text(mount.label.clone()).font(p.body()).color(p.text()))
                    .child(
                        text(meta)
                            .font(p.mono_metric())
                            .color(if mount.mount_confirmed {
                                accent.fg
                            } else {
                                p.muted()
                            }),
                    ),
            )
            .child(
                Button::new("Unmount")
                    .variant(ButtonVariant::Neutral)
                    .on_press(move |s: &mut ViewerState| {
                        let _ = s.unmount_active_lazy_mount(transfer_id);
                    })
                    .build(p.k)
                    .key(format!("viewer-lazy-unmount-{transfer_id}")),
            );
        panel = panel.child(entry_row);
    }
    Some(panel)
}

/// Top-right stack of interactive `PIFS` transfer progress, lazy-mount pill, and mount-manager
/// popover mounted as a sibling of `viewer-capture` so clicks never bubble to the remote host.
fn file_drop_controls_overlay(state: &ViewerState, p: Paint) -> Option<El> {
    let progress_pill = file_drop_progress_pill(state, p);
    let lazy_pill = file_drop_lazy_mount_pill(state, p);
    let popover = file_drop_lazy_mount_popover(state, p);
    if progress_pill.is_none() && lazy_pill.is_none() && popover.is_none() {
        return None;
    }
    let mut stack = col().items_end().gap(METRICS.gap_xs);
    if let Some(pill) = progress_pill {
        stack = stack.child(pill);
    }
    if let Some(pill) = lazy_pill {
        stack = stack.child(pill);
    }
    if let Some(pop) = popover {
        stack = stack.child(pop);
    }
    Some(
        row()
            .absolute(0.0, 14.0)
            .w_full()
            .justify_end()
            .px(14.0)
            .child(stack),
    )
}

/// Fitted-video drop zone overlay shown while an OS file drag hovers `"viewer-capture"`.
fn file_drop_overlay(state: &ViewerState, p: Paint) -> Option<El> {
    let hover = state.file_drop.hover?;
    let (accepted, pill_text) = match hover.decision {
        FileDropDecision::Allowed { .. } => {
            let peer = state.file_drop_peer_label();
            let msg = if hover.file_count <= 1 {
                format!("Drop to send to {peer}")
            } else {
                format!("Drop {} files to send to {peer}", hover.file_count)
            };
            (true, msg)
        }
        FileDropDecision::Blocked(reason) => (false, reason.to_owned()),
    };
    let accent = if accepted { p.info() } else { p.warning() };
    let [vw, vh] = state.viewport_size;
    let r = fit_rect(vw, vh, state.telemetry.width, state.telemetry.height);
    let (rx, ry, rw, rh) = if r.w > 1.0 && r.h > 1.0 {
        (r.x, r.y, r.w, r.h)
    } else {
        (0.0, 0.0, vw, vh)
    };
    let mut ring = col()
        .key("viewer-file-drop-overlay")
        .inert()
        .absolute(rx, ry)
        .border(2.0, accent.border)
        .fill(accent.bg.alpha(0.14))
        .radius(if accepted { 6.0 } else { 4.0 })
        .items_center()
        .justify_center()
        .child(
            el().key("viewer-file-drop-pill")
                .inert()
                .fill(p.bg_panel())
                .border(1.0, accent.fg)
                .radius(999.0)
                .px(14.0)
                .py(6.0)
                .child(
                    text(pill_text)
                        .role("status")
                        .font(p.mono_metric())
                        .color(p.text()),
                ),
        );
    if rw > 0.0 && rh > 0.0 {
        ring = ring.size(rw, rh);
    }
    Some(ring)
}

/// Hardware cursor glyph over the video (mounted only in `ViewOnly`, paused, or physical host
/// mouse takeover — never alongside a visible local OS cursor inside `fit_rect`).
///
/// The view draws only its shape; its position is `ViewerState::cursor_offset`, a `Live` value
/// bound with `El::live_offset`, so `PICR` moves redraw it without re-running the view.
fn hardware_cursor_overlay(state: &ViewerState, p: Paint) -> Option<El> {
    if !state.viewer_cursor_decision().mount_remote_overlay {
        return None;
    }
    let halo = rune::Color::BLACK;
    let crisp_fg = rune::Color::WHITE;
    let inner = match state.cursor.shape {
        CursorShape::IBeam => col()
            .size(10.0, 20.0)
            .items_center()
            .justify_between()
            .child(
                el().size(10.0, 3.0)
                    .radius(1.0)
                    .fill(crisp_fg)
                    .border(1.0, halo),
            )
            .child(
                el().size(3.0, 14.0)
                    .radius(1.0)
                    .fill(p.info().fg)
                    .border(1.0, halo),
            )
            .child(
                el().size(10.0, 3.0)
                    .radius(1.0)
                    .fill(crisp_fg)
                    .border(1.0, halo),
            ),
        CursorShape::Crosshair => el()
            .size(18.0, 18.0)
            .child(
                el().absolute(0.0, 7.5)
                    .size(18.0, 3.0)
                    .radius(1.0)
                    .fill(crisp_fg)
                    .border(1.0, halo),
            )
            .child(
                el().absolute(7.5, 0.0)
                    .size(3.0, 18.0)
                    .radius(1.0)
                    .fill(crisp_fg)
                    .border(1.0, halo),
            )
            .child(
                el().absolute(6.0, 6.0)
                    .size(6.0, 6.0)
                    .radius(3.0)
                    .fill(p.success().fg)
                    .border(1.0, halo),
            ),
        CursorShape::ResizeLeftRight => el()
            .size(20.0, 8.0)
            .radius(4.0)
            .fill(p.info().fg)
            .border(1.5, halo)
            .child(
                el().absolute(3.0, 2.0)
                    .size(14.0, 2.0)
                    .radius(1.0)
                    .fill(crisp_fg),
            ),
        CursorShape::ResizeUpDown => el()
            .size(8.0, 20.0)
            .radius(4.0)
            .fill(p.info().fg)
            .border(1.5, halo)
            .child(
                el().absolute(2.0, 3.0)
                    .size(2.0, 14.0)
                    .radius(1.0)
                    .fill(crisp_fg),
            ),
        CursorShape::PointingHand | CursorShape::OpenHand | CursorShape::ClosedHand => el()
            .size(16.0, 16.0)
            .radius(5.0)
            .fill(crisp_fg)
            .border(2.0, halo)
            .child(
                el().absolute(3.0, 3.0)
                    .size(6.0, 6.0)
                    .radius(3.0)
                    .fill(p.info().fg),
            ),
        CursorShape::NotAllowed => el()
            .size(16.0, 16.0)
            .radius(8.0)
            .fill(p.danger().fg)
            .border(2.0, halo)
            .child(
                el().absolute(3.0, 5.0)
                    .size(6.0, 2.0)
                    .radius(1.0)
                    .fill(crisp_fg),
            ),
        CursorShape::Wait => el()
            .size(16.0, 16.0)
            .radius(8.0)
            .fill(p.warning().fg)
            .border(2.0, halo)
            .child(
                el().absolute(4.0, 4.0)
                    .size(4.0, 4.0)
                    .radius(2.0)
                    .fill(crisp_fg),
            ),
        _ => el()
            .size(15.0, 15.0)
            .radius(4.0)
            .fill(crisp_fg)
            .border(2.0, halo)
            .child(
                el().absolute(2.0, 2.0)
                    .size(7.0, 7.0)
                    .radius(2.0)
                    .fill(p.success().fg),
            ),
    };
    Some(
        inner
            .key("hardware-cursor-overlay")
            .inert()
            .absolute(0.0, 0.0)
            .live_offset(&state.cursor_offset),
    )
}

/// A diagnostic shortcut the focused viewer canvas keeps for itself. Its key never reaches
/// the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalShortcut {
    ToggleHud,
    ToggleWaterfall,
    /// `r` / `n` / `k` / `x` / `e`, as [`apply_stress_hotkey`] takes them.
    Stress(char),
    DumpFlightRecorder,
}

/// The local shortcut on `key` with `mods` held: `Cmd` (macOS) or `Ctrl` (elsewhere) with `I`,
/// or with `Shift` and one of `L`, `R`, `N`, `K`, `X`, `E`, `D`.
fn local_shortcut(key: PhysicalKeyCode, mods: Mods) -> Option<LocalShortcut> {
    let local_mod = if cfg!(target_os = "macos") {
        mods.cmd
    } else {
        mods.ctrl
    };
    if !local_mod {
        return None;
    }
    if key == PhysicalKeyCode::KeyI {
        return Some(LocalShortcut::ToggleHud);
    }
    if !mods.shift {
        return None;
    }
    match key {
        PhysicalKeyCode::KeyL => Some(LocalShortcut::ToggleWaterfall),
        PhysicalKeyCode::KeyR => Some(LocalShortcut::Stress('r')),
        PhysicalKeyCode::KeyN => Some(LocalShortcut::Stress('n')),
        PhysicalKeyCode::KeyK => Some(LocalShortcut::Stress('k')),
        PhysicalKeyCode::KeyX => Some(LocalShortcut::Stress('x')),
        PhysicalKeyCode::KeyE => Some(LocalShortcut::Stress('e')),
        PhysicalKeyCode::KeyD => Some(LocalShortcut::DumpFlightRecorder),
        _ => None,
    }
}

fn apply_local_shortcut(state: &mut ViewerState, shortcut: LocalShortcut) {
    match shortcut {
        LocalShortcut::ToggleHud => {
            state.show_hud = !state.show_hud;
            state.sync_diagnostics_ticker_mode();
            state.sync_input_events_sent();
        }
        LocalShortcut::ToggleWaterfall => {
            state.waterfall.toggle();
            state.sync_diagnostics_ticker_mode();
        }
        LocalShortcut::Stress(key) => {
            let _ = apply_stress_hotkey(state, key);
        }
        LocalShortcut::DumpFlightRecorder => {
            let _ = state.dump_flight_recorder("manual_hotkey");
        }
    }
}

fn handle_viewer_physical_input(state: &mut ViewerState, ev: &PhysicalInput, tx: &mut Tx) -> bool {
    match ev {
        PhysicalInput::Key {
            key,
            pressed,
            mods,
            repeat,
            ..
        } => {
            let super_or_cmd = has_super_or_mac_cmd(*mods);
            // Universal release chord (`⌃⌥Esc` / `⌃⌥⇧Esc`): NEVER forwarded to the remote host.
            if is_release_chord(
                mods.ctrl,
                mods.alt,
                super_or_cmd,
                *key == PhysicalKeyCode::Escape,
            ) {
                if *pressed && !*repeat {
                    state.consume_key(*key);
                    state.release_capture(Some(tx), plugged_in_media::now_monotonic_us());
                } else {
                    if !*pressed {
                        state.release_consumed_key(*key);
                    }
                    tx.live_only();
                }
                return true;
            }

            // Tier 2 (`⌃⌥K`) and Tier 3 (`⌃⌥M`) capture toggles: act locally and never forward.
            if *pressed && !*repeat && mods.ctrl && mods.alt && !super_or_cmd {
                if *key == PhysicalKeyCode::KeyK {
                    state.consume_key(*key);
                    if state.capture.tier() == CaptureTier::Uncaptured {
                        state.release_for_local_shortcut();
                    }
                    let changed =
                        state.toggle_keyboard_capture(tx, plugged_in_media::now_monotonic_us());
                    if !changed {
                        tx.live_only();
                    }
                    return true;
                }
                if *key == PhysicalKeyCode::KeyM {
                    state.consume_key(*key);
                    if !state.capture.is_pointer_locked() {
                        state.release_for_local_shortcut();
                    }
                    let changed =
                        state.toggle_pointer_lock(tx, plugged_in_media::now_monotonic_us());
                    if !changed {
                        tx.live_only();
                    }
                    return true;
                }
            }

            // Who gets a key is decided on its first press and holds until the key comes up.
            // The modifiers can change while it repeats: letting go of Cmd/Ctrl must not
            // turn the repeats of a shortcut key into typing on the host, and pressing
            // Cmd/Ctrl must not turn the repeats of a typed key into a shortcut.
            // While Tier 2/3 capture is active, all local diagnostic shortcuts are suppressed so
            // they pass straight through to the remote host.
            if *pressed && !*repeat {
                if !state.capture.is_captured()
                    && let Some(shortcut) = local_shortcut(*key, *mods)
                {
                    state.consume_key(*key);
                    // The shortcut's modifiers went to the host when they were pressed.
                    // Release them before acting, so the host is not left with
                    // Cmd/Ctrl/Shift down and no key to go with them.
                    state.release_for_local_shortcut();
                    apply_local_shortcut(state, shortcut);
                    return true;
                }
                // A new press with no shortcut on it belongs to the host, even when the
                // release of an earlier shortcut on this key was never seen.
                state.release_consumed_key(*key);
            } else if (*pressed && state.key_consumed(*key))
                || (!*pressed && state.release_consumed_key(*key))
            {
                // A repeat or the release of a key a shortcut took. The host never saw it
                // go down.
                tx.live_only();
                return true;
            }
            if state.status.blocks_input() {
                // Reconnecting or disconnected: the key stays here. Whatever the host held
                // was released when the session went away.
                tx.live_only();
                return true;
            }
            if *pressed && is_typing_physical_key(*key) && !mods.ctrl && !mods.alt && !super_or_cmd
            {
                state
                    .auto_lock
                    .on_typing_key_down(plugged_in_media::now_monotonic_us());
            }
            if let Some(hid_code) = keycode_to_hid(*key) {
                // Route every physical HID edge through `KeyTranslator` before `forward_key` so
                // `ViewerKeyTracker` and `PIKS` remain authoritative in translated HID space.
                state.forward_physical_key(hid_code, *pressed);
                tx.live_only();
                return true;
            }
            false
        }
        PhysicalInput::FocusLost => {
            // Safety invariant: always exit capture and send an ungated redundant ReleaseAll burst
            // on FocusLost!
            let had_capture = state.capture.is_captured();
            state.on_keyboard_lost();
            state.flush_pointer_mode(tx);
            if !had_capture {
                tx.live_only();
            }
            true
        }
        PhysicalInput::Modifiers(mods) => {
            // The snapshot is the only word on a modifier whose `KeyUp` was lost. Others may
            // want it too, so it is not consumed.
            state.reconcile_modifiers(*mods);
            false
        }
    }
}

/// Primary-button gesture on the viewer canvas.
fn handle_viewer_drag(state: &mut ViewerState, d: &Drag) {
    match d.phase {
        // Reconnecting, disconnected, or Tier 3 pointer lock (buttons flow via raw pointer / RT tap):
        // no press and no position reaches the host through element drag.
        Phase::Down if state.status.blocks_input() || state.capture.is_pointer_locked() => {}
        Phase::Down => {
            // The host cursor goes under the press first, then the button goes down. A press
            // can arrive with no pointer move before it (the click that activates the window).
            // A press on the letterbox bars has no host position and is not forwarded.
            if let Some((_, _, ax, ay)) = local_to_stream_norm(
                d.x,
                d.y,
                state.viewport_size[0],
                state.viewport_size[1],
                state.telemetry.width,
                state.telemetry.height,
            ) {
                state.auto_lock.on_pointer_click_in_video();
                state.send_input_kind(InputKind::MouseAbs, 0, i32::from(ax), i32::from(ay));
                state.forward_button(true);
            }
        }
        // Up also ends a cancelled gesture (the window lost focus, the pointer was taken
        // away), so the button the host holds always comes up.
        Phase::Up => {
            state.forward_button(false);
        }
        Phase::Move => {}
    }
}

/// Waiting-state explanation: authorized seat custody in production, or the explicit harness
/// listener when `--listen` / `--host` opted into one.
fn waiting_detail(state: &ViewerState) -> String {
    if let Some(viewer) = &state.seat_viewer {
        let scope = if viewer.interactive {
            "interactive"
        } else {
            "view-only"
        };
        return format!(
            "Connecting to {}'s screen ({scope}, session {}) over a pinned QUIC link.",
            viewer.host_label, viewer.session_id
        );
    }
    match &state.listen_addr {
        Some(addr) => format!(
            "Test harness: listening on {addr} for a shared screen. To share this computer's screen instead, use the controls below."
        ),
        None => "Waiting for a screen session approved by plugged-in-agent. No network listener is open.".to_owned(),
    }
}

/// Banner headline while reconnecting. The attempt counter is shown only when the recovery
/// knows how many attempts it will make.
fn reconnecting_headline(reconnect: &ReconnectUiState) -> String {
    if reconnect.max_attempts > 0 {
        format!(
            "Reconnecting (attempt {} / {})",
            reconnect.attempt, reconnect.max_attempts
        )
    } else {
        "Reconnecting".to_owned()
    }
}

/// Second line of the reconnecting banner: why, and when the next attempt runs.
fn reconnecting_detail(reconnect: &ReconnectUiState) -> Option<String> {
    let reason = reconnect
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    let retry = reconnect
        .next_retry_ms
        .map(|ms| format!("next attempt in {:.1} s", ms as f64 / 1000.0));
    match (reason, retry) {
        (Some(reason), Some(retry)) => Some(format!("{reason} · {retry}")),
        (Some(reason), None) => Some(reason.to_owned()),
        (None, retry) => retry,
    }
}

/// Who the disconnect card says was lost.
fn disconnect_card_peer(reconnect: &ReconnectUiState) -> String {
    match (
        reconnect.last_peer_label.as_deref(),
        reconnect.last_peer_addr,
    ) {
        (Some(label), Some(addr))
            if label != addr.to_string()
                && !label
                    .parse::<std::net::SocketAddr>()
                    .is_ok_and(|la| la.ip() == addr.ip()) =>
        {
            format!("{label} ({addr})")
        }
        (Some(label), _) => label.to_owned(),
        (None, Some(addr)) => addr.to_string(),
        (None, None) => "the remote peer".to_owned(),
    }
}

/// Why the disconnect card says the session ended. Never empty.
fn disconnect_card_reason(reconnect: &ReconnectUiState) -> &str {
    reconnect
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or(if reconnect.in_flight {
            "Asking the signaling coordinator for fresh authorization."
        } else {
            "The screen session ended."
        })
}

/// `Reconnecting (attempt X / Y)` banner with the reason, while the session is being
/// re-established. Input is paused for as long as it shows.
fn reconnecting_banner(state: &ViewerState, p: Paint) -> Option<El> {
    if state.status != ConnectionStatus::Reconnecting {
        return None;
    }
    let colors = p.warning();
    Some(
        row()
            .key("viewer-reconnecting-banner")
            .role("status")
            .live_region(rune::LiveRegion::Polite)
            .w_full()
            .items_center()
            .flex_wrap()
            .fill(colors.bg)
            .border(1.0, colors.fg)
            .radius(METRICS.radius)
            .px(METRICS.pad_card)
            .py(6.0)
            .gap(METRICS.gap_sm)
            .child(
                text(reconnecting_headline(&state.reconnect))
                    .font(p.body_strong())
                    .color(colors.fg),
            )
            .child(
                text(
                    reconnecting_detail(&state.reconnect)
                        .unwrap_or_else(|| "Input is paused until the session is back.".to_owned()),
                )
                .font(p.body())
                .color(p.text())
                .wrap()
                .grow(1.0),
            ),
    )
}

/// `Relayed · Low-Bandwidth` banner on the viewer while `CappedRecovery` clamps the stream.
fn relay_cap_banner(route: &LinkRoute, p: Paint) -> Option<El> {
    let label = route.cap_banner()?;
    let colors = p.warning();
    Some(
        row()
            .key("viewer-relay-cap-banner")
            .role("status")
            .live_region(rune::LiveRegion::Polite)
            .w_full()
            .items_center()
            .fill(colors.bg)
            .border(1.0, colors.fg)
            .radius(METRICS.radius)
            .px(METRICS.pad_card)
            .py(6.0)
            .child(text(label).font(p.body()).color(colors.fg).wrap().grow(1.0)),
    )
}

/// The viewer after its session was lost: who it was with, why it ended, a Reconnect button
/// and a Dismiss button. No canvas is mounted, so nothing can be forwarded to the host.
fn disconnected_view(state: &ViewerState, p: Paint) -> El {
    let reconnect = &state.reconnect;
    let in_flight = reconnect.in_flight;
    let card = col()
        .key("viewer-disconnect-card")
        .w_full()
        .max_w(560.0)
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_sm)
        .child(
            text(format!(
                "Screen session with {} ended",
                disconnect_card_peer(reconnect)
            ))
            .font(p.title())
            .color(p.text())
            .wrap()
            .w_full(),
        )
        .child(
            text(disconnect_card_reason(reconnect))
                .key("viewer-disconnect-reason")
                .role("status")
                .live_region(rune::LiveRegion::Polite)
                .font(p.body())
                .color(p.muted())
                .wrap()
                .w_full(),
        )
        .child(
            row()
                .gap(METRICS.gap_sm)
                .items_center()
                .flex_wrap()
                .child(
                    Button::new(if in_flight {
                        "Reconnecting…"
                    } else {
                        "Reconnect"
                    })
                    .variant(ButtonVariant::Contrast)
                    .disabled(in_flight || !reconnect.can_manual_reconnect)
                    .on_press(|s: &mut ViewerState| {
                        s.request_manual_reconnect();
                    })
                    .build(p.k)
                    .key("viewer-reconnect-button"),
                )
                .child(
                    Button::new("Dismiss")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState| {
                            s.dismiss_disconnect();
                        })
                        .build(p.k)
                        .key("viewer-disconnect-dismiss"),
                )
                .child(
                    Button::new("Copy summary")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState, tx: &mut Tx| {
                            tx.copy(s.redacted_attempt_summary());
                            s.notice = Some("Copied redacted attempt summary.".into());
                        })
                        .build(p.k)
                        .key("viewer-disconnect-copy-summary")
                        .label("Copy a redacted screen attempt summary"),
                ),
        );

    col()
        .key("viewer-disconnected")
        .w_full()
        .grow(1.0)
        .items_center()
        .justify_center()
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_md)
        .children(reconnecting_banner(state, p))
        .child(card)
}

fn seat_mode_sharing_card(state: &ViewerState, p: Paint) -> El {
    let detail = if state.seat_agent_connected {
        "Screen sharing is managed by plugged-in-agent. Start a share from Somewhere or accept an incoming viewer there."
    } else {
        "Screen sharing runs through plugged-in-agent. Start the agent first, then open Peers & Link to check status."
    };
    col()
        .key("seat-mode-sharing-card")
        .w_full()
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .child(
            text("Screen sharing runs through plugged-in-agent")
                .font(p.title())
                .color(p.text()),
        )
        .child(text(detail).font(p.body()).color(p.muted()).wrap().w_full())
        .child(
            row().gap(METRICS.gap_sm).items_center().flex_wrap().child(
                Button::new("Open Peers & Link")
                    .variant(ButtonVariant::Neutral)
                    .on_press(|s: &mut ViewerState| {
                        s.set_tab(ShellTab::Peers);
                    })
                    .build(p.k)
                    .key("waiting-open-peers"),
            ),
        )
}

fn viewer_view(state: &ViewerState, p: Paint, immersive: bool) -> El {
    if state.shows_disconnect_card() {
        return disconnected_view(state, p);
    }
    if state.status == ConnectionStatus::Waiting {
        let sharing_card = if state.is_production_seat_mode() {
            seat_mode_sharing_card(state, p)
        } else {
            share_host_controls_card(state, p)
        };
        return col()
            .key("viewer-waiting")
            .w_full()
            .grow(1.0)
            .fill(p.bg_subtle())
            .border(1.0, p.border())
            .radius(METRICS.radius)
            .padding(METRICS.pad_outer)
            .gap(METRICS.gap_md)
            .child(
                text("Waiting for a screen to view")
                    .font(p.title())
                    .color(p.text()),
            )
            .child(
                text(waiting_detail(state))
                    .role("status")
                    .live_region(rune::LiveRegion::Polite)
                    .font(p.body())
                    .color(p.muted())
                    .wrap()
                    .w_full(),
            )
            .child(sharing_card)
            .child(
                row().items_center().gap(METRICS.gap_sm).child(
                    Button::new("Copy summary")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState, tx: &mut Tx| {
                            tx.copy(s.redacted_attempt_summary());
                            s.notice = Some("Copied redacted attempt summary.".into());
                        })
                        .build(p.k)
                        .key("viewer-waiting-copy-summary")
                        .label("Copy a redacted screen attempt summary"),
                ),
            )
            .child(
                text(shortcut_summary(!state.is_production_seat_mode()))
                    .key("viewer-shortcuts")
                    .font(p.mono_metric())
                    .color(p.muted())
                    .wrap()
                    .w_full(),
            );
    }

    let cursor_decision = state.viewer_cursor_decision();
    let mut surface_box = el()
        .key("viewer-capture")
        .w_full()
        .grow(1.0)
        .cursor(canvas_cursor_to_rune(cursor_decision.canvas_cursor));
    surface_box = if immersive {
        surface_box.fill(rune::Color::BLACK).clip_rounded(0.0)
    } else {
        surface_box
            .fill(p.bg_subtle())
            .border(1.0, p.border())
            .radius(METRICS.radius)
            .clip_rounded(METRICS.radius)
    };
    surface_box = surface_box
        .focusable(true)
        .on_layout_tx(|s: &mut ViewerState, rect: [f32; 4], tx: &mut Tx| {
            s.set_viewport_size([rect[2], rect[3]]);
            tx.live_only();
        })
        .on_physical_input(handle_viewer_physical_input)
        .on_pointer_move_local(|s: &mut ViewerState, pe: PointerEvent, tx: &mut Tx| {
            if s.status.blocks_input() || s.capture.is_pointer_locked() {
                // Reconnecting, disconnected, or Tier 3 FPS pointer lock (relative deltas flow via
                // `MouseAccum`): do not emit `MouseAbs` or predict an overlay cursor here.
                tx.live_only();
                return;
            }
            let render_before = s.viewer_cursor_render_key();
            if let Some((nx, ny, ax, ay)) = local_to_stream_norm(
                pe.x,
                pe.y,
                s.viewport_size[0],
                s.viewport_size[1],
                s.telemetry.width,
                s.telemetry.height,
            ) {
                s.pointer_in_video_rect = true;
                if s.input_forwarding {
                    // Also arms the reconciliation that hands the cursor back to the remote
                    // position once the pointer rests, and reclaims control from host takeover.
                    s.apply_local_pointer(nx, ny, plugged_in_media::now_monotonic_us());
                }
                s.send_input_kind(InputKind::MouseAbs, 0, i32::from(ax), i32::from(ay));
            } else {
                s.pointer_in_video_rect = false;
            }
            // `send_input_kind` updates the atomic live counter without mutating the HUD snapshot
            // (synced on the 250 ms `on_stats` tick), so pointer motion stays zero-rebuild even
            // when `show_hud == true` unless the resolved cursor or overlay mount state flips.
            if s.viewer_cursor_render_key() == render_before {
                tx.live_only();
            }
        })
        .on_hover_change(|s: &mut ViewerState, hovered: bool, tx: &mut Tx| {
            if !hovered && s.pointer_in_video_rect {
                let render_before = s.viewer_cursor_render_key();
                s.pointer_in_video_rect = false;
                if s.viewer_cursor_render_key() == render_before {
                    tx.live_only();
                }
            } else {
                tx.live_only();
            }
        })
        .on_drag(|s: &mut ViewerState, d: &mut Drag, tx: &mut Tx| {
            handle_viewer_drag(s, d);
            tx.live_only();
        })
        .accepts_drag(|s: &ViewerState, paths| {
            !paths.is_empty() && s.evaluate_file_drop_gate().is_none()
        })
        .drop_feedback(|s: &ViewerState, info| {
            match s.evaluate_file_drop(info.paths(), info.point().map(|p| (p.x, p.y))) {
                FileDropDecision::Allowed { .. } => DropFeedback::copy(),
                FileDropDecision::Blocked(_) => DropFeedback::none(),
            }
        })
        .on_drop_hover(|s: &mut ViewerState, over: bool, tx: &mut Tx| {
            let changed = if over {
                let paths = tx.drag_paths().unwrap_or(&[]);
                let pt = tx.drop_point().map(|p| (p.x, p.y));
                s.update_file_drop_hover(paths, pt)
            } else {
                s.clear_file_drop_hover()
            };
            if !changed {
                tx.live_only();
            }
        })
        .on_drop_move(|s: &mut ViewerState, pe: PointerEvent, tx: &mut Tx| {
            let paths = tx.drag_paths().unwrap_or(&[]);
            if !s.update_file_drop_hover(paths, Some((pe.x, pe.y))) {
                tx.live_only();
            }
        })
        .on_drop_rejected_hover(|s: &mut ViewerState, over: bool, tx: &mut Tx| {
            let changed = if over {
                let paths = tx.drag_paths().unwrap_or(&[]);
                let pt = tx.drop_point().map(|p| (p.x, p.y));
                s.update_file_drop_hover(paths, pt)
            } else {
                s.clear_file_drop_hover()
            };
            if !changed {
                tx.live_only();
            }
        })
        .on_drop_files(|s: &mut ViewerState, paths: &[PathBuf], tx: &mut Tx| {
            let _ = s.submit_file_drop(paths, tx.drop_point().map(|p| (p.x, p.y)));
        })
        .on_drop_rejected(|s: &mut ViewerState, paths: &[PathBuf], tx: &mut Tx| {
            let _ = s.submit_file_drop(paths, tx.drop_point().map(|p| (p.x, p.y)));
        })
        .on_wheel(|s: &mut ViewerState, w: WheelEvent, tx: &mut Tx| {
            let phase = match w.phase {
                GesturePhase::Began => WheelGesturePhase::Began,
                GesturePhase::Moved => WheelGesturePhase::Moved,
                GesturePhase::Ended => WheelGesturePhase::Ended,
            };
            forward_wheel_input(
                s,
                WheelInput {
                    x: w.x,
                    y: w.y,
                    dx: w.dx,
                    dy: w.dy,
                    ticks: w.ticks,
                    precise: w.precise,
                    phase,
                    momentum: w.momentum,
                    cancelled: w.cancelled,
                    is_linux_viewer: cfg!(target_os = "linux"),
                },
                tx,
            )
        })
        .on_magnify(|s: &mut ViewerState, m: MagnifyEvent, tx: &mut Tx| {
            if m.wheel {
                if !s.input_gate_open() {
                    s.pinch_active = false;
                }
                return forward_wheel_input(s, magnify_wheel_to_wheel_input(m), tx);
            }
            if !s.input_gate_open() {
                s.pinch_active = false;
                tx.live_only();
                return true;
            }
            let outcome = encode_magnify_event(
                MagnifyInput {
                    x: m.x,
                    y: m.y,
                    delta: m.delta,
                    phase: m.phase,
                    cancelled: m.cancelled,
                    wheel: m.wheel,
                },
                s.viewport_size[0],
                s.viewport_size[1],
                s.telemetry.width,
                s.telemetry.height,
                s.last_synced_abs,
                s.pinch_active,
            );
            match outcome {
                PinchEncodeOutcome::Ignored => false,
                PinchEncodeOutcome::Handled {
                    actions,
                    count,
                    synced_abs,
                    next_pinch_active,
                } => {
                    let pointer_locked = s.capture.is_pointer_locked();
                    for action in actions.into_iter().take(count).flatten() {
                        match action {
                            PinchWireAction::MouseAbs { ax, ay } => {
                                if !pointer_locked {
                                    s.send_input_kind(
                                        InputKind::MouseAbs,
                                        0,
                                        i32::from(ax),
                                        i32::from(ay),
                                    );
                                }
                            }
                            PinchWireAction::GesturePinch {
                                packed_code,
                                scale_delta_q16,
                            } => {
                                s.send_input_kind(
                                    InputKind::GesturePinch,
                                    packed_code,
                                    scale_delta_q16,
                                    0,
                                );
                            }
                        }
                    }
                    if s.input_gate_open() {
                        s.pinch_active = next_pinch_active;
                        if !pointer_locked {
                            s.last_synced_abs = synced_abs;
                        }
                    }
                    tx.live_only();
                    true
                }
            }
        })
        .child(
            el().key("native-video-surface")
                .w_full()
                .h_full()
                .native_surface(&state.surface, SurfaceFit::Fit),
        );

    if cursor_decision.mount_remote_overlay
        && let Some(cursor_el) = hardware_cursor_overlay(state, p)
    {
        surface_box = surface_box.child(cursor_el);
    }

    if let Some(drop_el) = file_drop_overlay(state, p) {
        surface_box = surface_box.child(drop_el);
    }

    if let Some(pill) = capture_hud_pill(state, p) {
        surface_box = surface_box.child(pill);
    }

    let controls_overlay = file_drop_controls_overlay(state, p);

    if immersive {
        if let Some(overlay) = controls_overlay {
            return col()
                .key("viewer-picture")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(surface_box)
                .child(overlay);
        }
        return surface_box;
    }

    // Anchor the panels to the picture, below the wrapping toolbar and any banners.
    // Keep them siblings of the input target so panel clicks never bubble to the host.
    // Stacking HUD and Link Diagnostics inside one column guarantees they align on the
    // left edge and never overlap even when narrow viewports wrap the HUD text.
    let mut surface_box = col()
        .key("viewer-picture")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(surface_box);
    if state.show_hud || state.waterfall.visible {
        let mut overlay = col()
            .key("viewer-hud-overlay")
            .absolute(8.0, 8.0)
            .max_w(560.0)
            .gap(METRICS.gap_xs);
        if state.show_hud {
            overlay = overlay.child(floating_hud_overlay(state, p));
        }
        if state.waterfall.visible {
            overlay = overlay.child(waterfall_overlay(state, p));
        }
        surface_box = surface_box.child(overlay);
    }
    if let Some(overlay) = controls_overlay {
        surface_box = surface_box.child(overlay);
    }

    // Banners sit above the canvas, in the flow. The canvas keeps its key, so it keeps the
    // keyboard when one appears or goes.
    let banners: Vec<El> = reconnecting_banner(state, p)
        .into_iter()
        .chain(relay_cap_banner(&state.telemetry.route, p))
        .collect();
    if banners.is_empty() {
        return surface_box;
    }
    col()
        .key("viewer-stage")
        .w_full()
        .grow(1.0)
        .gap(METRICS.gap_sm)
        .children(banners)
        .child(surface_box)
}

/// Rune's `PINCH_WHEEL` divisor mapping pixel-precise Ctrl+scroll `dy` to `MagnifyEvent::delta`.
const RUNE_PINCH_WHEEL_DIVISOR: f32 = 200.0;

fn forward_wheel_input(s: &mut ViewerState, input: WheelInput, tx: &mut Tx) -> bool {
    if s.status.blocks_input() || (s.capture.is_pointer_locked() && s.is_rt_tap_streaming_pointer())
    {
        tx.live_only();
        return true;
    }
    let outcome = encode_wheel_event(
        input,
        s.viewport_size[0],
        s.viewport_size[1],
        s.telemetry.width,
        s.telemetry.height,
        s.last_synced_abs,
        WheelRouting {
            pass_through_letterbox: false,
        },
    );
    if let WheelEncodeOutcome::Handled {
        actions,
        count,
        synced_abs,
    } = outcome
    {
        for action in actions.into_iter().take(count).flatten() {
            match action {
                WheelWireAction::MouseAbs { ax, ay } => {
                    if !s.capture.is_pointer_locked() {
                        s.send_input_kind(InputKind::MouseAbs, 0, i32::from(ax), i32::from(ay));
                    }
                }
                WheelWireAction::ScrollContinuous {
                    packed_code,
                    dx,
                    dy,
                } => {
                    s.send_input_kind(InputKind::ScrollContinuous, packed_code, dx, dy);
                }
                WheelWireAction::ScrollDiscrete { dx, dy } => {
                    s.send_input_kind(InputKind::ScrollDiscrete, 0, dx, dy);
                }
            }
        }
        if s.input_gate_open() {
            s.last_synced_abs = synced_abs;
        }
    }
    tx.live_only();
    true
}

/// Converts a Ctrl+wheel `MagnifyEvent` (`m.wheel == true`) back into the matching [`WheelInput`]
/// so registering `.on_magnify` never swallows Linux/Windows Ctrl+wheel scrolling.
fn magnify_wheel_to_wheel_input(m: MagnifyEvent) -> WheelInput {
    let is_linux_viewer = cfg!(target_os = "linux");
    if let Some(ticks) = m.ticks {
        WheelInput {
            x: m.x,
            y: m.y,
            dx: 0.0,
            dy: 0.0,
            ticks: Some(ticks),
            precise: false,
            phase: WheelGesturePhase::Moved,
            momentum: false,
            cancelled: false,
            is_linux_viewer,
        }
    } else {
        WheelInput {
            x: m.x,
            y: m.y,
            dx: 0.0,
            dy: m.delta * RUNE_PINCH_WHEEL_DIVISOR,
            ticks: None,
            precise: true,
            phase: WheelGesturePhase::Moved,
            momentum: false,
            cancelled: false,
            is_linux_viewer,
        }
    }
}

/// Platform-neutral snapshot of a Rune `MagnifyEvent` for pure pinch encoding.
#[derive(Clone, Copy, Debug, PartialEq)]
struct MagnifyInput {
    x: f32,
    y: f32,
    delta: f32,
    phase: GesturePhase,
    cancelled: bool,
    wheel: bool,
}

/// Ordered wire input action produced by [`encode_magnify_event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinchWireAction {
    MouseAbs {
        ax: u16,
        ay: u16,
    },
    GesturePinch {
        packed_code: u16,
        scale_delta_q16: i32,
    },
}

/// Result of normalising a Rune `MagnifyEvent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinchEncodeOutcome {
    /// Leave the event unhandled (for example `Ctrl+wheel`, or `Began`/`Moved` outside the fitted
    /// video rectangle when no pinch is active).
    Ignored,
    /// Consume the event with `tx.live_only()` and emit `actions[..count]` in order.
    Handled {
        actions: [Option<PinchWireAction>; 3],
        count: usize,
        synced_abs: Option<(u16, u16)>,
        next_pinch_active: bool,
    },
}

#[inline]
fn encode_magnify_delta_q16(delta: f32) -> i32 {
    if !delta.is_finite() {
        return 0;
    }
    (f64::from(delta) * 65_536.0)
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Normalises a Rune `MagnifyEvent` into ordered `plugged-in` wire actions.
fn encode_magnify_event(
    input: MagnifyInput,
    viewport_w: f32,
    viewport_h: f32,
    stream_w: u32,
    stream_h: u32,
    last_synced_abs: Option<(u16, u16)>,
    pinch_active: bool,
) -> PinchEncodeOutcome {
    if input.wheel {
        return PinchEncodeOutcome::Ignored;
    }
    let mapped = local_to_stream_norm(input.x, input.y, viewport_w, viewport_h, stream_w, stream_h);
    let scale_delta_q16 = encode_magnify_delta_q16(input.delta);

    let mut actions = [None; 3];
    let mut count = 0;
    let mut synced_abs = last_synced_abs;

    let push_mouse_abs = |mapped: Option<(f32, f32, u16, u16)>,
                          synced_abs: &mut Option<(u16, u16)>,
                          actions: &mut [Option<PinchWireAction>; 3],
                          count: &mut usize| {
        if let Some((_, _, ax, ay)) = mapped
            && *synced_abs != Some((ax, ay))
        {
            actions[*count] = Some(PinchWireAction::MouseAbs { ax, ay });
            *count += 1;
            *synced_abs = Some((ax, ay));
        }
    };

    match input.phase {
        GesturePhase::Began => {
            if mapped.is_none() {
                return PinchEncodeOutcome::Ignored;
            }
            push_mouse_abs(mapped, &mut synced_abs, &mut actions, &mut count);
            actions[count] = Some(PinchWireAction::GesturePinch {
                packed_code: ScrollPhase::pack(ScrollPhase::Began, ScrollPhase::None),
                scale_delta_q16: 0,
            });
            count += 1;
            if scale_delta_q16 != 0 {
                actions[count] = Some(PinchWireAction::GesturePinch {
                    packed_code: ScrollPhase::pack(ScrollPhase::Changed, ScrollPhase::None),
                    scale_delta_q16,
                });
                count += 1;
            }
            PinchEncodeOutcome::Handled {
                actions,
                count,
                synced_abs,
                next_pinch_active: true,
            }
        }
        GesturePhase::Moved => {
            if !pinch_active {
                // Gate closed and reopened mid-gesture (or orphaned Moved):
                // if outside the video rect, still consume with 0 actions so Rune keeps
                // gesture ownership until the fingers re-enter the video rect or lift.
                if mapped.is_none() {
                    return PinchEncodeOutcome::Handled {
                        actions,
                        count: 0,
                        synced_abs,
                        next_pinch_active: false,
                    };
                }
                push_mouse_abs(mapped, &mut synced_abs, &mut actions, &mut count);
                actions[count] = Some(PinchWireAction::GesturePinch {
                    packed_code: ScrollPhase::pack(ScrollPhase::Began, ScrollPhase::None),
                    scale_delta_q16: 0,
                });
                count += 1;
                if scale_delta_q16 != 0 {
                    actions[count] = Some(PinchWireAction::GesturePinch {
                        packed_code: ScrollPhase::pack(ScrollPhase::Changed, ScrollPhase::None),
                        scale_delta_q16,
                    });
                    count += 1;
                }
                return PinchEncodeOutcome::Handled {
                    actions,
                    count,
                    synced_abs,
                    next_pinch_active: true,
                };
            }
            if mapped.is_none() {
                // Keep Rune's gesture ownership alive across letterbox drift without emitting a
                // cursor jump or stray delta.
                return PinchEncodeOutcome::Handled {
                    actions: [None; 3],
                    count: 0,
                    synced_abs: last_synced_abs,
                    next_pinch_active: true,
                };
            }
            if scale_delta_q16 == 0 {
                return PinchEncodeOutcome::Handled {
                    actions: [None; 3],
                    count: 0,
                    synced_abs: last_synced_abs,
                    next_pinch_active: true,
                };
            }
            push_mouse_abs(mapped, &mut synced_abs, &mut actions, &mut count);
            actions[count] = Some(PinchWireAction::GesturePinch {
                packed_code: ScrollPhase::pack(ScrollPhase::Changed, ScrollPhase::None),
                scale_delta_q16,
            });
            count += 1;
            PinchEncodeOutcome::Handled {
                actions,
                count,
                synced_abs,
                next_pinch_active: true,
            }
        }
        GesturePhase::Ended => {
            let scroll_phase = if input.cancelled {
                ScrollPhase::Cancelled
            } else {
                ScrollPhase::Ended
            };
            push_mouse_abs(mapped, &mut synced_abs, &mut actions, &mut count);
            actions[count] = Some(PinchWireAction::GesturePinch {
                packed_code: ScrollPhase::pack(scroll_phase, ScrollPhase::None),
                scale_delta_q16,
            });
            count += 1;
            PinchEncodeOutcome::Handled {
                actions,
                count,
                synced_abs,
                next_pinch_active: false,
            }
        }
    }
}

/// The edge's name as a sentence uses it.
const fn edge_name(edge: Edge) -> &'static str {
    match edge {
        Edge::Left => "left",
        Edge::Right => "right",
        Edge::Top => "top",
        Edge::Bottom => "bottom",
    }
}

fn topology_view(state: &ViewerState, p: Paint) -> El {
    let topo = &state.topology;
    let has_local_dims = !topo.local_topology.displays.is_empty();
    let (lw, lh) = topo.local_topology.bounding_size();
    let remote_connected = state.video_peer_connected
        || state.active_seat_session().is_some()
        || (state.is_fixture_scene && !topo.remote_topology.displays.is_empty());
    let (rw, rh) = if !topo.remote_topology.displays.is_empty() {
        topo.remote_topology.bounding_size()
    } else if state.video_peer_connected && state.telemetry.has_stats {
        (state.telemetry.width, state.telemetry.height)
    } else {
        (0, 0)
    };
    let is_prod_seat = state.is_production_seat_mode();
    let key = (
        (p.dark, has_local_dims, lw, lh, remote_connected, rw, rh),
        (
            topo.local_name.as_str(),
            topo.remote_name.as_str(),
            edge_name(topo.seam_edge),
            topo.remote_offset_px[0].to_bits(),
            topo.remote_offset_px[1].to_bits(),
            is_prod_seat,
            topo.virtual_display_supported,
            topo.virtual_display_active,
        ),
    );
    rune::region_with("topology-view", key, || {
        topology_view_inner(
            topo,
            has_local_dims,
            lw,
            lh,
            remote_connected,
            rw,
            rh,
            is_prod_seat,
            p,
        )
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "pure render helper taking unpacked topology geometry and display state"
)]
fn topology_view_inner(
    topo: &crate::state::TopologyState,
    has_local_dims: bool,
    lw: u32,
    lh: u32,
    remote_connected: bool,
    rw: u32,
    rh: u32,
    is_prod_seat: bool,
    p: Paint,
) -> El {
    let has_remote_dims = rw > 0 && rh > 0;
    let local_dims_text = if has_local_dims {
        format!("{lw}×{lh} logical")
    } else {
        "Display dimensions unavailable".to_owned()
    };
    let remote_dims_text = if !remote_connected {
        "Waiting for a connected peer".to_owned()
    } else if has_remote_dims {
        format!(
            "{rw}×{rh} · joined on the {} edge",
            edge_name(topo.seam_edge)
        )
    } else {
        format!("Joined on the {} edge", edge_name(topo.seam_edge))
    };

    let (local_x, local_y, remote_x, remote_y) = match topo.seam_edge {
        Edge::Right => (
            140.0,
            90.0,
            390.0 + topo.remote_offset_px[0],
            96.0 + topo.remote_offset_px[1],
        ),
        Edge::Left => (
            390.0,
            90.0,
            140.0 + topo.remote_offset_px[0],
            96.0 + topo.remote_offset_px[1],
        ),
        Edge::Top => (
            260.0,
            190.0,
            260.0 + topo.remote_offset_px[0],
            30.0 + topo.remote_offset_px[1],
        ),
        Edge::Bottom => (
            260.0,
            30.0,
            260.0 + topo.remote_offset_px[0],
            190.0 + topo.remote_offset_px[1],
        ),
    };

    let mut seam_controls = row().gap(METRICS.gap_xs).items_center().flex_wrap().child(
        text("Remote display joins on")
            .font(p.body())
            .color(p.muted()),
    );
    for (edge, label, key) in [
        (Edge::Left, "Left", "seam-left"),
        (Edge::Right, "Right", "seam-right"),
        (Edge::Top, "Top", "seam-top"),
        (Edge::Bottom, "Bottom", "seam-bottom"),
    ] {
        seam_controls = seam_controls.child(
            Button::new(label)
                .variant(if topo.seam_edge == edge {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Neutral
                })
                .on_press(move |s: &mut ViewerState| {
                    s.topology.seam_edge = edge;
                    s.topology.remote_offset_px = [0.0, 0.0];
                })
                .build(p.k)
                .key(key)
                .help(format!(
                    "Join the remote display on the {} edge",
                    edge_name(edge)
                )),
        );
    }

    let vd_supported = topo.virtual_display_supported && !is_prod_seat;
    let vd_active = topo.virtual_display_active;
    let vd_button = Button::new(if vd_active {
        "Detach virtual display (Sidecar)"
    } else {
        "Add virtual display (Sidecar)"
    })
    .variant(if vd_active {
        ButtonVariant::Contrast
    } else {
        ButtonVariant::Neutral
    })
    .disabled(!vd_supported)
    .on_press(move |s: &mut ViewerState| {
        s.toggle_virtual_display();
    })
    .build(p.k)
    .key("toggle-virtual-display");

    let local_tile = col()
        .key("topology-local-display")
        .absolute(local_x, local_y)
        .size(240.0, 142.0)
        .fill(p.bg_panel())
        .border(2.0, p.info().fg)
        .radius(METRICS.radius)
        .padding(12.0)
        .gap(4.0)
        .child(
            text("This computer")
                .font(p.mono_metric())
                .color(p.info().fg),
        )
        .child(
            text(&topo.local_name)
                .font(p.title())
                .color(p.text())
                .wrap()
                .w_full(),
        )
        .child(
            text(local_dims_text)
                .font(p.mono_metric())
                .color(p.muted())
                .wrap()
                .w_full(),
        );

    let remote_border = if remote_connected {
        p.success().fg
    } else {
        p.border()
    };
    let remote_accent = if remote_connected {
        p.success().fg
    } else {
        p.muted()
    };
    let remote_tile = col()
        .key("topology-remote-display")
        .absolute(remote_x, remote_y)
        .size(270.0, 142.0)
        .fill(p.bg_panel())
        .border(2.0, remote_border)
        .radius(METRICS.radius)
        .padding(12.0)
        .gap(4.0)
        .on_drag(
            |s: &mut ViewerState, d: &mut Drag, _tx: &mut Tx| match d.phase {
                Phase::Move => {
                    s.topology.remote_offset_px[0] = d.dx.clamp(-120.0, 120.0);
                    s.topology.remote_offset_px[1] = d.dy.clamp(-80.0, 80.0);
                }
                Phase::Up => {
                    if !d.cancelled() {
                        let h_pass = d.dx.abs() >= 48.0;
                        let v_pass = d.dy.abs() >= 40.0;
                        if h_pass && (!v_pass || d.dx.abs() >= d.dy.abs()) {
                            s.topology.seam_edge =
                                if d.dx >= 0.0 { Edge::Right } else { Edge::Left };
                        } else if v_pass {
                            s.topology.seam_edge =
                                if d.dy >= 0.0 { Edge::Bottom } else { Edge::Top };
                        }
                    }
                    s.topology.remote_offset_px = [0.0, 0.0];
                }
                Phase::Down => {}
            },
        )
        .child(
            text(if !remote_connected {
                "Remote display · not connected"
            } else if vd_active {
                "Remote + virtual display"
            } else {
                "Remote display · drag to change edge"
            })
            .font(p.mono_metric())
            .color(remote_accent),
        )
        .child(
            text(if remote_connected {
                topo.remote_name.as_str()
            } else {
                "No remote peer"
            })
            .font(p.title())
            .color(if remote_connected {
                p.text()
            } else {
                p.muted()
            })
            .wrap()
            .w_full(),
        )
        .child(
            text(remote_dims_text)
                .font(p.mono_metric())
                .color(p.muted())
                .wrap()
                .w_full(),
        );

    col()
        .key("topology-view")
        .w_full()
        .grow(1.0)
        .gap(METRICS.gap_md)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(METRICS.gap_md)
                .fill(p.bg_panel())
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .padding(METRICS.pad_card)
                .child(seam_controls)
                .child(vd_button)
                .children((!vd_supported).then(|| {
                    text(if is_prod_seat {
                        "Virtual displays are not available in production seat mode yet."
                    } else {
                        "This connection does not support a virtual display."
                    })
                    .font(p.body())
                    .color(p.muted())
                    .wrap()
                })),
        )
        .child(
            el().key("topology-canvas")
                .w_full()
                .grow(1.0)
                .fill(p.bg_subtle())
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .child(local_tile)
                .child(remote_tile),
        )
}

fn share_host_controls_card(state: &ViewerState, p: Paint) -> El {
    let mut source_row = row()
        .gap(METRICS.gap_xs)
        .items_center()
        .flex_wrap()
        .child(text("Source").font(p.body()).color(p.muted()));
    for mode in [
        HostSourceMode::Display,
        HostSourceMode::Virtual,
        HostSourceMode::Synthetic,
    ] {
        source_row = source_row.child(
            Button::new(mode.label())
                .variant(if state.host_source == mode {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Neutral
                })
                .on_press(move |s: &mut ViewerState| {
                    s.host_source = mode;
                    if s.host_streaming {
                        s.start_sharing_from_input();
                    }
                })
                .build(p.k)
                .key(match mode {
                    HostSourceMode::Display => "source-display",
                    HostSourceMode::Virtual => "source-virtual",
                    HostSourceMode::Synthetic => "source-synthetic",
                }),
        );
    }

    let connect_row = row()
        .w_full()
        .gap(METRICS.gap_sm)
        .items_end()
        .flex_wrap()
        .child(
            col()
                .gap(4.0)
                .child(
                    text("Viewer address")
                        .font(p.mono_metric())
                        .color(p.muted()),
                )
                .child(
                    TextInput::new(&state.peer_addr_input)
                        .label("Viewer address")
                        .placeholder("e.g. 192.168.0.65:24940")
                        .width(Some(280.0))
                        .on_edit(|s: &mut ViewerState| &mut s.peer_addr_input)
                        .build(p.k)
                        .key("host-peer-addr-input"),
                ),
        )
        .child(
            Button::new(if state.host_streaming {
                "Restart sharing"
            } else {
                "Start sharing"
            })
            .variant(ButtonVariant::Contrast)
            .on_press(|s: &mut ViewerState| {
                s.start_sharing_from_input();
            })
            .build(p.k)
            .key("host-start-sharing"),
        )
        .child(
            Button::new("Stop sharing")
                .variant(ButtonVariant::Neutral)
                .disabled(!state.host_streaming)
                .on_press(|s: &mut ViewerState| {
                    s.stop_sharing();
                })
                .build(p.k)
                .key("host-stop-sharing"),
        );

    let status_line = if let Some(ref status) = state.host_status {
        status.clone()
    } else if let Some(ref target) = state.host_target {
        if state.host_streaming {
            format!("Sharing {} with {target}", state.host_source.label())
        } else {
            format!("Sharing with {target} stopped")
        }
    } else {
        "Direct sharing is for the test harness. Enter the address the viewer passed to --listen (ip:port), then choose Start sharing. Works from Mac to Linux and back.".into()
    };

    let mut card = col()
        .key("host-share-card")
        .w_full()
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .child(
            text("Share this screen and allow remote control")
                .font(p.title())
                .color(p.text()),
        );

    if cfg!(target_os = "macos")
        && state.host_source != HostSourceMode::Synthetic
        && state
            .permissions
            .is_missing(PermissionKind::ScreenRecording)
    {
        let warn = p.warning();
        card = card.child(
            row()
                .key("host-screen-recording-banner")
                .w_full()
                .items_center()
                .flex_wrap()
                .fill(warn.bg)
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .padding(METRICS.gap_sm)
                .gap(METRICS.gap_sm)
                .child(
                    text(format!(
                        "{} needs Screen Recording permission to share your display. Allow it in System Settings, then relaunch.",
                        state.permissions.responsible_app
                    ))
                    .font(p.mono_metric())
                    .color(warn.fg)
                    .wrap()
                    .grow(1.0),
                )
                .child(
                    Button::new("Grant & Open Settings")
                        .variant(ButtonVariant::Contrast)
                        .on_press(|s: &mut ViewerState| {
                            s.request_permission(PermissionKind::ScreenRecording);
                        })
                        .build(p.k)
                        .key("host-grant-screen-recording"),
                )
                .children(cfg!(target_os = "macos").then(||
                    Button::new("Relaunch app")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState| {
                            s.relaunch_app();
                        })
                        .build(p.k)
                        .key("host-relaunch-app")),
                ),
        );
    }

    card.child(source_row).child(connect_row).child(
        text(status_line)
            .key("host-share-status")
            .role("status")
            .live_region(rune::LiveRegion::Polite)
            .font(p.body())
            .color(p.muted())
            .wrap()
            .w_full(),
    )
}

fn kvm_mouse_sharing_card(state: &ViewerState, p: Paint) -> El {
    let missing_ax = state.permissions.is_missing(PermissionKind::Accessibility);
    let active = state.active_seat_session();
    let focus_remote = state.focus_is_remote();

    let (status_label, status_colors) = if !state.seat_agent_connected {
        ("Agent offline", p.warning())
    } else if let Some(sess) = active {
        if sess.connected && sess.focus_remote {
            ("KVM active", p.info())
        } else if sess.connected {
            ("Linked", p.success())
        } else {
            ("Waiting for peer", p.warning())
        }
    } else if state
        .seat_descriptor
        .as_ref()
        .is_some_and(|d| d.readiness == SeatReadiness::NeedsConsent)
        || missing_ax
    {
        ("Needs permission", p.warning())
    } else {
        ("Agent ready", p.success())
    };

    let mut card = col()
        .key("kvm-sharing-card")
        .w_full()
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    text("Mouse and keyboard sharing")
                        .font(p.title())
                        .color(p.text())
                        .grow(1.0),
                )
                .child(badge(status_label, status_colors.fg, status_colors.bg, p)),
        );

    if !state.seat_agent_connected {
        let warn = p.warning();
        let install_hint = if cfg!(target_os = "macos") {
            "Install and start Plugged-In Agent.app (LaunchAgent) with bash scripts/install-agent-macos.sh in the plugged-in repo."
        } else {
            "Install and start the socket-activated user agent with bash scripts/install-agent-linux.sh (systemctl --user enable --now plugged-in-agent.socket)."
        };
        let err_detail = crate::state::clean_error_text(
            state
                .seat_agent_error
                .as_deref()
                .unwrap_or("seat.sock unavailable"),
        );
        card = card
            .child(
                row()
                    .key("seat-agent-offline-banner")
                    .w_full()
                    .items_center()
                    .flex_wrap()
                    .fill(warn.bg)
                    .border(1.0, p.border())
                    .radius(METRICS.radius)
                    .padding(METRICS.gap_sm)
                    .gap(METRICS.gap_sm)
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(240.0)
                            .gap(4.0)
                            .child(
                                text("Plugged-In Agent is not running. This app only talks to the agent, so it never takes over the keyboard and mouse itself.")
                                    .font(p.body())
                                    .color(warn.fg)
                                    .wrap()
                                    .w_full(),
                            )
                            .child(
                                text(format!(
                                    "{install_hint} Expected socket: {} ({err_detail}).",
                                    state.seat_socket_path
                                ))
                                .font(p.mono_metric())
                                .color(warn.fg)
                                .wrap()
                                .w_full(),
                            ),
                    )
                    .child(
                        Button::new("Retry")
                            .variant(ButtonVariant::Contrast)
                            .on_press(|s: &mut ViewerState| {
                                s.refresh_seat();
                            })
                            .build(p.k)
                            .key("seat-retry-agent"),
                    ),
            );
        return card;
    }

    if let Some(ref desc) = state.seat_descriptor {
        let (tw, th) = desc.topology.bounding_size();
        card = card.child(
            text(format!(
                "Agent on {} ({}) · {} · permissions held by {} · display {}×{} · PID {}, generation {}",
                desc.host_name,
                desc.os,
                desc.readiness.label(),
                desc.permissions.responsible_app,
                tw,
                th,
                desc.owner_pid,
                desc.owner_generation,
            ))
            .font(p.mono_metric())
            .color(p.muted())
            .wrap()
            .w_full(),
        );
        if let Some(ref screen) = desc.active_screen_session {
            let accent = if screen.connected {
                p.success()
            } else {
                p.warning()
            };
            let title = if screen.role == "host" {
                format!(
                    "{} is viewing this screen ({} · {}×{} · {} frames · {:.1} Mbps{})",
                    screen.peer_label,
                    screen.source_mode,
                    screen.width,
                    screen.height,
                    screen.frames_sent,
                    f64::from(screen.bitrate_kbps) / 1000.0,
                    if screen.allow_input {
                        " · remote input allowed"
                    } else {
                        " · view-only"
                    }
                )
            } else {
                format!("Viewing {} ({})", screen.peer_label, screen.source_mode)
            };
            card = card.child(
                row()
                    .key("seat-active-screen-banner")
                    .w_full()
                    .items_center()
                    .flex_wrap()
                    .fill(accent.bg)
                    .border(1.0, p.border())
                    .radius(METRICS.radius)
                    .padding(METRICS.gap_sm)
                    .gap(METRICS.gap_sm)
                    .child(
                        text(title)
                            .font(p.mono_metric())
                            .color(accent.fg)
                            .wrap()
                            .grow(1.0),
                    )
                    .child(
                        Button::new("Stop screen share")
                            .variant(ButtonVariant::Contrast)
                            .on_press(|s: &mut ViewerState| {
                                s.stop_seat_screen_session();
                            })
                            .build(p.k)
                            .key("seat-stop-screen-share"),
                    ),
            );
        }
    }

    if missing_ax {
        let warn = p.warning();
        let settings_supported = cfg!(target_os = "macos") || state.is_fixture_scene;
        let detail = state
            .permissions
            .entry(PermissionKind::Accessibility)
            .map_or_else(
                || PermissionKind::Accessibility.reason().to_owned(),
                |e| e.detail.clone(),
            );
        card = card.child(
            row()
                .key("kvm-accessibility-banner")
                .w_full()
                .items_center()
                .flex_wrap()
                .fill(warn.bg)
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .padding(METRICS.gap_sm)
                .gap(METRICS.gap_sm)
                .child(
                    text(detail)
                        .font(p.mono_metric())
                        .color(warn.fg)
                        .wrap()
                        .grow(1.0),
                )
                .children(settings_supported.then(|| {
                    Button::new("Grant & Open Settings")
                        .variant(ButtonVariant::Contrast)
                        .on_press(|s: &mut ViewerState| {
                            s.request_permission(PermissionKind::Accessibility);
                        })
                        .build(p.k)
                        .key("kvm-grant-accessibility")
                }))
                .children(cfg!(target_os = "macos").then(|| {
                    Button::new("Reveal Agent in Finder")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState| {
                            s.reveal_agent_in_finder();
                        })
                        .build(p.k)
                        .key("kvm-reveal-finder")
                })),
        );
    }

    if let Some(sess) = active {
        let can_toggle_focus = sess.role == "sender" && sess.connected;
        let peer_addr = sess.peer_addr.as_deref().unwrap_or("connecting…");
        card = card
            .child(
                text(format!(
                    "Session {} · {} with {} ({peer_addr}) · {} edge · local {}",
                    sess.session_id,
                    sess.role,
                    sess.peer_label,
                    edge_name(sess.edge),
                    sess.local_addr,
                ))
                .font(p.body())
                .color(p.text())
                .wrap()
                .w_full(),
            )
            .child(
                row()
                    .w_full()
                    .gap(METRICS.gap_sm)
                    .items_center()
                    .flex_wrap()
                    .child(
                        Button::new(if focus_remote {
                            "Return focus to this computer"
                        } else {
                            "Send focus to remote"
                        })
                        .variant(if focus_remote {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Neutral
                        })
                        .disabled(!can_toggle_focus)
                        .on_press(|s: &mut ViewerState| {
                            s.toggle_seat_focus();
                        })
                        .build(p.k)
                        .key("peers-toggle-focus"),
                    )
                    .child(
                        Button::new("Stop session")
                            .variant(ButtonVariant::Contrast)
                            .on_press(|s: &mut ViewerState| {
                                s.stop_seat_session();
                            })
                            .build(p.k)
                            .key("seat-stop-session"),
                    )
                    .child(
                        Button::new("Refresh")
                            .variant(ButtonVariant::Neutral)
                            .on_press(|s: &mut ViewerState| {
                                s.refresh_seat();
                            })
                            .build(p.k)
                            .key("seat-refresh"),
                    ),
            )
            .child(
                text(if cfg!(target_os = "macos") { "Ctrl+Opt+Shift+S to switch computers · Ctrl+Opt+Shift+Esc to return" } else { "Ctrl+Alt+Shift+S to switch computers · Ctrl+Alt+Shift+Esc to return" })
                    .key("seat-hotkeys")
                    .font(p.body())
                    .color(p.text())
                    .wrap()
                    .w_full(),
            )
            .child(
                text(format!(
                    "Events forwarded {} · injected {} · clipboard offers {} · wake and send p50 {} µs, p99 {} µs · return dead time p50 {} µs",
                    sess.events_forwarded,
                    sess.events_injected,
                    sess.clipboard_offers,
                    sess.wakeup_send_p50_us,
                    sess.wakeup_send_p99_us,
                    sess.return_dead_p50_us,
                ))
                .font(p.mono_metric())
                .color(p.muted())
                .wrap()
                .w_full(),
            );
    } else {
        card = card.child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    text("No mouse and keyboard session yet. Start one from Somewhere or another seat.sock controller.")
                        .font(p.mono_metric())
                        .color(p.muted())
                        .wrap()
                        .grow(1.0),
                )
                .child(
                    Button::new("Refresh")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState| {
                            s.refresh_seat();
                        })
                        .build(p.k)
                        .key("seat-refresh"),
                ),
        );
    }

    card
}

fn peers_view(state: &ViewerState, p: Paint) -> El {
    let t = &state.telemetry;
    let host_abr = if state.host_streaming && t.fec_group_size > 0 {
        format!(
            " · host target {} kbps, FEC group {}",
            t.abr_target_kbps, t.fec_group_size
        )
    } else {
        String::new()
    };
    let has_live_session = state.session.is_some();
    let has_video_session = has_live_session && state.video_peer_connected;

    let mut view_col = col()
        .key("peers-view")
        .w_full()
        .grow(1.0)
        .gap(METRICS.gap_md)
        .child(kvm_mouse_sharing_card(state, p));

    // Never show the CLI-harness direct sharing form in production seat mode, and
    // avoid duplicating the identical form across Viewer and Peers while waiting.
    if !state.is_production_seat_mode() {
        if state.status == ConnectionStatus::Waiting {
            view_col = view_col.child(
                row()
                    .key("peers-sharing-on-viewer-note")
                    .w_full()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .fill(p.bg_panel())
                    .border(1.0, p.border())
                    .radius(METRICS.radius)
                    .padding(METRICS.pad_card)
                    .gap(METRICS.gap_sm)
                    .child(
                        text("Direct host sharing controls are on the Viewer tab while waiting for a peer.")
                            .font(p.body())
                            .color(p.muted())
                            .wrap()
                            .grow(1.0),
                    )
                    .child(
                        Button::new("Open Viewer")
                            .variant(ButtonVariant::Neutral)
                            .on_press(|s: &mut ViewerState| {
                                s.set_tab(ShellTab::Viewer);
                            })
                            .build(p.k)
                            .key("peers-open-viewer"),
                    ),
            );
        } else {
            view_col = view_col.child(share_host_controls_card(state, p));
        }
    }

    view_col
        .child(
            col()
                .w_full()
                .fill(p.bg_panel())
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .padding(METRICS.pad_card)
                .gap(METRICS.gap_sm)
                .child(
                    text("Video link and remote input")
                        .font(p.title())
                        .color(p.text()),
                )
                .child(
                    text(format!(
                        "Peer {} · {} · round trip {} · input events sent {}{host_abr}",
                        t.peer_label,
                        t.transport_label,
                        timing(t.rtt_ms),
                        state.input_events_sent
                    ))
                    .font(p.mono_metric())
                    .color(p.muted())
                    .wrap()
                    .w_full(),
                )
                .child(
                    row()
                        .gap(METRICS.gap_sm)
                        .flex_wrap()
                        .child(
                            Button::new(if state.input_forwarding {
                                "Remote input: on"
                            } else {
                                "Remote input: off"
                            })
                            .variant(ButtonVariant::Neutral)
                            .disabled(!has_live_session || !state.video_peer_connected)
                            .on_press(|s: &mut ViewerState, tx: &mut Tx| {
                                let next = !s.input_forwarding;
                                s.set_input_forwarding(next);
                                s.flush_pointer_mode(tx);
                            })
                            .build(p.k)
                            .key("peers-toggle-input")
                            .help(if has_video_session {
                                "Send this computer's keyboard and mouse to the remote screen over the video link"
                            } else {
                                "Connect to a video peer to toggle remote input"
                            }),
                        )
                        .child(
                            Button::new("Request keyframe")
                                .variant(ButtonVariant::Neutral)
                                .disabled(!has_video_session)
                                .on_press(|s: &mut ViewerState| {
                                    if let Some(sess) = &s.session {
                                        sess.send(SessionCommand::ForceKeyframe);
                                    }
                                })
                                .build(p.k)
                                .key("peers-force-idr")
                                .help(if has_video_session {
                                    "Ask the host for a full keyframe to repair a broken picture"
                                } else {
                                    "Connect to a video peer to request a keyframe"
                                }),
                        ),
                ),
        )
        .child(plugged_in_desktop_io_fabric::io_routing_panel(
            &state.io_fabric,
            p.dark,
            |s: &mut ViewerState, act| s.dispatch_io_fabric_action(act),
        ))
}

fn permission_entry_row(entry: &PermissionEntry, settings_supported: bool, p: Paint) -> El {
    let kind = entry.kind;
    let (pill_label, colors) = match entry.status {
        PermissionStatus::Granted => ("Allowed", p.success()),
        PermissionStatus::Missing => ("Needs action", p.warning()),
        PermissionStatus::NotApplicable => ("Not needed here", p.neutral()),
    };

    let mut badges = row().gap(METRICS.gap_xs).items_center();
    if entry.requires_relaunch && entry.status.is_missing() {
        let info = p.info();
        badges = badges.child(badge("Relaunch after allowing", info.fg, info.bg, p));
    }
    badges = badges.child(badge(pill_label, colors.fg, colors.bg, p));

    let mut actions = row().gap(METRICS.gap_xs).items_center();
    if entry.status.is_missing() {
        if settings_supported {
            let grant_label = if entry.auto_registers_in_settings {
                "Grant & Open Settings"
            } else {
                "Open Settings"
            };
            actions = actions.child(
                Button::new(grant_label)
                    .variant(ButtonVariant::Contrast)
                    .on_press(move |s: &mut ViewerState| {
                        s.request_permission(kind);
                    })
                    .build(p.k)
                    .key(format!("perm-grant-{}", kind.key())),
            );
        } else {
            actions = actions.child(
                text("Configure in system settings")
                    .font(p.mono_metric())
                    .color(p.muted()),
            );
        }
    }

    row()
        .key(format!("perm-row-{}", kind.key()))
        .w_full()
        .items_center()
        .fill(p.bg_subtle())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_md)
        .child(
            col()
                .grow(1.0)
                .gap(4.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .flex_wrap()
                        .gap(METRICS.gap_sm)
                        .child(text(entry.title()).font(p.title()).color(p.text()))
                        .child(badges),
                )
                .child(
                    text(kind.reason())
                        .font(p.body())
                        .color(p.text())
                        .wrap()
                        .w_full(),
                )
                .child(
                    text(&entry.detail)
                        .font(p.mono_metric())
                        .color(p.muted())
                        .wrap()
                        .w_full(),
                ),
        )
        .child(actions)
}

fn onboarding_view(state: &ViewerState, p: Paint) -> El {
    let report = &state.permissions;
    let settings_supported = cfg!(target_os = "macos") || state.is_fixture_scene;
    let desc_identity = state
        .seat_descriptor
        .as_ref()
        .map(|d| (d.owner_pid, d.owner_generation));
    let key = (
        p.dark,
        report.os_label.as_str(),
        report.app_bundle_path.as_deref(),
        report.responsible_app.as_str(),
        HashPermissionEntries(&report.entries),
        desc_identity,
        state.seat_socket_path.as_str(),
        state.seat_agent_connected,
        state.permissions_probing,
        settings_supported,
    );
    rune::region_with("onboarding-view", key, || {
        onboarding_view_inner(state, settings_supported, p)
    })
}

fn onboarding_summary_line(state: &ViewerState) -> String {
    let report = &state.permissions;
    let missing_count = report
        .entries
        .iter()
        .filter(|e| e.status.is_missing())
        .count();
    if state.permissions_probing {
        "Checking permissions...".into()
    } else if missing_count == 0 {
        format!("{} has every permission it needs.", report.responsible_app)
    } else if !cfg!(target_os = "macos") {
        format!(
            "Review the missing permissions below for {}.",
            report.responsible_app
        )
    } else {
        format!(
            "{} needs {missing_count} {}. Device Control (Accessibility) works straight away. Screen Recording and Full Disk Access work after a relaunch.",
            report.responsible_app,
            if missing_count == 1 {
                "permission"
            } else {
                "permissions"
            },
        )
    }
}

fn onboarding_view_inner(state: &ViewerState, settings_supported: bool, p: Paint) -> El {
    let report = &state.permissions;
    let summary_line = onboarding_summary_line(state);
    let bundle_line = if let Some(ref desc) = state.seat_descriptor {
        let path = report
            .app_bundle_path
            .as_deref()
            .unwrap_or("(CLI / user service)");
        format!(
            "Agent connected (PID {}, generation {}) · app: {path}",
            desc.owner_pid, desc.owner_generation
        )
    } else if !cfg!(target_os = "macos") {
        "The agent is offline. These checks apply to this app only.".into()
    } else {
        format!(
            "Plugged-In Agent is offline ({}), so this shows a local check. Install Plugged-In Agent.app so one app keeps the mouse and keyboard permissions.",
            state.seat_socket_path
        )
    };
    let reveal_label = if state.seat_agent_connected {
        "Reveal Agent in Finder"
    } else {
        "Reveal App in Finder"
    };

    let mut view_col = col()
        .key("onboarding-view")
        .w_full()
        .grow(1.0)
        .gap(METRICS.gap_sm)
        .child(
            col()
                .w_full()
                .fill(p.bg_panel())
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .padding(METRICS.pad_card)
                .gap(METRICS.gap_sm)
                .child(
                    text(format!("Permissions · {}", report.os_label))
                        .font(p.title())
                        .color(p.text()),
                )
                .child(
                    text(summary_line)
                        .key("onboarding-summary")
                        .role("status")
                        .live_region(rune::LiveRegion::Polite)
                        .font(p.body())
                        .color(p.text())
                        .wrap()
                        .w_full(),
                )
                .child(
                    text(bundle_line)
                        .font(p.mono_metric())
                        .color(p.muted())
                        .wrap()
                        .w_full(),
                )
                .child(
                    row()
                        .gap(METRICS.gap_sm)
                        .flex_wrap()
                        .child(
                            Button::new("Refresh")
                                .variant(ButtonVariant::Contrast)
                                .on_press(|s: &mut ViewerState| {
                                    s.refresh_seat();
                                })
                                .build(p.k)
                                .key("onboarding-refresh"),
                        )
                        .children(cfg!(target_os = "macos").then(|| {
                            Button::new(reveal_label)
                                .variant(ButtonVariant::Neutral)
                                .on_press(|s: &mut ViewerState| {
                                    s.reveal_agent_in_finder();
                                })
                                .build(p.k)
                                .key("onboarding-reveal-finder")
                        }))
                        .children(cfg!(target_os = "macos").then(|| {
                            Button::new("Relaunch app")
                                .variant(ButtonVariant::Neutral)
                                .on_press(|s: &mut ViewerState| {
                                    s.relaunch_app();
                                })
                                .build(p.k)
                                .key("onboarding-relaunch")
                        })),
                ),
        );

    for entry in &report.entries {
        view_col = view_col.child(permission_entry_row(entry, settings_supported, p));
    }

    view_col
}

/// A card stack that scrolls when the window is shorter than its content, instead of
/// pushing the notice bar and the lower cards out of the window.
fn scroll_body(key: &'static str, content: El) -> El {
    col()
        .key(key)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(rune::ScrollSpec::default())
        .child(content)
}

pub(crate) fn view(state: &ViewerState, cx: &mut Cx<ViewerState>) -> El {
    let p = Paint::new(is_dark(state, cx));
    let overlays = Vec::new();

    let immersive = cx.is_full_screen()
        && state.tab == ShellTab::Viewer
        && state.status == ConnectionStatus::Live
        && !state.shows_disconnect_card()
        && state.notice.is_none();
    let was_immersive = state.immersive_fullscreen.swap(immersive, Ordering::AcqRel);
    if was_immersive != immersive {
        state.sync_diagnostics_ticker_mode();
    }
    let body = match state.tab {
        ShellTab::Viewer => viewer_view(state, p, immersive),
        ShellTab::Topology => topology_view(state, p),
        ShellTab::Peers => scroll_body("peers-scroll", peers_view(state, p)),
        ShellTab::Onboarding => scroll_body("onboarding-scroll", onboarding_view(state, p)),
    };

    if immersive {
        return rune_kit::root(
            col()
                .key("fullscreen-viewer")
                .w_full()
                .h_full()
                .fill(rune::Color::BLACK)
                .on_key_preview(handle_shortcut)
                .child(body),
            overlays,
        );
    }
    let mut root = col()
        .key("plugged-in-viewer-root")
        .w_full()
        .h_full()
        .fill(p.bg_shell())
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_sm)
        .on_key_preview(handle_shortcut)
        .child(top_bar(state, p))
        .child(body);

    let redundant_disconnect_notice = state.shows_disconnect_card()
        && state
            .notice
            .as_deref()
            .is_some_and(|n| state.reconnect.is_disconnect_notice(n));
    if let Some(ref notice) = state.notice
        && !redundant_disconnect_notice
    {
        root = root.child(
            row()
                .key("shell-notice-bar")
                .role("status")
                .live_region(rune::LiveRegion::Polite)
                .w_full()
                .items_center()
                .fill(p.bg_panel())
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .px(METRICS.pad_card)
                .py(6.0)
                .gap(METRICS.gap_sm)
                .child(
                    text(notice.as_str())
                        .font(p.body())
                        .color(p.text())
                        .wrap()
                        .grow(1.0),
                )
                .child(
                    Button::new("Dismiss")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState| {
                            s.notice = None;
                        })
                        .build(p.k)
                        .key("dismiss-notice"),
                ),
        );
    }

    rune_kit::root(root, overlays)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::WireInput;
    use rune::{Env, Runtime};

    #[test]
    fn timing_labels_keep_missing_values_distinct_from_short_measurements() {
        for ms in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(timing(ms), "unavailable");
        }
        assert_eq!(timing(0.01), "<0.1 ms");
        assert_eq!(timing(2.34), "2.3 ms");
    }

    #[test]
    fn diagnostics_start_inside_the_picture_below_the_toolbar() {
        for width in [760.0, 1280.0] {
            let mut state = ViewerState::scene_viewer_relayed();
            state.show_hud = true;
            let mut rt = Runtime::new(state, view, (width, 800.0), Env::new(true, 1.0));
            rt.frame(0.0);
            let toolbar = rt
                .presented("shell-top-bar")
                .expect("visible shell-top-bar")
                .0;
            let picture = rt
                .presented("viewer-capture")
                .expect("visible viewer-capture")
                .0;
            let hud = rt.presented("hud-bar").expect("visible hud-bar").0;
            let panel = rt
                .presented("waterfall-hud")
                .expect("visible waterfall-hud")
                .0;
            assert!(hud[1] >= picture[1] && picture[1] >= toolbar[1] + toolbar[3]);
            assert!(panel[1] >= hud[1] + hud[3]);
        }
    }

    type SceneCase = (&'static str, fn() -> ViewerState, &'static str);

    #[test]
    fn viewer_scenes_render_cleanly_in_rune_runtime() {
        let scenes: [SceneCase; 8] = [
            (
                "viewer-live",
                ViewerState::scene_viewer_live,
                "native-video-surface",
            ),
            ("viewer-idle", ViewerState::scene_viewer_idle, "hud-bar"),
            (
                "viewer-degraded",
                ViewerState::scene_viewer_degraded,
                "hud-bar",
            ),
            (
                "viewer-relayed",
                ViewerState::scene_viewer_relayed,
                "waterfall-hud",
            ),
            ("topology", ViewerState::scene_topology, "topology-canvas"),
            ("peers", ViewerState::scene_peers, "peers-view"),
            (
                "onboarding",
                ViewerState::scene_onboarding,
                "onboarding-view",
            ),
            ("connect", ViewerState::scene_connect, "viewer-waiting"),
        ];

        for (name, build, expected_key) in scenes {
            for dark in [true, false] {
                let mut rt = Runtime::new(build(), view, (1280.0, 780.0), Env::new(dark, 2.0));
                let _ = rt.frame(0.0);
                assert!(
                    rt.find("shell-top-bar").is_some(),
                    "scene {name} (dark={dark}): missing shell-top-bar"
                );
                assert!(
                    rt.find(expected_key).is_some(),
                    "scene {name} (dark={dark}): missing {expected_key}"
                );
            }
        }
    }

    #[test]
    fn remote_cursor_move_redraws_overlay_without_rebuilding_the_view() {
        use plugged_in_session::CursorUpdate;

        // Remote PICR overlay is mounted in ViewOnly / paused mode (never doubled with the local
        // OS cursor during active interactive control).
        let mut s = ViewerState::scene_viewer_live();
        s.input_forwarding = false;
        let mut rt = Runtime::new(s, view, (1280.0, 780.0), Env::new(true, 2.0));
        rt.check_live_only(false);
        let _ = rt.frame(0.0);
        let _ = rt.frame(1.0 / 60.0);
        let (x0, y0) = rt
            .find("hardware-cursor-overlay")
            .expect("ViewOnly viewer draws the remote hardware cursor overlay");
        let origin0 = rt.state.cursor_overlay_origin();
        let rebuilds = rt.stats.rebuilds;

        let moved = CursorUpdate {
            visible: true,
            norm_x: 0.20,
            norm_y: 0.80,
            shape_id: 1,
            seq: 913,
            ..CursorUpdate::default()
        };
        rt.update_if(|s, _| s.apply_remote_cursor(moved, 1_000));
        let _ = rt.frame(2.0 / 60.0);

        assert_eq!(
            rt.stats.rebuilds, rebuilds,
            "a PICR move must not re-run view"
        );
        let (x1, y1) = rt
            .find("hardware-cursor-overlay")
            .expect("cursor stays mounted");
        let origin1 = rt.state.cursor_overlay_origin();
        assert!(
            (x1 - x0 - (origin1[0] - origin0[0])).abs() < 0.5,
            "x {x0} -> {x1}"
        );
        assert!(
            (y1 - y0 - (origin1[1] - origin0[1])).abs() < 0.5,
            "y {y0} -> {y1}"
        );
        assert!(
            x1 < x0 && y1 > y0,
            "moved left and down: ({x0},{y0}) -> ({x1},{y1})"
        );

        let ibeam = CursorUpdate {
            shape: CursorShape::IBeam,
            shape_id: 2,
            seq: 914,
            ..moved
        };
        rt.update_if(|s, _| s.apply_remote_cursor(ibeam, 2_000));
        let _ = rt.frame(3.0 / 60.0);
        assert!(rt.stats.rebuilds > rebuilds, "a shape change re-runs view");
    }

    #[test]
    fn relayed_scene_shows_capped_pill_carrier_badge_and_waterfall_lanes() {
        let mut rt = Runtime::new(
            ViewerState::scene_viewer_relayed(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.state.telemetry.route.is_capped_recovery());
        assert_eq!(
            rt.state.telemetry.route.recovery_pill(),
            Some("Relayed · Low-Bandwidth")
        );
        for key in [
            "relayed-low-bandwidth-pill",
            "carrier-tier-badge",
            "waterfall-hud",
            "waterfall-lane-bitrate",
            "waterfall-lane-fps",
            "waterfall-lane-rtt",
        ] {
            assert!(rt.find(key).is_some(), "missing {key}");
        }
        assert_eq!(rt.state.waterfall.summary().cap_breaches, 0);
        for key in [
            "waterfall-lane-total",
            "viewer-recovery",
            "stress-stage-badge",
            "stress-controls",
            "stress-path-roam",
            "stress-netem-loss-2pct",
            "stress-abr-keyframe-sweep",
            "stress-stop",
            "flight-bundle-export",
        ] {
            assert!(rt.find(key).is_some(), "missing {key}");
        }
        assert_eq!(
            rt.state.waterfall.stress_stage(),
            StressStage::NetemLoss2Pct
        );
    }

    #[test]
    fn direct_scene_hides_relayed_pill_and_waterfall_until_toggled() {
        let mut rt = Runtime::new(
            ViewerState::scene_viewer_live(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.find("carrier-tier-badge").is_some());
        assert!(rt.find("relayed-low-bandwidth-pill").is_none());
        assert!(rt.find("waterfall-hud").is_none());

        rt.update(|s, _| {
            s.waterfall.toggle();
            assert!(s.record_waterfall_sample(0));
            assert!(!s.record_waterfall_sample(50_000));
            assert!(s.record_waterfall_sample(100_000));
        });
        let _ = rt.frame(0.0);
        assert!(rt.find("waterfall-hud").is_some());
    }

    #[test]
    fn local_pointer_move_uses_live_only_when_glyph_and_hud_unchanged() {
        let mut s = ViewerState::scene_viewer_live();
        s.show_hud = false;
        let mut rt = Runtime::new(s, view, (1280.0, 780.0), Env::new(true, 2.0));
        rt.check_live_only(false);
        let _ = rt.frame(0.0);
        let _ = rt.frame(1.0 / 60.0);
        let rebuilds = rt.stats.rebuilds;

        let (cx, cy) = rt.find("viewer-capture").expect("viewer-capture mounted");
        rt.pointer_move(cx + 25.0, cy + 15.0);
        let _ = rt.frame(2.0 / 60.0);
        assert_eq!(
            rt.stats.rebuilds, rebuilds,
            "local pointer move with unchanged glyph and hidden HUD must not rebuild the view"
        );
    }

    #[test]
    fn local_pointer_move_drag_and_wheel_use_live_only_with_hud_visible() {
        let s = ViewerState::scene_viewer_live();
        assert!(s.show_hud, "viewer-live starts with show_hud == true");
        let mut rt = Runtime::new(s, view, (1280.0, 780.0), Env::new(true, 2.0));
        rt.check_live_only(false);
        let _ = rt.frame(0.0);
        let _ = rt.frame(1.0 / 60.0);

        let (cx, cy) = rt.find("viewer-capture").expect("viewer-capture mounted");
        // Focus viewer-capture once so initial focus change is already committed.
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        let _ = rt.frame(2.0 / 60.0);

        let rebuilds = rt.stats.rebuilds;
        let hud_sent_before = rt.state.input_events_sent;
        let live_sent_before = rt.state.live_input_events_sent();
        let origin_before = rt.state.cursor_offset.get();

        // Pointer motion with show_hud == true: zero rebuilds, cursor moves via Live.
        rt.pointer_move(cx + 40.0, cy + 25.0);
        rt.pointer_move(cx + 80.0, cy + 50.0);
        let _ = rt.frame(3.0 / 60.0);
        assert_eq!(
            rt.stats.rebuilds, rebuilds,
            "pointer motion must stay live_only even when show_hud == true"
        );
        assert_ne!(rt.state.cursor_offset.get(), origin_before);

        // Drag down starts pressing state; continuous drag moves and release stay live_only.
        rt.pointer_down(cx + 80.0, cy + 50.0);
        let _ = rt.frame(4.0 / 60.0);
        let drag_rebuilds = rt.stats.rebuilds;
        rt.pointer_move(cx + 100.0, cy + 62.0);
        rt.pointer_move(cx + 110.0, cy + 70.0);
        let _ = rt.frame(5.0 / 60.0);
        assert_eq!(
            rt.stats.rebuilds, drag_rebuilds,
            "continuous drag motion must stay live_only when show_hud == true"
        );
        rt.pointer_up(cx + 110.0, cy + 70.0);
        let _ = rt.frame(6.0 / 60.0);

        // Wheel scroll with show_hud == true: zero rebuilds.
        let wheel_rebuilds = rt.stats.rebuilds;
        rt.wheel(cx + 110.0, cy + 70.0, -3.0);
        let _ = rt.frame(7.0 / 60.0);
        assert_eq!(
            rt.stats.rebuilds, wheel_rebuilds,
            "wheel scroll must stay live_only when show_hud == true"
        );

        assert!(
            rt.state.live_input_events_sent() > live_sent_before,
            "atomic live input counter must advance across pointer/drag/wheel"
        );
        assert_eq!(
            rt.state.input_events_sent, hud_sent_before,
            "HUD display snapshot stays frozen until the 250 ms stats sync"
        );

        // Re-enable Rune's debug live_only verifier across a >250 ms jump: zero stale-view warnings.
        rt.check_live_only(true);
        rt.pointer_move(cx + 120.0, cy + 80.0);
        rt.wheel(cx + 120.0, cy + 80.0, 2.0);
        let _ = rt.frame(0.5);
        assert!(
            rt.live_only_warnings().is_empty(),
            "live_only handlers must produce zero view divergence warnings: {:?}",
            rt.live_only_warnings()
        );

        // Simulated 250 ms stats sync publishes the accumulated atomic count into HUD state.
        assert!(rt.state.sync_input_events_sent());
        assert_eq!(
            rt.state.input_events_sent,
            rt.state.live_input_events_sent()
        );
    }

    #[test]
    fn local_pointer_move_rebuilds_only_when_native_cursor_flips_and_never_doubles_overlay() {
        let mut s = ViewerState::scene_viewer_live();
        s.cursor.shape = CursorShape::IBeam;
        let mut rt = Runtime::new(s, view, (1280.0, 780.0), Env::new(true, 2.0));
        rt.check_live_only(false);
        let _ = rt.frame(0.0);
        let _ = rt.frame(1.0 / 60.0);
        assert!(rt.find("hardware-cursor-overlay").is_none());
        let rebuilds_before_enter = rt.stats.rebuilds;

        // First move into fit_rect flips native cursor from Default -> Text without mounting any
        // second hardware-cursor-overlay.
        let (cx, cy) = rt.find("viewer-capture").expect("viewer-capture mounted");
        rt.pointer_move(cx + 30.0, cy + 20.0);
        let _ = rt.frame(2.0 / 60.0);
        assert!(
            rt.stats.rebuilds > rebuilds_before_enter,
            "entering fit_rect with IBeam host cursor must rebuild once to apply Cursor::Text"
        );
        assert_eq!(rt.cursor(), Cursor::Text);
        assert!(
            rt.find("hardware-cursor-overlay").is_none(),
            "interactive hover inside fit_rect must never render two cursors"
        );

        // Subsequent moves inside fit_rect keep Cursor::Text with zero rebuilds.
        let rebuilds_after_enter = rt.stats.rebuilds;
        rt.pointer_move(cx + 60.0, cy + 35.0);
        let _ = rt.frame(3.0 / 60.0);
        assert_eq!(
            rt.stats.rebuilds, rebuilds_after_enter,
            "subsequent pointer moves inside fit_rect must stay live_only"
        );
        assert_eq!(rt.cursor(), Cursor::Text);
    }

    #[test]
    fn viewer_hud_toggle_and_topology_seam_controls_work() {
        let mut rt = Runtime::new(
            ViewerState::scene_viewer_live(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.find("hud-bar").is_some());
        assert!(
            rt.find("hardware-cursor-overlay").is_none(),
            "interactive viewer must not mount remote overlay outside ViewOnly / host takeover"
        );

        let click = |rt: &mut Runtime<ViewerState>, key: &str| {
            let (x, y) = rt.find(key).expect("expected element key");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            let _ = rt.frame(0.0);
        };

        click(&mut rt, "tab-topology");
        assert_eq!(rt.state.tab, ShellTab::Topology);

        click(&mut rt, "seam-left");
        assert_eq!(rt.state.topology.seam_edge, Edge::Left);

        let before = rt.state.topology.virtual_display_active;
        click(&mut rt, "toggle-virtual-display");
        assert_ne!(rt.state.topology.virtual_display_active, before);
    }

    #[test]
    fn start_and_stop_sharing_controls_validate_peer_addr() {
        let mut rt = Runtime::new(
            ViewerState::scene_connect(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.find("host-share-card").is_some());
        assert!(!rt.state.host_streaming);

        let click = |rt: &mut Runtime<ViewerState>, key: &str| {
            let (x, y) = rt.find(key).expect("expected element key");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            let _ = rt.frame(0.0);
        };

        // Default pre-filled address is valid -> Start Sharing activates streaming.
        click(&mut rt, "host-start-sharing");
        assert!(rt.state.host_streaming);
        assert_eq!(rt.state.host_target.as_deref(), Some("192.168.0.65:24940"));

        click(&mut rt, "host-stop-sharing");
        assert!(!rt.state.host_streaming);

        // Invalid address rejects cleanly with notice.
        rt.state.peer_addr_input = rune::TextEdit::new("not-an-ip");
        let _ = rt.frame(0.0);
        click(&mut rt, "host-start-sharing");
        assert!(!rt.state.host_streaming);
        assert!(
            rt.state
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("Invalid peer address"))
        );
    }

    #[test]
    fn seat_client_controls_toggle_focus_stop_session_and_show_offline_guidance() {
        let mut rt = Runtime::new(
            ViewerState::scene_peers(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.find("kvm-sharing-card").is_some());
        assert!(rt.find("peers-toggle-focus").is_some());
        assert!(rt.find("seat-stop-session").is_some());
        assert!(rt.state.focus_is_remote());

        let click = |rt: &mut Runtime<ViewerState>, key: &str| {
            let (x, y) = rt.find(key).expect("expected element key");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            let _ = rt.frame(0.0);
        };

        // Toggle focus from Remote -> Local -> Remote via seat.sock controls.
        click(&mut rt, "peers-toggle-focus");
        assert!(!rt.state.focus_is_remote());
        click(&mut rt, "peers-toggle-focus");
        assert!(rt.state.focus_is_remote());

        // Stop active session via seat.sock Stop button.
        click(&mut rt, "seat-stop-session");
        assert!(rt.state.active_seat_session().is_none());
        assert!(rt.find("seat-refresh").is_some());

        // Offline agent state surfaces clear guidance banner without spawning local capture.
        let mut offline = ViewerState::scene_peers();
        offline.seat_agent_connected = false;
        offline.seat_descriptor = None;
        offline.seat_agent_error = Some("No such file or directory".into());
        let mut rt_offline = Runtime::new(offline, view, (1280.0, 780.0), Env::new(true, 2.0));
        let _ = rt_offline.frame(0.0);
        assert!(rt_offline.find("seat-agent-offline-banner").is_some());
        assert!(rt_offline.find("seat-retry-agent").is_some());
    }

    #[test]
    fn onboarding_renders_all_unified_permission_rows_and_inline_kvm_banner() {
        let mut rt = Runtime::new(
            ViewerState::scene_onboarding(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        assert_eq!(rt.state.permissions.responsible_app, "Plugged-In Agent.app");
        assert_eq!(
            rt.state
                .permissions
                .display_title(PermissionKind::Accessibility),
            "Device Control and Data Access (Accessibility)"
        );
        for kind in PermissionKind::ALL {
            assert!(
                rt.find(&format!("perm-row-{}", kind.key())).is_some(),
                "missing permission row for {:?}",
                kind
            );
        }
        assert_eq!(
            rt.find("onboarding-reveal-finder").is_some(),
            cfg!(target_os = "macos")
        );
        assert_eq!(
            rt.find("onboarding-relaunch").is_some(),
            cfg!(target_os = "macos")
        );
        assert!(rt.find("perm-grant-screen-recording").is_some());

        // Clicking Grant in fixture mode flips ScreenRecording to Granted.
        let (x, y) = rt
            .find("perm-grant-screen-recording")
            .expect("grant button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        let _ = rt.frame(0.0);
        assert!(
            rt.state
                .permissions
                .is_granted(PermissionKind::ScreenRecording)
        );

        // Missing Accessibility surfaces inline banner inside KVM card.
        let mut peers = ViewerState::scene_peers();
        let perms = crate::state::fixture_permission_report(
            PermissionStatus::Missing,
            PermissionStatus::Granted,
            PermissionStatus::Missing,
        );
        peers.permissions = perms.clone();
        if let Some(desc) = peers.seat_descriptor.as_mut() {
            desc.permissions = perms;
            desc.readiness = SeatReadiness::NeedsConsent;
        }
        let mut rt_peers = Runtime::new(peers, view, (1280.0, 780.0), Env::new(true, 2.0));
        let _ = rt_peers.frame(0.0);
        assert!(rt_peers.find("kvm-accessibility-banner").is_some());
        assert!(rt_peers.find("kvm-grant-accessibility").is_some());
    }

    #[test]
    fn onboarding_view_shows_checking_permissions_while_probing() {
        let mut st = ViewerState::scene_onboarding();
        st.permissions = crate::state::pending_permission_report();
        st.permissions_probing = true;
        assert_eq!(onboarding_summary_line(&st), "Checking permissions...");

        let mut rt = Runtime::new(st, view, (1280.0, 780.0), Env::new(true, 2.0));
        let _ = rt.frame(0.0);
        assert!(rt.find("onboarding-summary").is_some());
        let before_rebuilds = rt.stats.rebuilds;

        rt.update(|s, _| {
            s.permissions_probing = false;
            s.permissions = crate::state::fixture_permission_report(
                PermissionStatus::Granted,
                PermissionStatus::Granted,
                PermissionStatus::Granted,
            );
        });
        let _ = rt.frame(0.0);
        assert!(rt.stats.rebuilds > before_rebuilds);
        assert!(onboarding_summary_line(&rt.state).contains("has every permission it needs"));
    }

    fn key_event(key: PhysicalKeyCode, pressed: bool, repeat: bool, mods: Mods) -> PhysicalInput {
        PhysicalInput::Key {
            key,
            mods,
            pressed,
            repeat,
            text: None,
            consumed_mods: Mods::default(),
        }
    }

    /// The first press of `key`, or its release.
    fn physical_key(key: PhysicalKeyCode, pressed: bool, mods: Mods) -> PhysicalInput {
        key_event(key, pressed, false, mods)
    }

    /// One auto-repeat of `key`, which is still held.
    fn repeated_key(key: PhysicalKeyCode, mods: Mods) -> PhysicalInput {
        key_event(key, true, true, mods)
    }

    /// The Command key of this platform: ⌘ on macOS, Ctrl elsewhere.
    fn command_key() -> PhysicalKeyCode {
        if cfg!(target_os = "macos") {
            PhysicalKeyCode::SuperLeft
        } else {
            PhysicalKeyCode::ControlLeft
        }
    }

    /// What Rune reports while only Command is held: `cmd` with `logo` on macOS, `cmd` with
    /// `ctrl` elsewhere.
    fn command_mods() -> Mods {
        if cfg!(target_os = "macos") {
            Mods {
                cmd: true,
                logo: true,
                ..Mods::default()
            }
        } else {
            Mods {
                cmd: true,
                ctrl: true,
                ..Mods::default()
            }
        }
    }

    const SHIFT: Mods = Mods {
        shift: true,
        cmd: false,
        alt: false,
        ctrl: false,
        logo: false,
    };

    fn with_shift(mods: Mods) -> Mods {
        Mods {
            shift: true,
            ..mods
        }
    }

    fn hid_of(key: PhysicalKeyCode) -> u16 {
        u16::from(keycode_to_hid(key).expect("mapped key"))
    }

    fn key_ups(rt: &Runtime<ViewerState>) -> usize {
        rt.state
            .wire_log
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    WireInput::Event {
                        kind: InputKind::KeyUp,
                        ..
                    }
                )
            })
            .count()
    }

    /// A viewer with the canvas mounted and focused by one finished click, and an empty wire
    /// log. Returns the canvas centre.
    #[test]
    fn native_fullscreen_uses_whole_viewport_only_while_live() {
        let (mut rt, _, _) = focused_viewer(ViewerState::scene_viewer_live());
        rt.set_full_screen(true);
        rt.frame(0.);
        rt.frame(0.);
        assert!(rt.find("fullscreen-viewer").is_some());
        assert_eq!(rt.state.viewport_size, [1280., 780.]);
        rt.set_full_screen(false);
        rt.frame(0.);
        assert!(rt.find("plugged-in-viewer-root").is_some());
        rt.set_full_screen(true);
        rt.update(|s, _| s.status = ConnectionStatus::Waiting);
        rt.frame(0.);
        assert!(rt.find("viewer-waiting").is_some());
    }

    fn focused_viewer(state: ViewerState) -> (Runtime<ViewerState>, f32, f32) {
        let mut rt = Runtime::new(state, view, (1280.0, 780.0), Env::new(true, 2.0));
        let _ = rt.frame(0.0);
        let (cx, cy) = rt.find("viewer-capture").expect("viewer-capture mounted");
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        let _ = rt.frame(1.0 / 60.0);
        assert!(
            !rt.state.remote_held.any(),
            "a finished click leaves nothing held on the host"
        );
        rt.state.wire_log.clear();
        (rt, cx, cy)
    }

    /// Deliver one physical event to the focused canvas.
    fn send(rt: &mut Runtime<ViewerState>, event: PhysicalInput) {
        rt.physical_input(event);
        let _ = rt.frame(1.0 / 60.0);
    }

    /// One edge of a modifier key as the host delivers it: the key event, which still
    /// carries the modifiers held before it, then the snapshot of the modifiers held after.
    fn modifier_edge(
        rt: &mut Runtime<ViewerState>,
        key: PhysicalKeyCode,
        pressed: bool,
        before: Mods,
        after: Mods,
    ) {
        send(rt, physical_key(key, pressed, before));
        send(rt, PhysicalInput::Modifiers(after));
    }

    #[test]
    fn intercepted_hud_shortcut_releases_its_modifier_and_sends_no_unpaired_key_up() {
        // Use 1:1 Physical profile so `command_key()` is forwarded immediately on all platforms.
        let mut s = ViewerState::scene_viewer_live();
        s.set_keyboard_profile(KeyboardProfile::Physical);
        let (mut rt, _, _) = focused_viewer(s);
        let command = hid_of(command_key());
        let none = Mods::default();
        let hud_before = rt.state.show_hud;

        // The modifier goes down first and is forwarded, as any key is.
        modifier_edge(&mut rt, command_key(), true, none, command_mods());
        assert_eq!(rt.state.wire_log, [WireInput::key_down(command)]);

        // `I` is taken locally. The host is released before the HUD toggles.
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyI, true, command_mods()),
        );
        assert_ne!(rt.state.show_hud, hud_before, "the shortcut still acts");
        assert_eq!(
            rt.state.wire_log,
            [WireInput::key_down(command), WireInput::ReleaseAll]
        );

        // `I` and the modifier come up: the host has no press left for either.
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyI, false, command_mods()),
        );
        modifier_edge(&mut rt, command_key(), false, command_mods(), none);
        assert_eq!(
            rt.state.wire_log,
            [WireInput::key_down(command), WireInput::ReleaseAll],
            "no KeyUp without a KeyDown reaches the host"
        );
        assert!(!rt.state.remote_held.any());
        assert!(rt.state.consumed_keys.is_empty());
    }

    #[test]
    fn shortcut_key_stays_local_while_it_repeats_after_its_modifier_comes_up() {
        let mut s = ViewerState::scene_viewer_live();
        s.set_keyboard_profile(KeyboardProfile::Physical);
        let (mut rt, _, _) = focused_viewer(s);
        let command = hid_of(command_key());
        let key_i = hid_of(PhysicalKeyCode::KeyI);
        let none = Mods::default();
        let hud_before = rt.state.show_hud;

        modifier_edge(&mut rt, command_key(), true, none, command_mods());
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyI, true, command_mods()),
        );
        let hud_toggled = rt.state.show_hud;
        assert_ne!(hud_toggled, hud_before);
        let taken = [WireInput::key_down(command), WireInput::ReleaseAll];
        assert_eq!(rt.state.wire_log, taken);

        // `I` repeats with Command still down: the shortcut does not strobe.
        send(&mut rt, repeated_key(PhysicalKeyCode::KeyI, command_mods()));
        assert_eq!(rt.state.show_hud, hud_toggled);

        // Command comes up first. `I` is still held and keeps repeating, now with no
        // modifier: the host must not see it typed.
        modifier_edge(&mut rt, command_key(), false, command_mods(), none);
        for _ in 0..3 {
            send(&mut rt, repeated_key(PhysicalKeyCode::KeyI, none));
        }
        send(&mut rt, physical_key(PhysicalKeyCode::KeyI, false, none));
        assert_eq!(
            rt.state.wire_log, taken,
            "no repeat and no release of the shortcut key reaches the host"
        );
        assert_eq!(rt.state.show_hud, hud_toggled);
        assert!(!rt.state.remote_held.any());
        assert!(rt.state.consumed_keys.is_empty());

        // The next press of `I` is a new decision: with no modifier it is typed.
        rt.state.wire_log.clear();
        send(&mut rt, physical_key(PhysicalKeyCode::KeyI, true, none));
        send(&mut rt, physical_key(PhysicalKeyCode::KeyI, false, none));
        assert_eq!(
            rt.state.wire_log,
            [WireInput::key_down(key_i), WireInput::key_up(key_i)]
        );
    }

    #[test]
    fn typed_key_stays_on_the_host_while_it_repeats_after_the_modifier_goes_down() {
        let mut s = ViewerState::scene_viewer_live();
        s.set_keyboard_profile(KeyboardProfile::Physical);
        let (mut rt, _, _) = focused_viewer(s);
        let command = hid_of(command_key());
        let key_i = hid_of(PhysicalKeyCode::KeyI);
        let none = Mods::default();
        let hud_before = rt.state.show_hud;

        // `I` is typed and repeats on the host (`KeyTranslator` deduplicates repeat KeyDowns
        // because the remote OS generates auto-repeat natively while held).
        send(&mut rt, physical_key(PhysicalKeyCode::KeyI, true, none));
        send(&mut rt, repeated_key(PhysicalKeyCode::KeyI, none));
        // Command goes down while `I` is still repeating. The repeats now carry Command, but
        // this press of `I` was the host's: no shortcut, and nothing is released.
        modifier_edge(&mut rt, command_key(), true, none, command_mods());
        send(&mut rt, repeated_key(PhysicalKeyCode::KeyI, command_mods()));
        assert_eq!(rt.state.show_hud, hud_before, "a repeat starts no shortcut");
        assert!(
            !rt.state.wire_log.contains(&WireInput::ReleaseAll),
            "nothing is released under a key the host holds: {:?}",
            rt.state.wire_log
        );
        assert!(rt.state.remote_held.key_down(key_i));
        assert!(rt.state.remote_held.key_down(command));
        assert!(rt.state.consumed_keys.is_empty());

        // Both come up and each press gets exactly one release.
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyI, false, command_mods()),
        );
        modifier_edge(&mut rt, command_key(), false, command_mods(), none);
        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::key_down(key_i),
                WireInput::key_down(command),
                WireInput::key_up(key_i),
                WireInput::key_up(command),
            ]
        );
        assert!(!rt.state.remote_held.any());
    }

    #[test]
    fn lost_modifier_key_up_is_reconciled_from_the_modifier_snapshot() {
        let mut s = ViewerState::scene_viewer_live();
        s.set_keyboard_profile(KeyboardProfile::Physical);
        let (mut rt, _, _) = focused_viewer(s);
        let command = hid_of(command_key());
        let shift = hid_of(PhysicalKeyCode::ShiftLeft);
        let key_a = hid_of(PhysicalKeyCode::KeyA);
        let key_c = hid_of(PhysicalKeyCode::KeyC);
        let none = Mods::default();

        // Command+I is taken locally: ReleaseAll fires and `key_translator` resets cleanly so
        // the next ordinary key is a bare `C` even if Command's KeyUp was lost.
        modifier_edge(&mut rt, command_key(), true, none, command_mods());
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyI, true, command_mods()),
        );
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyI, false, command_mods()),
        );
        send(&mut rt, PhysicalInput::Modifiers(none));

        send(&mut rt, physical_key(PhysicalKeyCode::KeyC, true, none));
        send(&mut rt, physical_key(PhysicalKeyCode::KeyC, false, none));
        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::key_down(command),
                WireInput::ReleaseAll,
                WireInput::key_down(key_c),
                WireInput::key_up(key_c),
            ]
        );
        assert!(!rt.state.remote_held.any());
        assert!(rt.state.key_translator.virtual_held().is_empty());

        // A modifier the host holds: Shift goes down, `A` is typed, and the KeyUp of Shift is
        // lost. The snapshot reconciles physical Shift through `KeyTranslator` and releases it.
        rt.state.wire_log.clear();
        modifier_edge(&mut rt, PhysicalKeyCode::ShiftLeft, true, none, SHIFT);
        send(&mut rt, physical_key(PhysicalKeyCode::KeyA, true, SHIFT));
        send(&mut rt, physical_key(PhysicalKeyCode::KeyA, false, SHIFT));
        send(&mut rt, PhysicalInput::Modifiers(none));
        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::key_down(shift),
                WireInput::key_down(key_a),
                WireInput::key_up(key_a),
                WireInput::key_up(shift),
            ]
        );
        assert!(!rt.state.remote_held.any());
        assert!(rt.state.key_translator.physical_held().is_empty());
        assert!(rt.state.key_translator.virtual_held().is_empty());
    }

    #[test]
    fn command_shift_shortcut_forgets_only_the_modifier_that_came_up() {
        let mut s = ViewerState::scene_viewer_live();
        s.set_keyboard_profile(KeyboardProfile::MacToLinux);
        let (mut rt, _, _) = focused_viewer(s);
        let left_ctrl = u16::from(plugged_in_protocol::hid::KEY_LEFT_CTRL);
        let shift = hid_of(PhysicalKeyCode::ShiftLeft);
        let key_c = hid_of(PhysicalKeyCode::KeyC);
        let none = Mods::default();
        let cmd_only = Mods {
            cmd: true,
            logo: true,
            ..Mods::default()
        };
        let both = with_shift(cmd_only);

        // Hold physical Cmd (`SuperLeft`) + Shift (`ShiftLeft`) in MacToLinux:
        // Cmd is pending (emits nothing); Shift goes down on the host.
        modifier_edge(&mut rt, PhysicalKeyCode::SuperLeft, true, none, cmd_only);
        modifier_edge(&mut rt, PhysicalKeyCode::ShiftLeft, true, cmd_only, both);
        assert_eq!(rt.state.wire_log, [WireInput::key_down(shift)]);

        // Shift comes up and its KeyUp is lost. Cmd stays down!
        send(&mut rt, PhysicalInput::Modifiers(cmd_only));
        assert_eq!(
            rt.state.wire_log,
            [WireInput::key_down(shift), WireInput::key_up(shift)]
        );

        // `C` follows with Cmd still held: host sees Ctrl+C (NOT Ctrl+Shift+C).
        send(&mut rt, physical_key(PhysicalKeyCode::KeyC, true, cmd_only));
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyC, false, cmd_only),
        );
        modifier_edge(&mut rt, PhysicalKeyCode::SuperLeft, false, cmd_only, none);
        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::key_down(shift),
                WireInput::key_up(shift),
                WireInput::key_down(left_ctrl),
                WireInput::key_down(key_c),
                WireInput::key_up(key_c),
                WireInput::key_up(left_ctrl),
            ]
        );
        assert!(!rt.state.remote_held.any());
        assert!(rt.state.key_translator.physical_held().is_empty());
        assert!(rt.state.key_translator.virtual_held().is_empty());
    }

    #[test]
    fn both_shift_keys_keep_their_sides_until_the_family_comes_up() {
        let left = hid_of(PhysicalKeyCode::ShiftLeft);
        let right = hid_of(PhysicalKeyCode::ShiftRight);
        let none = Mods::default();
        // Either side can be the one whose KeyUp is lost.
        for (lost, lost_hid, seen, seen_hid) in [
            (
                PhysicalKeyCode::ShiftLeft,
                left,
                PhysicalKeyCode::ShiftRight,
                right,
            ),
            (
                PhysicalKeyCode::ShiftRight,
                right,
                PhysicalKeyCode::ShiftLeft,
                left,
            ),
        ] {
            let (mut rt, _, _) = focused_viewer(ViewerState::scene_viewer_live());
            // Left goes down and raises the family. Right follows: the family is already
            // down, so the host sends no new snapshot.
            modifier_edge(&mut rt, PhysicalKeyCode::ShiftLeft, true, none, SHIFT);
            send(
                &mut rt,
                physical_key(PhysicalKeyCode::ShiftRight, true, SHIFT),
            );
            let both_down = [WireInput::key_down(left), WireInput::key_down(right)];
            assert_eq!(rt.state.wire_log, both_down);

            // `lost` comes up and its KeyUp is lost. Shift is still down, and a snapshot
            // that says so cannot tell which side: both stay held.
            send(&mut rt, PhysicalInput::Modifiers(SHIFT));
            assert_eq!(rt.state.wire_log, both_down, "lost {lost:?}");
            assert!(rt.state.remote_held.key_down(left) && rt.state.remote_held.key_down(right));

            // `seen` comes up with its KeyUp. The family is up now, so `lost` is up too.
            modifier_edge(&mut rt, seen, false, SHIFT, none);
            assert_eq!(
                rt.state.wire_log,
                [
                    WireInput::key_down(left),
                    WireInput::key_down(right),
                    WireInput::key_up(seen_hid),
                    WireInput::key_up(lost_hid),
                ],
                "lost {lost:?}"
            );
            assert!(!rt.state.remote_held.any());
        }
    }

    #[test]
    fn switching_tab_with_keys_held_on_the_canvas_releases_them() {
        let (mut rt, _, _) = focused_viewer(ViewerState::scene_viewer_live());
        let shift = Mods {
            shift: true,
            ..Mods::default()
        };
        rt.physical_input(physical_key(PhysicalKeyCode::ShiftLeft, true, shift));
        rt.physical_input(physical_key(PhysicalKeyCode::KeyA, true, shift));
        let _ = rt.frame(2.0 / 60.0);
        assert_eq!(rt.state.wire_log.len(), 2);
        assert!(rt.state.remote_held.any());

        let (x, y) = rt.find("tab-topology").expect("topology tab button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        let _ = rt.frame(3.0 / 60.0);
        assert_eq!(rt.state.tab, ShellTab::Topology);
        assert!(!rt.state.remote_held.any());
        let after: Vec<_> = rt.state.wire_log[2..]
            .iter()
            .filter(|e| !e.is_pointer_position())
            .collect();
        assert!(
            !after.is_empty() && after.iter().all(|e| **e == WireInput::ReleaseAll),
            "leaving the Viewer sends ReleaseAll and nothing else: {after:?}"
        );

        // The keys come up with the canvas gone: nothing is left to release, nothing is sent.
        let sent = rt.state.wire_log.len();
        rt.physical_input(physical_key(PhysicalKeyCode::KeyA, false, shift));
        rt.physical_input(physical_key(
            PhysicalKeyCode::ShiftLeft,
            false,
            Mods::default(),
        ));
        let _ = rt.frame(4.0 / 60.0);
        assert_eq!(rt.state.wire_log.len(), sent);
        assert_eq!(key_ups(&rt), 0);
    }

    #[test]
    fn canvas_drag_places_the_cursor_first_and_focus_loss_releases_the_button() {
        let (mut rt, cx, cy) = focused_viewer(ViewerState::scene_viewer_live());
        let button_ups = |rt: &Runtime<ViewerState>| {
            rt.state
                .wire_log
                .iter()
                .filter(|e| **e == WireInput::button(false))
                .count()
        };

        rt.pointer_down(cx + 12.0, cy + 8.0);
        let _ = rt.frame(2.0 / 60.0);
        let press = rt
            .state
            .wire_log
            .iter()
            .position(|e| *e == WireInput::button(true))
            .expect("the press is forwarded");
        assert!(
            press > 0 && rt.state.wire_log[press - 1].is_pointer_position(),
            "the host cursor goes under the press before the button goes down: {:?}",
            rt.state.wire_log
        );
        assert!(rt.state.remote_held.button_down());

        // The window loses focus mid-drag. Rune ends the gesture and the canvas hears
        // FocusLost: the host no longer holds the button.
        rt.window_focus(false);
        let _ = rt.frame(3.0 / 60.0);
        assert!(!rt.state.remote_held.any());
        assert!(rt.state.wire_log[press..].contains(&WireInput::ReleaseAll));
        let ups = button_ups(&rt);
        assert!(ups <= 1, "at most one release for one press");

        // The physical release arrives later and is not sent a second time.
        rt.pointer_up(cx + 12.0, cy + 8.0);
        let _ = rt.frame(4.0 / 60.0);
        assert_eq!(button_ups(&rt), ups);
        assert!(!rt.state.remote_held.any());
    }

    #[test]
    fn press_on_the_letterbox_bars_is_not_forwarded() {
        // A portrait stream in the landscape canvas leaves wide bars left and right.
        let mut portrait = ViewerState::scene_viewer_live();
        portrait.telemetry.width = 1080;
        portrait.telemetry.height = 1920;
        let (mut rt, cx, cy) = focused_viewer(portrait);

        let [w, h] = rt.state.viewport_size;
        assert!(
            local_to_stream_norm(20.0, h * 0.5, w, h, 1080, 1920).is_none(),
            "x = 20 is on the left bar of a {w} x {h} canvas"
        );
        let bar_x = cx - w * 0.5 + 20.0;
        rt.pointer_down(bar_x, cy);
        let _ = rt.frame(2.0 / 60.0);
        rt.pointer_up(bar_x, cy);
        let _ = rt.frame(3.0 / 60.0);
        assert!(
            rt.state.wire_log.is_empty(),
            "a click with no host position must not press at the old cursor position: {:?}",
            rt.state.wire_log
        );
        assert!(!rt.state.remote_held.any());
    }

    #[test]
    fn flight_recorder_hotkey_sets_notice_without_conflict() {
        let mut rt = Runtime::new(
            ViewerState::scene_viewer_live(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.state.notice.is_none());

        // Focus the viewer canvas so ancestor `on_key_preview(handle_shortcut)` receives key events.
        let (x, y) = rt.find("viewer-capture").expect("viewer-capture");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        let _ = rt.frame(0.0);

        // Plain Cmd+D (without Shift) must not trigger flight recorder dump.
        rt.key(rune::KeyEvent {
            key: rune::Key::Command('d'),
            mods: rune::Mods {
                cmd: true,
                ..rune::Mods::default()
            },
        });
        let _ = rt.frame(0.0);
        assert!(rt.state.notice.is_none());

        // Cmd+Shift+D triggers the flight recorder dump and surfaces a status notice.
        rt.key(rune::KeyEvent {
            key: rune::Key::Command('d'),
            mods: rune::Mods {
                cmd: true,
                shift: true,
                ..rune::Mods::default()
            },
        });
        let _ = rt.frame(0.0);
        assert!(
            rt.state
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("Flight recorder dump"))
        );
    }

    fn click(rt: &mut Runtime<ViewerState>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("missing element {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        let _ = rt.frame(0.0);
    }

    /// A live viewer whose session was just lost.
    fn lost_viewer() -> ViewerState {
        let mut s = ViewerState::scene_viewer_live();
        s.note_disconnected(
            "QUIC transport idle timeout".into(),
            Some("maybe".into()),
            "192.168.0.65:24940".parse().ok(),
        );
        s.notice = Some("Screen session with maybe disconnected".into());
        s
    }

    #[test]
    fn disconnected_card_shows_reason_reconnect_and_dismiss_and_mounts_no_canvas() {
        let mut rt = Runtime::new(lost_viewer(), view, (1280.0, 780.0), Env::new(true, 2.0));
        let _ = rt.frame(0.0);
        for key in [
            "viewer-disconnected",
            "viewer-disconnect-card",
            "viewer-disconnect-reason",
            "viewer-reconnect-button",
            "viewer-disconnect-dismiss",
        ] {
            assert!(rt.find(key).is_some(), "missing {key}");
        }
        // No canvas, so no key, button or pointer move can be forwarded. No stream HUD.
        for key in [
            "viewer-capture",
            "native-video-surface",
            "hardware-cursor-overlay",
            "hud-bar",
            "viewer-reconnecting-banner",
            "viewer-waiting",
        ] {
            assert!(rt.find(key).is_none(), "unexpected {key}");
        }
        assert_eq!(
            disconnect_card_reason(&rt.state.reconnect),
            "QUIC transport idle timeout"
        );
        assert_eq!(
            disconnect_card_peer(&rt.state.reconnect),
            "maybe (192.168.0.65:24940)"
        );

        // Reconnect with no live session behind it: an honest refusal on the same card.
        click(&mut rt, "viewer-reconnect-button");
        assert_eq!(rt.state.status, ConnectionStatus::Disconnected);
        assert!(!rt.state.reconnect.in_flight);
        assert!(rt.state.notice.is_none(), "the stale banner is cleared");
        assert!(disconnect_card_reason(&rt.state.reconnect).contains("fixture mode"));
        assert!(rt.find("viewer-disconnect-card").is_some());
        assert!(rt.find("viewer-capture").is_none());
        assert!(rt.state.wire_log.is_empty(), "{:?}", rt.state.wire_log);

        // Dismiss: back to the waiting view, with nothing left of the lost session.
        click(&mut rt, "viewer-disconnect-dismiss");
        assert_eq!(rt.state.status, ConnectionStatus::Waiting);
        assert!(rt.find("viewer-disconnect-card").is_none());
        assert!(rt.find("viewer-waiting").is_some());
        assert_eq!(rt.state.reconnect.reason, None);
        assert_eq!(rt.state.reconnect.last_peer_label, None);
    }

    #[test]
    fn disconnect_card_texts_fall_back_when_peer_or_reason_is_unknown() {
        let mut reconnect = ReconnectUiState::default();
        assert_eq!(disconnect_card_peer(&reconnect), "the remote peer");
        assert_eq!(
            disconnect_card_reason(&reconnect),
            "The screen session ended."
        );
        reconnect.last_peer_addr = "10.0.0.7:24940".parse().ok();
        assert_eq!(disconnect_card_peer(&reconnect), "10.0.0.7:24940");
        // A label that is only the address is not printed twice.
        reconnect.last_peer_label = Some("10.0.0.7:24940".into());
        assert_eq!(disconnect_card_peer(&reconnect), "10.0.0.7:24940");
        reconnect.in_flight = true;
        assert!(disconnect_card_reason(&reconnect).contains("fresh authorization"));
        reconnect.reason = Some("  ".into());
        assert!(disconnect_card_reason(&reconnect).contains("fresh authorization"));
    }

    #[test]
    fn reconnect_button_is_disabled_while_the_request_is_in_flight() {
        use crate::receiver::{RuneScreenShareHost, ViewerScope};
        use crate::state::SessionHandle;
        use plugged_in_desktop_surface::RuneVideoBridge;
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};

        // A production-shaped session with no signalling owner. Its result is queued on an
        // app that never runs, so the request stays in flight for the whole test.
        let app = rune::App::new(rune::AppSpec::new(
            "reconnect-in-flight-test",
            (640.0, 480.0),
            ViewerState::default,
            view,
        ));
        let handle = app.handle();
        let host = RuneScreenShareHost::new(
            rune::NativeSurface::new(),
            Arc::new(Mutex::new(RuneVideoBridge::without_wgpu())),
            handle.clone(),
            ViewerScope::shared(),
        );
        let session = SessionHandle::new(
            host,
            None,
            None,
            handle,
            Arc::new(AtomicBool::new(false)),
            None,
        );
        let mut state = lost_viewer();
        state.session = Some(session.clone());
        let mut rt = Runtime::new(state, view, (1280.0, 780.0), Env::new(true, 2.0));
        let _ = rt.frame(0.0);

        click(&mut rt, "viewer-reconnect-button");
        assert_eq!(rt.state.status, ConnectionStatus::Reconnecting);
        assert!(rt.state.reconnect.in_flight);
        assert!(rt.state.notice.is_none());
        let seq = rt.state.reconnect.request_seq();
        // The card stays, with its Dismiss button, under the banner. Still no canvas.
        for key in [
            "viewer-reconnecting-banner",
            "viewer-disconnect-card",
            "viewer-reconnect-button",
            "viewer-disconnect-dismiss",
        ] {
            assert!(rt.find(key).is_some(), "missing {key}");
        }
        assert!(rt.find("viewer-capture").is_none());
        assert_eq!(reconnecting_headline(&rt.state.reconnect), "Reconnecting");

        // The button is disabled: more clicks send no second request.
        click(&mut rt, "viewer-reconnect-button");
        click(&mut rt, "viewer-reconnect-button");
        assert_eq!(rt.state.reconnect.request_seq(), seq);
        assert!(rt.state.reconnect.in_flight);
        // No viewer was attached: there is no grant here to attach one from.
        assert!(session.active_pinned_viewer().is_none());

        // Dismiss gives up on the request.
        click(&mut rt, "viewer-disconnect-dismiss");
        assert_eq!(rt.state.status, ConnectionStatus::Waiting);
        assert!(!rt.state.reconnect.in_flight);
        assert!(rt.find("viewer-reconnecting-banner").is_none());
        let _ = session.teardown();
    }

    #[test]
    fn reconnecting_banner_shows_the_attempt_counter_and_blocks_canvas_input() {
        use crate::receiver::{RecoveryStatus, ViewerScope, recovery_status_update};

        let (mut rt, cx, cy) = focused_viewer(ViewerState::scene_viewer_live());
        assert!(rt.find("viewer-reconnecting-banner").is_none());
        rt.physical_input(physical_key(PhysicalKeyCode::KeyA, true, Mods::default()));
        let _ = rt.frame(2.0 / 60.0);
        assert!(rt.state.remote_held.any());
        rt.state.wire_log.clear();

        // The recovery owner reports attempt 2 of 5.
        rt.update(|s, _| {
            let update = recovery_status_update(
                ViewerScope::shared(),
                RecoveryStatus::Reconnecting {
                    attempt: 2,
                    max_attempts: 5,
                    next_retry_ms: Some(1_500),
                    reason: Some("network path changed".into()),
                },
            );
            assert!(update(s));
        });
        let _ = rt.frame(3.0 / 60.0);
        assert_eq!(rt.state.status, ConnectionStatus::Reconnecting);
        assert!(rt.find("viewer-reconnecting-banner").is_some());
        assert!(
            rt.find("viewer-capture").is_some(),
            "the stream stays under the banner"
        );
        assert!(rt.find("viewer-disconnect-card").is_none());
        assert!(rt.find("hardware-cursor-overlay").is_none());
        assert_eq!(
            reconnecting_headline(&rt.state.reconnect),
            "Reconnecting (attempt 2 / 5)"
        );
        assert_eq!(
            reconnecting_detail(&rt.state.reconnect).as_deref(),
            Some("network path changed · next attempt in 1.5 s")
        );
        // What the host held was released once, when the recovery began.
        assert_eq!(rt.state.wire_log, [WireInput::ReleaseAll]);
        assert!(!rt.state.remote_held.any());
        rt.state.wire_log.clear();

        // Keys, pointer moves, clicks and scrolling on the canvas: nothing reaches the host,
        // and the pointer predicts no cursor.
        let override_before = rt.state.cursor.local_override_until_us;
        rt.physical_input(physical_key(PhysicalKeyCode::KeyA, false, Mods::default()));
        rt.physical_input(physical_key(PhysicalKeyCode::KeyB, true, Mods::default()));
        rt.physical_input(physical_key(PhysicalKeyCode::KeyB, false, Mods::default()));
        let (cx, cy) = rt.find("viewer-capture").unwrap_or((cx, cy));
        rt.pointer_move(cx + 30.0, cy + 20.0);
        rt.pointer_down(cx + 30.0, cy + 20.0);
        rt.pointer_move(cx + 50.0, cy + 30.0);
        rt.pointer_up(cx + 50.0, cy + 30.0);
        rt.wheel(cx + 50.0, cy + 30.0, -3.0);
        let _ = rt.frame(4.0 / 60.0);
        assert!(
            rt.state.wire_log.is_empty(),
            "input was forwarded while reconnecting: {:?}",
            rt.state.wire_log
        );
        assert!(!rt.state.remote_held.any());
        assert_eq!(rt.state.cursor.local_override_until_us, override_before);

        // Recovered: the banner goes and the canvas forwards again.
        rt.update(|s, _| {
            assert!(recovery_status_update(
                ViewerScope::shared(),
                RecoveryStatus::Live
            )(s));
        });
        let _ = rt.frame(5.0 / 60.0);
        assert_eq!(rt.state.status, ConnectionStatus::Live);
        assert!(rt.find("viewer-reconnecting-banner").is_none());
        let (cx, cy) = rt.find("viewer-capture").expect("viewer-capture mounted");
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        let _ = rt.frame(6.0 / 60.0);
        rt.physical_input(physical_key(PhysicalKeyCode::KeyB, true, Mods::default()));
        let _ = rt.frame(7.0 / 60.0);
        assert!(
            rt.state
                .wire_log
                .contains(&WireInput::key_down(hid_of(PhysicalKeyCode::KeyB))),
            "{:?}",
            rt.state.wire_log
        );
    }

    #[test]
    fn reconnecting_banner_text_omits_the_counter_without_a_known_limit() {
        // `ReconnectUiState` keeps its request number to itself, so it is built from its
        // default and never with a struct literal outside `state`.
        let mut reconnect = ReconnectUiState::default();
        assert_eq!(reconnecting_headline(&reconnect), "Reconnecting");
        reconnect.attempt = 1;
        assert_eq!(reconnecting_headline(&reconnect), "Reconnecting");
        assert_eq!(reconnecting_detail(&reconnect), None);
        reconnect.max_attempts = 3;
        assert_eq!(
            reconnecting_headline(&reconnect),
            "Reconnecting (attempt 1 / 3)"
        );
        reconnect.next_retry_ms = Some(250);
        assert_eq!(
            reconnecting_detail(&reconnect).as_deref(),
            Some("next attempt in 0.2 s")
        );
        reconnect.next_retry_ms = None;
        reconnect.reason = Some("host unreachable".into());
        assert_eq!(
            reconnecting_detail(&reconnect).as_deref(),
            Some("host unreachable")
        );
    }

    #[test]
    fn relay_cap_banner_shows_only_while_capped_recovery_clamps_the_stream() {
        let mut rt = Runtime::new(
            ViewerState::scene_viewer_relayed(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.state.telemetry.route.is_capped_recovery());
        assert!(rt.find("viewer-relay-cap-banner").is_some());
        assert!(
            rt.find("viewer-capture").is_some(),
            "the stream stays mounted"
        );
        let banner = rt
            .state
            .telemetry
            .route
            .cap_banner()
            .expect("capped route has banner text");
        assert!(banner.contains("Relayed · Low-Bandwidth"), "{banner}");
        assert!(
            banner.contains("1.5 Mbps") && banner.contains("30 fps"),
            "{banner}"
        );

        let mut direct = Runtime::new(
            ViewerState::scene_viewer_live(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = direct.frame(0.0);
        assert!(!direct.state.telemetry.route.is_capped_recovery());
        assert_eq!(direct.state.telemetry.route.cap_banner(), None);
        assert!(direct.find("viewer-relay-cap-banner").is_none());
        assert!(direct.find("viewer-stage").is_none());
    }

    #[test]
    fn idle_cursor_reconcile_mounts_takeover_overlay_moves_live_and_rebuilds_to_hide_it() {
        use crate::state::LOCAL_CURSOR_AUTHORITY_US;
        use plugged_in_session::CursorUpdate;

        let mut rt = Runtime::new(
            ViewerState::scene_viewer_live(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        rt.check_live_only(false);
        let _ = rt.frame(0.0);
        let _ = rt.frame(1.0 / 60.0);

        // Local control inside the video: single native cursor, no remote overlay mounted.
        let t0 = 9_000_000;
        rt.update_if(move |s, _| {
            s.apply_local_pointer(0.80, 0.20, t0);
            false
        });
        let echo = CursorUpdate {
            visible: true,
            norm_x: 0.30,
            norm_y: 0.70,
            shape_id: 1,
            seq: 913,
            ..CursorUpdate::default()
        };
        rt.update_if(move |s, _| s.apply_remote_cursor(echo, t0 + 20_000));
        let _ = rt.frame(2.0 / 60.0);
        assert!(rt.find("hardware-cursor-overlay").is_none());

        // Once the 150 ms idle window expires, the distant remote cursor at (0.30, 0.70) triggers
        // physical host mouse takeover and mounts the remote overlay once.
        let rebuilds_before_takeover = rt.stats.rebuilds;
        rt.update_if(move |s, _| s.reconcile_idle_cursor(t0 + LOCAL_CURSOR_AUTHORITY_US));
        let _ = rt.frame(3.0 / 60.0);
        assert!(rt.stats.rebuilds > rebuilds_before_takeover);
        assert!(rt.state.host_takeover.is_takeover());
        let (x0, y0) = rt
            .find("hardware-cursor-overlay")
            .expect("host takeover mounts the remote cursor overlay");

        // Subsequent remote moves while in takeover move the overlay via Live without rebuilding.
        let rebuilds = rt.stats.rebuilds;
        let moved = CursorUpdate {
            visible: true,
            norm_x: 0.15,
            norm_y: 0.85,
            seq: 914,
            ..echo
        };
        rt.update_if(move |s, _| s.apply_remote_cursor(moved, t0 + 2 * LOCAL_CURSOR_AUTHORITY_US));
        let _ = rt.frame(4.0 / 60.0);
        assert_eq!(
            rt.stats.rebuilds, rebuilds,
            "a takeover PICR move must not re-run view"
        );
        let (x1, y1) = rt
            .find("hardware-cursor-overlay")
            .expect("overlay stays mounted");
        assert!(
            x1 < x0 && y1 > y0,
            "moved left and down: ({x0},{y0}) -> ({x1},{y1})"
        );

        // When the host hides its cursor, the view rebuilds and unmounts the overlay.
        let hidden = CursorUpdate {
            visible: false,
            seq: 915,
            ..moved
        };
        rt.update_if(move |s, _| s.apply_remote_cursor(hidden, t0 + 3 * LOCAL_CURSOR_AUTHORITY_US));
        let _ = rt.frame(5.0 / 60.0);
        assert!(
            rt.stats.rebuilds > rebuilds,
            "a hidden host cursor must rebuild to unmount the overlay"
        );
        assert!(rt.find("hardware-cursor-overlay").is_none());
    }

    #[test]
    fn discrete_wheel_single_notch_encodes_120_and_syncs_mouse_abs_first() {
        let (mut rt, cx, cy) = focused_viewer(ViewerState::scene_viewer_live());
        rt.state.last_synced_abs = None;
        rt.state.wire_log.clear();

        let line_points = if cfg!(target_os = "linux") {
            120.0
        } else {
            40.0
        };
        let mut ev = WheelEvent::default();
        ev.x = cx;
        ev.y = cy;
        ev.dy = line_points;
        ev.ticks = Some(1.0);
        ev.precise = false;
        rt.wheel_event(ev);
        let _ = rt.frame(2.0 / 60.0);

        assert_eq!(
            rt.state.wire_log.len(),
            2,
            "first discrete wheel with unsynced abs must emit MouseAbs + ScrollDiscrete: {:?}",
            rt.state.wire_log
        );
        assert!(rt.state.wire_log[0].is_pointer_position());
        assert_eq!(
            rt.state.wire_log[1],
            WireInput::Event {
                kind: InputKind::ScrollDiscrete,
                code: 0,
                val_a: 0,
                val_b: 120,
            }
        );

        // Second notch at the exact same position emits only ScrollDiscrete (no redundant MouseAbs).
        rt.state.wire_log.clear();
        rt.wheel_event(ev);
        let _ = rt.frame(3.0 / 60.0);
        assert_eq!(
            rt.state.wire_log,
            [WireInput::Event {
                kind: InputKind::ScrollDiscrete,
                code: 0,
                val_a: 0,
                val_b: 120,
            }]
        );
    }

    #[test]
    fn continuous_wheel_packs_finger_momentum_and_cancelled_phases() {
        let (mut rt, cx, cy) = focused_viewer(ViewerState::scene_viewer_live());
        // Pre-sync at centre so we inspect only ScrollContinuous packets cleanly.
        rt.pointer_move(cx, cy);
        let _ = rt.frame(2.0 / 60.0);
        rt.state.wire_log.clear();

        let cases = [
            (GesturePhase::Began, false, false, 0x0002_u16),
            (GesturePhase::Moved, false, false, 0x0003_u16),
            (GesturePhase::Ended, false, false, 0x0004_u16),
            (GesturePhase::Moved, true, false, 0x0300_u16),
            (GesturePhase::Ended, false, true, 0x0005_u16),
        ];

        for (phase, momentum, cancelled, expected_code) in cases {
            rt.state.wire_log.clear();
            let mut ev = WheelEvent::default();
            ev.x = cx;
            ev.y = cy;
            ev.dx = 1.5;
            ev.dy = -2.25;
            ev.precise = true;
            ev.phase = phase;
            ev.momentum = momentum;
            ev.cancelled = cancelled;
            rt.wheel_event(ev);
            let _ = rt.frame(3.0 / 60.0);
            assert_eq!(
                rt.state.wire_log,
                [WireInput::Event {
                    kind: InputKind::ScrollContinuous,
                    code: expected_code,
                    val_a: 384,
                    val_b: -576,
                }],
                "phase={phase:?} momentum={momentum} cancelled={cancelled}"
            );
        }
    }

    #[test]
    fn pinch_sequence_encodes_phases_q16_deltas_and_skips_zero_moved() {
        let (mut rt, cx, cy) = focused_viewer(ViewerState::scene_viewer_live());
        rt.pointer_move(cx, cy);
        let _ = rt.frame(2.0 / 60.0);
        rt.state.wire_log.clear();

        let rebuilds = rt.stats.rebuilds;
        let sequence = [
            MagnifyEvent::new(0.0).at(cx, cy).phase(GesturePhase::Began),
            MagnifyEvent::new(0.25)
                .at(cx, cy)
                .phase(GesturePhase::Moved),
            MagnifyEvent::new(0.0).at(cx, cy).phase(GesturePhase::Moved),
            MagnifyEvent::new(-0.10)
                .at(cx, cy)
                .phase(GesturePhase::Moved),
            MagnifyEvent::new(0.0).at(cx, cy).phase(GesturePhase::Ended),
        ];
        for (i, ev) in sequence.into_iter().enumerate() {
            rt.magnify_event(ev);
            let _ = rt.frame(1.0 / 60.0);
            assert_eq!(
                rt.stats.rebuilds, rebuilds,
                "pinch event #{i} must stay live_only"
            );
        }
        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Began, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Changed, ScrollPhase::None),
                    val_a: 16_384,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Changed, ScrollPhase::None),
                    val_a: -6_554,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Ended, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
            ]
        );
    }

    #[test]
    fn pinch_cancelled_and_non_finite_deltas_encode_safely() {
        let (mut rt, cx, cy) = focused_viewer(ViewerState::scene_viewer_live());
        rt.pointer_move(cx, cy);
        let _ = rt.frame(2.0 / 60.0);
        rt.state.wire_log.clear();

        rt.magnify_event(
            MagnifyEvent::new(f32::NAN)
                .at(cx, cy)
                .phase(GesturePhase::Began),
        );
        let _ = rt.frame(3.0 / 60.0);
        rt.magnify_event(
            MagnifyEvent::new(f32::INFINITY)
                .at(cx, cy)
                .phase(GesturePhase::Moved),
        );
        let _ = rt.frame(4.0 / 60.0);
        rt.magnify_event(
            MagnifyEvent::new(f32::NEG_INFINITY)
                .at(cx, cy)
                .phase(GesturePhase::Ended)
                .cancelled(true),
        );
        let _ = rt.frame(5.0 / 60.0);

        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Began, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Cancelled, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
            ]
        );

        assert_eq!(encode_magnify_delta_q16(f32::NAN), 0);
        assert_eq!(encode_magnify_delta_q16(f32::INFINITY), 0);
        assert_eq!(encode_magnify_delta_q16(f32::NEG_INFINITY), 0);
        assert_eq!(encode_magnify_delta_q16(0.25), 16_384);
        assert_eq!(encode_magnify_delta_q16(-0.10), -6_554);
        assert_eq!(encode_magnify_delta_q16(f32::MAX), i32::MAX);
        assert_eq!(encode_magnify_delta_q16(f32::MIN), i32::MIN);
    }

    #[test]
    fn pinch_began_with_nonzero_delta_emits_began_zero_then_changed() {
        let (mut rt, cx, cy) = focused_viewer(ViewerState::scene_viewer_live());
        rt.pointer_move(cx, cy);
        let _ = rt.frame(2.0 / 60.0);
        rt.state.wire_log.clear();

        rt.magnify_event(
            MagnifyEvent::new(0.25)
                .at(cx, cy)
                .phase(GesturePhase::Began),
        );
        let _ = rt.frame(3.0 / 60.0);
        rt.magnify_event(MagnifyEvent::new(0.0).at(cx, cy).phase(GesturePhase::Ended));
        let _ = rt.frame(4.0 / 60.0);

        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Began, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Changed, ScrollPhase::None),
                    val_a: 16_384,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Ended, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
            ]
        );
    }

    #[test]
    fn pinch_wheel_true_routes_ctrl_wheel_to_scroll_and_emits_no_gesture_pinch() {
        let outcome = encode_magnify_event(
            MagnifyInput {
                x: 640.0,
                y: 360.0,
                delta: 0.2,
                phase: GesturePhase::Moved,
                cancelled: false,
                wheel: true,
            },
            1280.0,
            720.0,
            1920,
            1080,
            None,
            false,
        );
        assert_eq!(outcome, PinchEncodeOutcome::Ignored);

        // Notched mouse wheel Ctrl+wheel via TestRuntime::pinch_wheel -> ScrollDiscrete (120).
        let (mut rt, cx, cy) = focused_viewer(ViewerState::scene_viewer_live());
        rt.pointer_move(cx, cy);
        let _ = rt.frame(2.0 / 60.0);
        rt.state.wire_log.clear();

        assert!(rt.pinch_wheel(cx, cy, 40.0, Some(1.0)));
        let _ = rt.frame(3.0 / 60.0);

        assert_eq!(
            rt.state.wire_log,
            [WireInput::Event {
                kind: InputKind::ScrollDiscrete,
                code: 0,
                val_a: 0,
                val_b: 120,
            }],
            "notched Ctrl+wheel must emit ScrollDiscrete and zero GesturePinch: {:?}",
            rt.state.wire_log
        );

        // Pixel-precise Ctrl+trackpad scroll via TestRuntime::pinch_wheel -> ScrollContinuous.
        rt.state.wire_log.clear();
        assert!(rt.pinch_wheel(cx, cy, 25.0, None));
        let _ = rt.frame(4.0 / 60.0);

        assert_eq!(
            rt.state.wire_log,
            [WireInput::Event {
                kind: InputKind::ScrollContinuous,
                code: ScrollPhase::pack(ScrollPhase::Changed, ScrollPhase::None),
                val_a: 0,
                val_b: 25 * 256,
            }],
            "precise Ctrl+wheel must emit ScrollContinuous and zero GesturePinch: {:?}",
            rt.state.wire_log
        );
    }

    #[test]
    fn pinch_blocked_and_view_only_emit_no_gesture_pinch() {
        for (label, mutate) in [
            (
                "view-only",
                Box::new(|s: &mut ViewerState| s.input_forwarding = false)
                    as Box<dyn FnOnce(&mut ViewerState)>,
            ),
            (
                "reconnecting",
                Box::new(|s: &mut ViewerState| s.status = ConnectionStatus::Reconnecting),
            ),
            (
                "disconnected",
                Box::new(|s: &mut ViewerState| s.status = ConnectionStatus::Disconnected),
            ),
        ] {
            let (mut rt, cx, cy) = focused_viewer(ViewerState::scene_viewer_live());
            rt.update(move |s, _| mutate(s));
            let _ = rt.frame(2.0 / 60.0);
            rt.state.wire_log.clear();

            rt.magnify_event(MagnifyEvent::new(0.0).at(cx, cy).phase(GesturePhase::Began));
            let _ = rt.frame(3.0 / 60.0);
            rt.magnify_event(
                MagnifyEvent::new(0.25)
                    .at(cx, cy)
                    .phase(GesturePhase::Moved),
            );
            let _ = rt.frame(4.0 / 60.0);
            rt.magnify_event(MagnifyEvent::new(0.0).at(cx, cy).phase(GesturePhase::Ended));
            let _ = rt.frame(5.0 / 60.0);

            assert!(
                rt.state.wire_log.is_empty(),
                "{label} must emit zero packets on pinch: {:?}",
                rt.state.wire_log
            );
        }
    }

    #[test]
    fn pinch_mouse_abs_presync_normal_vs_pointer_locked() {
        let (mut rt, cx, cy) = focused_viewer(ViewerState::scene_viewer_live());
        rt.state.last_synced_abs = None;
        rt.state.wire_log.clear();

        rt.magnify_event(
            MagnifyEvent::new(0.25)
                .at(cx, cy)
                .phase(GesturePhase::Began),
        );
        let _ = rt.frame(2.0 / 60.0);
        assert_eq!(rt.state.wire_log.len(), 3, "{:?}", rt.state.wire_log);
        assert!(rt.state.wire_log[0].is_pointer_position());
        assert_eq!(
            rt.state.wire_log[1],
            WireInput::Event {
                kind: InputKind::GesturePinch,
                code: ScrollPhase::pack(ScrollPhase::Began, ScrollPhase::None),
                val_a: 0,
                val_b: 0,
            }
        );
        assert_eq!(
            rt.state.wire_log[2],
            WireInput::Event {
                kind: InputKind::GesturePinch,
                code: ScrollPhase::pack(ScrollPhase::Changed, ScrollPhase::None),
                val_a: 16_384,
                val_b: 0,
            }
        );

        // Under pointer lock, skip MouseAbs pre-sync while still forwarding GesturePinch.
        rt.update(|s, tx| {
            assert!(s.toggle_pointer_lock(tx, 1_000));
        });
        let _ = rt.frame(3.0 / 60.0);
        assert!(rt.state.capture.is_pointer_locked());
        rt.state.last_synced_abs = None;
        rt.state.wire_log.clear();

        rt.magnify_event(
            MagnifyEvent::new(-0.10)
                .at(cx, cy)
                .phase(GesturePhase::Moved),
        );
        let _ = rt.frame(4.0 / 60.0);
        assert_eq!(
            rt.state.wire_log,
            [WireInput::Event {
                kind: InputKind::GesturePinch,
                code: ScrollPhase::pack(ScrollPhase::Changed, ScrollPhase::None),
                val_a: -6_554,
                val_b: 0,
            }]
        );
        assert_eq!(rt.state.last_synced_abs, None);
    }

    #[test]
    fn pinch_ended_and_cancelled_forward_after_drift_into_letterbox() {
        // Pure helper: wide 2000x1000 viewport showing 16:9 has pillarbox bars on left/right.
        let began_outside = encode_magnify_event(
            MagnifyInput {
                x: 20.0,
                y: 500.0,
                delta: 0.0,
                phase: GesturePhase::Began,
                cancelled: false,
                wheel: false,
            },
            2000.0,
            1000.0,
            1920,
            1080,
            None,
            false,
        );
        assert_eq!(began_outside, PinchEncodeOutcome::Ignored);

        let moved_outside_idle = encode_magnify_event(
            MagnifyInput {
                x: 20.0,
                y: 500.0,
                delta: 0.25,
                phase: GesturePhase::Moved,
                cancelled: false,
                wheel: false,
            },
            2000.0,
            1000.0,
            1920,
            1080,
            Some((32_768, 32_768)),
            false,
        );
        assert_eq!(
            moved_outside_idle,
            PinchEncodeOutcome::Handled {
                actions: [None, None, None],
                count: 0,
                synced_abs: Some((32_768, 32_768)),
                next_pinch_active: false,
            }
        );

        // Active pinch drifting into letterbox stays consumed (count: 0) to keep gesture ownership.
        let moved_outside_active = encode_magnify_event(
            MagnifyInput {
                x: 20.0,
                y: 500.0,
                delta: 0.25,
                phase: GesturePhase::Moved,
                cancelled: false,
                wheel: false,
            },
            2000.0,
            1000.0,
            1920,
            1080,
            Some((32_768, 32_768)),
            true,
        );
        assert_eq!(
            moved_outside_active,
            PinchEncodeOutcome::Handled {
                actions: [None; 3],
                count: 0,
                synced_abs: Some((32_768, 32_768)),
                next_pinch_active: true,
            }
        );

        for (cancelled, expected_phase) in
            [(false, ScrollPhase::Ended), (true, ScrollPhase::Cancelled)]
        {
            let closing_outside = encode_magnify_event(
                MagnifyInput {
                    x: 20.0,
                    y: 500.0,
                    delta: 0.0,
                    phase: GesturePhase::Ended,
                    cancelled,
                    wheel: false,
                },
                2000.0,
                1000.0,
                1920,
                1080,
                Some((32_768, 32_768)),
                true,
            );
            assert_eq!(
                closing_outside,
                PinchEncodeOutcome::Handled {
                    actions: [
                        Some(PinchWireAction::GesturePinch {
                            packed_code: ScrollPhase::pack(expected_phase, ScrollPhase::None),
                            scale_delta_q16: 0,
                        }),
                        None,
                        None,
                    ],
                    count: 1,
                    synced_abs: Some((32_768, 32_768)),
                    next_pinch_active: false,
                }
            );
        }

        // End-to-end runtime check: Began(inside) -> Moved(outside) -> Moved(back inside) -> Ended(outside)
        let mut s = ViewerState::scene_viewer_live();
        s.telemetry.width = 1000;
        s.telemetry.height = 1000;
        let (mut rt, cx, cy) = focused_viewer(s);
        let ([vx, vy, vw, vh], _) = rt.presented("viewer-capture").expect("viewer-capture rect");
        let fitted = fit_rect(vw, vh, 1000, 1000);
        assert!(fitted.x > 20.0, "expected pillarbox bar: {fitted:?}");
        rt.pointer_move(cx, cy);
        let _ = rt.frame(2.0 / 60.0);
        rt.state.wire_log.clear();
        // Disable debug periodic live_only re-check (0.25s) so rebuild count measures handler commits only.
        rt.check_live_only(false);
        let rebuilds = rt.stats.rebuilds;

        rt.magnify_event(MagnifyEvent::new(0.0).at(cx, cy).phase(GesturePhase::Began));
        let _ = rt.frame(3.0 / 60.0);
        assert_eq!(rt.stats.rebuilds, rebuilds, "Began must stay live_only");
        assert!(rt.state.pinch_active);
        rt.magnify_event(
            MagnifyEvent::new(0.15)
                .at(vx + 5.0, vy + vh * 0.5)
                .phase(GesturePhase::Moved),
        );
        let _ = rt.frame(4.0 / 60.0);
        assert_eq!(
            rt.stats.rebuilds, rebuilds,
            "Moved outside must stay live_only"
        );
        assert!(rt.state.pinch_active);
        rt.magnify_event(
            MagnifyEvent::new(0.25)
                .at(cx, cy)
                .phase(GesturePhase::Moved),
        );
        let _ = rt.frame(5.0 / 60.0);
        assert_eq!(
            rt.stats.rebuilds, rebuilds,
            "Moved inside must stay live_only"
        );
        rt.magnify_event(
            MagnifyEvent::new(0.0)
                .at(vx + 5.0, vy + vh * 0.5)
                .phase(GesturePhase::Ended),
        );
        let _ = rt.frame(6.0 / 60.0);
        assert!(!rt.state.pinch_active);
        assert_eq!(
            rt.stats.rebuilds, rebuilds,
            "Ended outside must stay live_only"
        );

        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Began, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Changed, ScrollPhase::None),
                    val_a: 16_384,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Ended, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
            ]
        );

        // Also verify Began(inside) -> Moved(outside) -> Cancelled(outside).
        rt.state.wire_log.clear();
        rt.magnify_event(MagnifyEvent::new(0.0).at(cx, cy).phase(GesturePhase::Began));
        let _ = rt.frame(7.0 / 60.0);
        rt.magnify_event(
            MagnifyEvent::new(0.2)
                .at(vx + 5.0, vy + vh * 0.5)
                .phase(GesturePhase::Moved),
        );
        let _ = rt.frame(8.0 / 60.0);
        rt.magnify_event(
            MagnifyEvent::new(0.0)
                .at(vx + 5.0, vy + vh * 0.5)
                .phase(GesturePhase::Ended)
                .cancelled(true),
        );
        let _ = rt.frame(9.0 / 60.0);
        assert!(!rt.state.pinch_active);
        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Began, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Cancelled, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
            ]
        );
    }

    #[test]
    fn pinch_gate_close_and_reopen_starts_fresh_began_on_moved() {
        let mut s = ViewerState::scene_viewer_live();
        s.telemetry.width = 1000;
        s.telemetry.height = 1000;
        let (mut rt, cx, cy) = focused_viewer(s);
        let ([vx, vy, vw, vh], _) = rt.presented("viewer-capture").expect("viewer-capture rect");
        let fitted = fit_rect(vw, vh, 1000, 1000);
        assert!(fitted.x > 20.0, "expected pillarbox bar: {fitted:?}");
        rt.pointer_move(cx, cy);
        let _ = rt.frame(2.0 / 60.0);
        rt.state.wire_log.clear();

        rt.magnify_event(MagnifyEvent::new(0.0).at(cx, cy).phase(GesturePhase::Began));
        let _ = rt.frame(3.0 / 60.0);
        assert!(rt.state.pinch_active);

        // Close gate mid-gesture (view-only) and verify pinch_active clears.
        rt.update(|s, _| s.set_input_forwarding(false));
        let _ = rt.frame(4.0 / 60.0);
        assert!(!rt.state.pinch_active);
        rt.state.wire_log.clear();

        rt.magnify_event(MagnifyEvent::new(0.1).at(cx, cy).phase(GesturePhase::Moved));
        let _ = rt.frame(5.0 / 60.0);
        assert!(rt.state.wire_log.is_empty());
        assert!(!rt.state.pinch_active);

        // Reopen gate while fingers are in pillarbox bar, then re-enter video rect:
        // Rune must NOT decline gesture ownership on the outside Moved.
        rt.state.wire_log.clear();
        rt.update(|s, _| s.set_input_forwarding(true));
        let _ = rt.frame(1.0 / 60.0);
        rt.magnify_event(
            MagnifyEvent::new(0.05)
                .at(vx + 5.0, vy + vh * 0.5)
                .phase(GesturePhase::Moved),
        );
        let _ = rt.frame(1.0 / 60.0);
        assert!(rt.state.wire_log.is_empty());
        assert!(!rt.state.pinch_active);

        rt.magnify_event(MagnifyEvent::new(0.1).at(cx, cy).phase(GesturePhase::Moved));
        let _ = rt.frame(1.0 / 60.0);
        assert!(rt.state.pinch_active);

        // Local shortcut ReleaseAll mid-pinch must clear pinch_active so the next Moved re-begins.
        rt.update(|s, _| {
            assert!(s.forward_key(0xE3, true));
            assert!(s.release_for_local_shortcut());
        });
        assert!(!rt.state.pinch_active);
        rt.state.wire_log.clear();
        rt.magnify_event(MagnifyEvent::new(0.1).at(cx, cy).phase(GesturePhase::Moved));
        let _ = rt.frame(1.0 / 60.0);
        assert!(rt.state.pinch_active);

        rt.magnify_event(MagnifyEvent::new(0.0).at(cx, cy).phase(GesturePhase::Ended));
        let _ = rt.frame(1.0 / 60.0);
        assert!(!rt.state.pinch_active);

        let pinch_only: Vec<_> = rt
            .state
            .wire_log
            .iter()
            .copied()
            .filter(|ev| !ev.is_pointer_position())
            .collect();
        assert_eq!(
            pinch_only,
            [
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Began, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Changed, ScrollPhase::None),
                    val_a: 6_554,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::GesturePinch,
                    code: ScrollPhase::pack(ScrollPhase::Ended, ScrollPhase::None),
                    val_a: 0,
                    val_b: 0,
                },
            ]
        );
    }

    #[test]
    fn single_cursor_applies_native_rune_cursor_and_never_mounts_double_cursor() {
        use plugged_in_session::CursorUpdate;

        let mut rt = Runtime::new(
            ViewerState::scene_viewer_live(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        let (cx, cy) = rt.find("viewer-capture").expect("viewer-capture mounted");

        // Move inside fit_rect -> single native cursor, no remote overlay.
        rt.pointer_move(cx, cy);
        let _ = rt.frame(1.0 / 60.0);
        assert_eq!(rt.cursor(), Cursor::Default);
        assert!(rt.find("hardware-cursor-overlay").is_none());

        // Host switches to IBeam -> native Cursor::Text, still no overlay.
        let t0 = plugged_in_media::now_monotonic_us();
        rt.update_if(move |s, _| {
            s.apply_remote_cursor(
                CursorUpdate {
                    visible: true,
                    norm_x: 0.5,
                    norm_y: 0.5,
                    shape: CursorShape::IBeam,
                    shape_id: 2,
                    seq: 913,
                    ..CursorUpdate::default()
                },
                t0 + 10_000,
            )
        });
        let _ = rt.frame(2.0 / 60.0);
        assert_eq!(rt.cursor(), Cursor::Text);
        assert!(rt.find("hardware-cursor-overlay").is_none());

        // Host switches to PointingHand -> native Cursor::Pointer.
        rt.update_if(move |s, _| {
            s.apply_remote_cursor(
                CursorUpdate {
                    visible: true,
                    norm_x: 0.5,
                    norm_y: 0.5,
                    shape: CursorShape::PointingHand,
                    shape_id: 3,
                    seq: 914,
                    ..CursorUpdate::default()
                },
                t0 + 20_000,
            )
        });
        let _ = rt.frame(3.0 / 60.0);
        assert_eq!(rt.cursor(), Cursor::Pointer);
        assert!(rt.find("hardware-cursor-overlay").is_none());

        // Leaving canvas onto the top bar restores Cursor::Default.
        let (tx_bar, ty_bar) = rt.find("shell-top-bar").expect("shell-top-bar");
        rt.pointer_move(tx_bar, ty_bar);
        let _ = rt.frame(4.0 / 60.0);
        assert!(!rt.state.pointer_in_video_rect);
        assert_eq!(rt.cursor(), Cursor::Default);

        // Re-enter fit_rect -> restores Cursor::Pointer.
        rt.pointer_move(cx, cy);
        let _ = rt.frame(5.0 / 60.0);
        assert!(rt.state.pointer_in_video_rect);
        assert_eq!(rt.cursor(), Cursor::Pointer);

        // Host hides cursor -> native Cursor::Hidden and no overlay (0 cursors).
        rt.update_if(move |s, _| {
            s.apply_remote_cursor(
                CursorUpdate {
                    visible: false,
                    norm_x: 0.5,
                    norm_y: 0.5,
                    shape: CursorShape::Hidden,
                    shape_id: 0,
                    seq: 915,
                    ..CursorUpdate::default()
                },
                t0 + 30_000,
            )
        });
        let _ = rt.frame(6.0 / 60.0);
        assert_eq!(rt.cursor(), Cursor::Hidden);
        assert!(rt.find("hardware-cursor-overlay").is_none());

        // EmbeddedInVideo -> Cursor::Hidden and no overlay.
        rt.update_if(move |s, _| {
            s.apply_remote_cursor(CursorUpdate::embedded_in_video(916), t0 + 40_000)
        });
        let _ = rt.frame(7.0 / 60.0);
        assert_eq!(rt.cursor(), Cursor::Hidden);
        assert!(rt.find("hardware-cursor-overlay").is_none());

        // Back to PicrOverlay + visible, then ViewOnly -> Cursor::Default AND remote overlay mounted.
        rt.update_if(move |s, _| {
            s.apply_remote_cursor(
                CursorUpdate {
                    visible: true,
                    norm_x: 0.5,
                    norm_y: 0.5,
                    shape: CursorShape::PointingHand,
                    shape_id: 3,
                    seq: 917,
                    ..CursorUpdate::default()
                },
                t0 + 50_000,
            )
        });
        rt.update(|s, _| s.set_input_forwarding(false));
        let _ = rt.frame(8.0 / 60.0);
        assert_eq!(rt.cursor(), Cursor::Default);
        assert!(rt.find("hardware-cursor-overlay").is_some());

        // Re-enable interactive control -> overlay unmounts, native Cursor::Pointer returns.
        rt.update(|s, _| s.set_input_forwarding(true));
        let _ = rt.frame(9.0 / 60.0);
        assert_eq!(rt.cursor(), Cursor::Pointer);
        assert!(rt.find("hardware-cursor-overlay").is_none());
    }

    #[test]
    fn mac_to_linux_key_translator_chords_and_modifier_reconciliation() {
        use plugged_in_protocol::hid;

        let mut s = ViewerState::scene_viewer_live();
        s.set_keyboard_profile(KeyboardProfile::MacToLinux);
        let (mut rt, _, _) = focused_viewer(s);
        let none = Mods::default();
        let cmd_mods = Mods {
            cmd: true,
            logo: true,
            ..Mods::default()
        };
        let left_ctrl = u16::from(hid::KEY_LEFT_CTRL);
        let key_c = u16::from(hid::KEY_C);
        let key_home = u16::from(hid::KEY_HOME);

        // Bare Cmd press + release emits nothing on the wire (no stray GNOME Overview).
        modifier_edge(&mut rt, PhysicalKeyCode::SuperLeft, true, none, cmd_mods);
        modifier_edge(&mut rt, PhysicalKeyCode::SuperLeft, false, cmd_mods, none);
        assert!(rt.state.wire_log.is_empty(), "{:?}", rt.state.wire_log);

        // Cmd+C emits LeftCtrl + C; macOS reporting `mods.ctrl == false` while `mods.logo == true`
        // must NOT drop virtual LeftCtrl mid-chord!
        modifier_edge(&mut rt, PhysicalKeyCode::SuperLeft, true, none, cmd_mods);
        send(&mut rt, physical_key(PhysicalKeyCode::KeyC, true, cmd_mods));
        // Extra modifier snapshot with ctrl=false, logo=true must keep virtual LeftCtrl held.
        send(&mut rt, PhysicalInput::Modifiers(cmd_mods));
        assert!(rt.state.remote_held.key_down(left_ctrl));
        assert!(rt.state.remote_held.key_down(key_c));
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyC, false, cmd_mods),
        );
        // Simulate lost KeyUp on Cmd: Modifiers(none) reconciles physical Cmd through
        // `KeyTranslator` and releases virtual LeftCtrl cleanly.
        send(&mut rt, PhysicalInput::Modifiers(none));
        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::key_down(left_ctrl),
                WireInput::key_down(key_c),
                WireInput::key_up(key_c),
                WireInput::key_up(left_ctrl),
            ]
        );
        assert!(!rt.state.remote_held.any());
        assert!(rt.state.key_translator.physical_held().is_empty());
        assert!(rt.state.key_translator.virtual_held().is_empty());

        // Cmd+Left lifts virtual LeftCtrl and emits Home.
        rt.state.wire_log.clear();
        modifier_edge(&mut rt, PhysicalKeyCode::SuperLeft, true, none, cmd_mods);
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::ArrowLeft, true, cmd_mods),
        );
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::ArrowLeft, false, cmd_mods),
        );
        modifier_edge(&mut rt, PhysicalKeyCode::SuperLeft, false, cmd_mods, none);
        assert_eq!(
            rt.state.wire_log,
            [WireInput::key_down(key_home), WireInput::key_up(key_home)]
        );
    }

    #[test]
    fn keyboard_profile_and_activities_super_toolbar_buttons_work_without_sticking_keys() {
        use plugged_in_protocol::hid;

        let mut s = ViewerState::scene_viewer_live();
        s.set_keyboard_profile(KeyboardProfile::MacToLinux);
        let (mut rt, _, _) = focused_viewer(s);
        let none = Mods::default();
        let cmd_mods = Mods {
            cmd: true,
            logo: true,
            ..Mods::default()
        };
        let left_ctrl = u16::from(hid::KEY_LEFT_CTRL);
        let left_shift = u16::from(hid::KEY_LEFT_SHIFT);
        let left_gui = u16::from(hid::KEY_LEFT_GUI);
        let key_c = u16::from(hid::KEY_C);

        // Hold Cmd+C in MacToLinux so host holds LeftCtrl + C.
        modifier_edge(&mut rt, PhysicalKeyCode::SuperLeft, true, none, cmd_mods);
        send(&mut rt, physical_key(PhysicalKeyCode::KeyC, true, cmd_mods));
        assert_eq!(
            rt.state.wire_log,
            [WireInput::key_down(left_ctrl), WireInput::key_down(key_c)]
        );

        // Switching keyboard profile mid-hold flushes C + LeftCtrl via `KeyUp` so zero keys stick.
        rt.state.wire_log.clear();
        rt.update(|s, _| s.set_keyboard_profile(KeyboardProfile::MacToLinuxTerminalCopy));
        let _ = rt.frame(1.5 / 60.0);
        assert_eq!(
            rt.state.keyboard_profile(),
            KeyboardProfile::MacToLinuxTerminalCopy
        );
        assert_eq!(
            rt.state.wire_log,
            [WireInput::key_up(key_c), WireInput::key_up(left_ctrl)]
        );
        assert!(!rt.state.remote_held.any());
        assert!(rt.state.key_translator.virtual_held().is_empty());

        // Releasing the previously held physical keys emits nothing.
        rt.state.wire_log.clear();
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyC, false, cmd_mods),
        );
        modifier_edge(&mut rt, PhysicalKeyCode::SuperLeft, false, cmd_mods, none);
        assert!(rt.state.wire_log.is_empty());

        // Verify TerminalCopy Cmd+C emits Ctrl+Shift+C.
        rt.state.wire_log.clear();
        modifier_edge(&mut rt, PhysicalKeyCode::SuperLeft, true, none, cmd_mods);
        send(&mut rt, physical_key(PhysicalKeyCode::KeyC, true, cmd_mods));
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyC, false, cmd_mods),
        );
        modifier_edge(&mut rt, PhysicalKeyCode::SuperLeft, false, cmd_mods, none);
        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::key_down(left_ctrl),
                WireInput::key_down(left_shift),
                WireInput::key_down(key_c),
                WireInput::key_up(key_c),
                WireInput::key_up(left_shift),
                WireInput::key_up(left_ctrl),
            ]
        );

        // Clicking the toolbar button cycles TerminalCopy -> Physical -> MacToLinux -> TerminalCopy.
        click(&mut rt, "viewer-keyboard-profile");
        assert_eq!(rt.state.keyboard_profile(), KeyboardProfile::Physical);
        click(&mut rt, "viewer-keyboard-profile");
        assert_eq!(rt.state.keyboard_profile(), KeyboardProfile::MacToLinux);

        // Quality preset button is disabled in CLI harness mode (no pinned seat viewer).
        assert_eq!(rt.state.quality_preset(), QualityPreset::Auto);
        click(&mut rt, "viewer-quality-preset");
        assert_eq!(rt.state.quality_preset(), QualityPreset::Auto);

        // Once a pinned seat viewer is active, clicking cycles Auto -> CrispText -> LowLatencyMotion -> Auto.
        rt.update(|s, _| {
            s.seat_viewer = Some(crate::state::SeatViewerSummary {
                session_id: "scr-ui-qp".into(),
                host_label: "mac-host".into(),
                interactive: true,
            });
        });
        let _ = rt.frame(2.5 / 60.0);
        click(&mut rt, "viewer-quality-preset");
        assert_eq!(rt.state.quality_preset(), QualityPreset::CrispText);
        click(&mut rt, "viewer-quality-preset");
        assert_eq!(rt.state.quality_preset(), QualityPreset::LowLatencyMotion);
        click(&mut rt, "viewer-quality-preset");
        assert_eq!(rt.state.quality_preset(), QualityPreset::Auto);

        // Activities (Super) button sends LeftGui down+up when interactive.
        rt.state.wire_log.clear();
        click(&mut rt, "viewer-send-super");
        assert_eq!(
            rt.state.wire_log,
            [WireInput::key_down(left_gui), WireInput::key_up(left_gui)]
        );
        assert!(!rt.state.remote_held.any());

        // Disabled in ViewOnly mode: clicking sends nothing.
        rt.update(|s, _| s.set_input_forwarding(false));
        let _ = rt.frame(3.0 / 60.0);
        rt.state.wire_log.clear();
        click(&mut rt, "viewer-send-super");
        assert!(rt.state.wire_log.is_empty());
    }

    fn ctrl_alt_mods() -> Mods {
        Mods {
            ctrl: true,
            alt: true,
            cmd: !cfg!(target_os = "macos"),
            ..Mods::default()
        }
    }

    #[test]
    fn tier2_keyboard_capture_suppresses_local_shortcuts_and_releases_on_ctrl_opt_esc() {
        use plugged_in_protocol::hid;

        let mut s = ViewerState::scene_viewer_live();
        s.set_keyboard_profile(KeyboardProfile::Physical);
        let (mut rt, _, _) = focused_viewer(s);

        // Toggle Tier 2 via Ctrl+Opt+K.
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyK, true, ctrl_alt_mods()),
        );
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyK, false, ctrl_alt_mods()),
        );
        assert_eq!(rt.state.capture.tier(), CaptureTier::KeyboardCaptured);
        assert!(rt.find("viewer-capture-hud-pill").is_some());
        rt.state.wire_log.clear();

        // In Tier 2, `handle_shortcut` suppresses Cmd+1..4, Cmd+I, Cmd+T, Cmd+Shift+L/D.
        let mut tx = Tx::default();
        let hud_before = rt.state.show_hud;
        let theme_before = rt.state.appearance;
        let waterfall_before = rt.state.waterfall.visible;
        assert!(!handle_shortcut(
            &mut rt.state,
            &KeyEvent {
                key: Key::Command('2'),
                mods: command_mods(),
            },
            &mut tx,
        ));
        assert!(!handle_shortcut(
            &mut rt.state,
            &KeyEvent {
                key: Key::Command('i'),
                mods: command_mods(),
            },
            &mut tx,
        ));
        assert!(!handle_shortcut(
            &mut rt.state,
            &KeyEvent {
                key: Key::Command('t'),
                mods: command_mods(),
            },
            &mut tx,
        ));
        assert!(!handle_shortcut(
            &mut rt.state,
            &KeyEvent {
                key: Key::Command('l'),
                mods: with_shift(command_mods()),
            },
            &mut tx,
        ));
        assert_eq!(rt.state.tab, ShellTab::Viewer);
        assert_eq!(rt.state.show_hud, hud_before);
        assert_eq!(rt.state.appearance, theme_before);
        assert_eq!(rt.state.waterfall.visible, waterfall_before);

        // Physical Cmd+I and Cmd+Shift+L pass through to the remote host instead of acting locally.
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyI, true, command_mods()),
        );
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyI, false, command_mods()),
        );
        assert_eq!(rt.state.show_hud, hud_before);
        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::key_down(u16::from(hid::KEY_I)),
                WireInput::key_up(u16::from(hid::KEY_I)),
            ]
        );

        // Ctrl+Opt+Esc releases Tier 2 -> Tier 1, emits ReleaseAll, never forwards Escape, and
        // shows `"Input released"`.
        rt.state.wire_log.clear();
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::Escape, true, ctrl_alt_mods()),
        );
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::Escape, false, Mods::default()),
        );
        assert_eq!(rt.state.capture.tier(), CaptureTier::Uncaptured);
        assert_eq!(rt.state.wire_log, [WireInput::ReleaseAll]);
        assert_eq!(
            rt.state.capture_hud_message.map(|(m, _)| m),
            Some(crate::capture::HUD_INPUT_RELEASED)
        );

        // Ctrl+Opt+Shift+Esc alias also releases cleanly from `handle_shortcut` without forwarding.
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyK, true, ctrl_alt_mods()),
        );
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyK, false, ctrl_alt_mods()),
        );
        assert_eq!(rt.state.capture.tier(), CaptureTier::KeyboardCaptured);
        rt.state.wire_log.clear();
        assert!(handle_shortcut(
            &mut rt.state,
            &KeyEvent {
                key: Key::Escape,
                mods: with_shift(ctrl_alt_mods()),
            },
            &mut tx,
        ));
        assert_eq!(rt.state.capture.tier(), CaptureTier::Uncaptured);
        assert_eq!(rt.state.wire_log, [WireInput::ReleaseAll]);
    }

    #[test]
    fn tier3_pointer_lock_passes_plain_escape_and_switches_and_restores_physical_profile() {
        use plugged_in_desktop_surface::capture::{HUD_POINTER_LOCKED, PointerLockReason};
        use plugged_in_protocol::hid;

        let mut s = ViewerState::scene_viewer_live();
        s.set_keyboard_profile(KeyboardProfile::MacToLinux);
        let (mut rt, cx, cy) = focused_viewer(s);

        // Toggle Tier 3 via Ctrl+Opt+M.
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyM, true, ctrl_alt_mods()),
        );
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyM, false, ctrl_alt_mods()),
        );
        assert_eq!(rt.state.capture.tier(), CaptureTier::PointerLocked);
        assert_eq!(
            rt.state.capture.lock_reason(),
            Some(PointerLockReason::Manual)
        );
        // Auto-switched to 1:1 Physical while locked and remembered MacToLinux.
        assert_eq!(rt.state.keyboard_profile(), KeyboardProfile::Physical);
        assert_eq!(
            rt.state.saved_profile_before_lock,
            Some(KeyboardProfile::MacToLinux)
        );
        assert_eq!(
            rt.state.capture_hud_message.map(|(m, _)| m),
            Some(HUD_POINTER_LOCKED)
        );
        // Cursor is hidden and remote overlay unmounted.
        let decision = rt.state.viewer_cursor_decision();
        assert_eq!(decision.canvas_cursor, CanvasCursorKind::Hidden);
        assert!(!decision.mount_remote_overlay);
        assert!(rt.find("hardware-cursor-overlay").is_none());

        // Plain Escape passes straight through to the remote game and does NOT unlock Tier 3!
        rt.state.wire_log.clear();
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::Escape, true, Mods::default()),
        );
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::Escape, false, Mods::default()),
        );
        assert_eq!(rt.state.capture.tier(), CaptureTier::PointerLocked);
        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::key_down(u16::from(hid::KEY_ESCAPE)),
                WireInput::key_up(u16::from(hid::KEY_ESCAPE)),
            ]
        );

        // Pointer move inside canvas while locked must NOT emit MouseAbs.
        rt.state.wire_log.clear();
        rt.pointer_move(cx + 12.0, cy + 8.0);
        let _ = rt.frame(2.0 / 60.0);
        assert!(
            rt.state.wire_log.iter().all(|e| !e.is_pointer_position()),
            "unexpected MouseAbs while pointer-locked: {:?}",
            rt.state.wire_log
        );

        // Ctrl+Opt+Esc releases Tier 3, restores MacToLinux profile, suppresses auto-relock,
        // emits ReleaseAll, and never forwards Escape.
        rt.state.wire_log.clear();
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::Escape, true, ctrl_alt_mods()),
        );
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::Escape, false, ctrl_alt_mods()),
        );
        assert_eq!(rt.state.capture.tier(), CaptureTier::Uncaptured);
        assert_eq!(rt.state.keyboard_profile(), KeyboardProfile::MacToLinux);
        assert_eq!(rt.state.saved_profile_before_lock, None);
        assert!(rt.state.auto_lock.is_suppressed());
        assert_eq!(rt.state.wire_log, [WireInput::ReleaseAll]);
    }

    #[test]
    fn auto_pointer_lock_wiring_excludes_typing_locks_on_game_hide_and_unlocks_with_mouse_abs() {
        use plugged_in_desktop_surface::capture::PointerLockReason;
        use plugged_in_session::CursorUpdate;

        let mut s = ViewerState::scene_viewer_live();
        s.set_keyboard_profile(KeyboardProfile::MacToLinux);
        let (mut rt, cx, cy) = focused_viewer(s);
        let mut tx = Tx::default();

        // Hover inside fit_rect so pointer_in_video_rect == true.
        rt.pointer_move(cx, cy);
        let _ = rt.frame(2.0 / 60.0);
        assert!(rt.state.pointer_in_video_rect);

        let t0 = plugged_in_media::now_monotonic_us() + 1_000_000;

        // 1. Visible Arrow sample -> typing key down -> cursor hides within 400 ms -> NO lock.
        let _ = rt.state.apply_remote_cursor(
            CursorUpdate {
                visible: true,
                norm_x: 0.5,
                norm_y: 0.5,
                shape: CursorShape::Arrow,
                shape_id: 1,
                seq: 1001,
                ..CursorUpdate::default()
            },
            t0,
        );
        assert!(!rt.state.evaluate_auto_lock(Some(&mut tx), t0));
        rt.state.auto_lock.on_typing_key_down(t0 + 10_000);
        let _ = rt.state.apply_remote_cursor(
            CursorUpdate {
                visible: false,
                norm_x: 0.5,
                norm_y: 0.5,
                shape: CursorShape::Hidden,
                shape_id: 0,
                seq: 1002,
                ..CursorUpdate::default()
            },
            t0 + 50_000,
        );
        assert!(!rt.state.evaluate_auto_lock(Some(&mut tx), t0 + 50_000));
        assert!(!rt.state.evaluate_auto_lock(Some(&mut tx), t0 + 250_000));
        assert_eq!(rt.state.capture.tier(), CaptureTier::Uncaptured);

        // 2. Visible IBeam -> hidden > 150 ms -> NO lock (editor/terminal exclusion).
        let _ = rt.state.apply_remote_cursor(
            CursorUpdate {
                visible: true,
                norm_x: 0.5,
                norm_y: 0.5,
                shape: CursorShape::IBeam,
                shape_id: 2,
                seq: 1003,
                ..CursorUpdate::default()
            },
            t0 + 600_000,
        );
        let _ = rt.state.evaluate_auto_lock(Some(&mut tx), t0 + 600_000);
        let _ = rt.state.apply_remote_cursor(
            CursorUpdate {
                visible: false,
                norm_x: 0.5,
                norm_y: 0.5,
                shape: CursorShape::Hidden,
                shape_id: 0,
                seq: 1004,
                ..CursorUpdate::default()
            },
            t0 + 610_000,
        );
        assert!(!rt.state.evaluate_auto_lock(Some(&mut tx), t0 + 610_000));
        assert!(!rt.state.evaluate_auto_lock(Some(&mut tx), t0 + 800_000));
        assert_eq!(rt.state.capture.tier(), CaptureTier::Uncaptured);

        // 3. Game shows Arrow -> user clicks inside fit_rect -> game hides cursor -> 120 ms -> auto-locks!
        let _ = rt.state.apply_remote_cursor(
            CursorUpdate {
                visible: true,
                norm_x: 0.5,
                norm_y: 0.5,
                shape: CursorShape::Arrow,
                shape_id: 1,
                seq: 1005,
                ..CursorUpdate::default()
            },
            t0 + 1_000_000,
        );
        let _ = rt.state.evaluate_auto_lock(Some(&mut tx), t0 + 1_000_000);
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        let _ = rt.frame(3.0 / 60.0);

        let _ = rt.state.apply_remote_cursor(
            CursorUpdate {
                visible: false,
                norm_x: 0.5,
                norm_y: 0.5,
                shape: CursorShape::Hidden,
                shape_id: 0,
                seq: 1006,
                ..CursorUpdate::default()
            },
            t0 + 1_010_000,
        );
        assert!(!rt.state.evaluate_auto_lock(Some(&mut tx), t0 + 1_010_000));
        assert!(rt.state.evaluate_auto_lock(Some(&mut tx), t0 + 1_130_000));
        assert_eq!(rt.state.capture.tier(), CaptureTier::PointerLocked);
        assert_eq!(
            rt.state.capture.lock_reason(),
            Some(PointerLockReason::AutoHostHidden)
        );
        assert_eq!(rt.state.keyboard_profile(), KeyboardProfile::Physical);

        // 4. Pause menu opens (cursor visible at 0.25, 0.75) -> 60 ms -> drops to Tier 2,
        //    restores MacToLinux, emits ReleaseAll + synced MouseAbs!
        rt.state.wire_log.clear();
        let _ = rt.state.apply_remote_cursor(
            CursorUpdate {
                visible: true,
                norm_x: 0.25,
                norm_y: 0.75,
                shape: CursorShape::Arrow,
                shape_id: 1,
                seq: 1007,
                ..CursorUpdate::default()
            },
            t0 + 2_000_000,
        );
        assert!(!rt.state.evaluate_auto_lock(Some(&mut tx), t0 + 2_000_000));
        assert!(rt.state.evaluate_auto_lock(Some(&mut tx), t0 + 2_060_000));
        assert_eq!(rt.state.capture.tier(), CaptureTier::KeyboardCaptured);
        assert_eq!(rt.state.keyboard_profile(), KeyboardProfile::MacToLinux);
        assert_eq!(
            rt.state.wire_log,
            [
                WireInput::ReleaseAll,
                WireInput::Event {
                    kind: InputKind::MouseAbs,
                    code: 0,
                    val_a: (0.25_f32 * 65535.0).round() as i32,
                    val_b: (0.75_f32 * 65535.0).round() as i32,
                },
            ]
        );
    }

    #[test]
    fn safety_invariants_always_exit_capture_restore_profile_and_release_all() {
        use plugged_in_desktop_surface::capture::PointerLockReason;
        use rune::PointerMode;

        let setup_locked = || {
            let mut s = ViewerState::scene_viewer_live();
            s.set_keyboard_profile(KeyboardProfile::MacToLinux);
            let mut tx = Tx::default();
            assert!(s.enter_pointer_lock(PointerLockReason::Manual, Some(&mut tx), 1_000_000));
            assert_eq!(s.capture.tier(), CaptureTier::PointerLocked);
            assert_eq!(s.keyboard_profile(), KeyboardProfile::Physical);
            s.wire_log.clear();
            s
        };

        // 1. FocusLost via PhysicalInput
        {
            let (mut rt, _, _) = focused_viewer(setup_locked());
            rt.state.wire_log.clear();
            send(&mut rt, PhysicalInput::FocusLost);
            assert_eq!(rt.state.capture.tier(), CaptureTier::Uncaptured);
            assert_eq!(rt.state.keyboard_profile(), KeyboardProfile::MacToLinux);
            assert_eq!(rt.state.wire_log, [WireInput::ReleaseAll]);
        }

        // 2. Window blur (`on_window_focus(false)`)
        {
            let mut s = setup_locked();
            s.on_window_focus(false);
            assert!(!s.window_is_focused);
            assert_eq!(s.capture.tier(), CaptureTier::Uncaptured);
            assert_eq!(s.keyboard_profile(), KeyboardProfile::MacToLinux);
            assert_eq!(s.pending_pointer_mode, Some(PointerMode::FREE));
            assert_eq!(s.wire_log, [WireInput::ReleaseAll]);
        }

        // 3. ViewOnly (`set_input_forwarding(false)`)
        {
            let mut s = setup_locked();
            s.set_input_forwarding(false);
            assert_eq!(s.capture.tier(), CaptureTier::Uncaptured);
            assert_eq!(s.keyboard_profile(), KeyboardProfile::MacToLinux);
            assert_eq!(s.pending_pointer_mode, Some(PointerMode::FREE));
            assert_eq!(s.wire_log, [WireInput::ReleaseAll]);
        }

        // 4. Tab leave (`set_tab(ShellTab::Peers)`)
        {
            let mut s = setup_locked();
            s.set_tab(ShellTab::Peers);
            assert_eq!(s.capture.tier(), CaptureTier::Uncaptured);
            assert_eq!(s.keyboard_profile(), KeyboardProfile::MacToLinux);
            assert_eq!(s.pending_pointer_mode, Some(PointerMode::FREE));
            assert_eq!(s.wire_log, [WireInput::ReleaseAll]);
        }

        // 5. Reconnecting (`recovery_status_update`)
        {
            let mut s = setup_locked();
            let update = crate::receiver::recovery_status_update(
                crate::receiver::ViewerScope::shared(),
                crate::receiver::RecoveryStatus::Reconnecting {
                    attempt: 1,
                    max_attempts: 3,
                    next_retry_ms: Some(500),
                    reason: Some("path lost".into()),
                },
            );
            assert!(update(&mut s));
            assert_eq!(s.capture.tier(), CaptureTier::Uncaptured);
            assert_eq!(s.keyboard_profile(), KeyboardProfile::MacToLinux);
            assert_eq!(s.pending_pointer_mode, Some(PointerMode::FREE));
            assert_eq!(s.wire_log, [WireInput::ReleaseAll]);
        }

        // 6. Disconnected (`disconnect_update`)
        {
            let mut s = setup_locked();
            let update = crate::receiver::disconnect_update(
                crate::receiver::ViewerScope::shared(),
                "127.0.0.1:24940".parse().expect("addr"),
                Some("peer closed".into()),
                None,
            );
            update(&mut s);
            assert_eq!(s.capture.tier(), CaptureTier::Uncaptured);
            assert_eq!(s.keyboard_profile(), KeyboardProfile::MacToLinux);
            assert_eq!(s.pending_pointer_mode, Some(PointerMode::FREE));
            assert_eq!(s.wire_log, [WireInput::ReleaseAll]);
        }
    }

    #[test]
    fn toolbar_capture_buttons_and_accessibility_pill_toggle_cleanly() {
        let mut s = ViewerState::scene_viewer_live();
        s.macos_ax_trusted = false;
        let (mut rt, _, _) = focused_viewer(s);

        assert!(rt.find("viewer-capture-keyboard").is_some());
        assert!(rt.find("viewer-pointer-lock").is_some());
        assert!(rt.find("viewer-capture-hud-pill").is_none());
        #[cfg(target_os = "macos")]
        assert!(rt.find("viewer-grant-accessibility").is_none());

        // Click Capture keys -> Tier 2, HUD pill mounts, macOS AX pill mounts when untrusted.
        click(&mut rt, "viewer-capture-keyboard");
        assert_eq!(rt.state.capture.tier(), CaptureTier::KeyboardCaptured);
        assert!(rt.find("viewer-capture-hud-pill").is_some());
        #[cfg(target_os = "macos")]
        assert!(rt.find("viewer-grant-accessibility").is_some());

        // Once trusted on macOS, AX pill hides cleanly.
        #[cfg(target_os = "macos")]
        {
            rt.update(|s, _| s.macos_ax_trusted = true);
            let _ = rt.frame(2.0 / 60.0);
            assert!(rt.find("viewer-grant-accessibility").is_none());
        }

        // Click Pointer lock -> Tier 3 (`PointerMode::locked()` diverts clicks from chrome).
        click(&mut rt, "viewer-pointer-lock");
        assert_eq!(rt.state.capture.tier(), CaptureTier::PointerLocked);
        // Toggle back off via `⌃⌥M`, restoring `PointerMode::FREE` so chrome clicks work again.
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyM, true, ctrl_alt_mods()),
        );
        send(
            &mut rt,
            physical_key(PhysicalKeyCode::KeyM, false, ctrl_alt_mods()),
        );
        assert_eq!(rt.state.capture.tier(), CaptureTier::Uncaptured);
        click(&mut rt, "viewer-capture-keyboard");
        assert_eq!(rt.state.capture.tier(), CaptureTier::KeyboardCaptured);
    }

    #[test]
    fn top_bar_pills_never_clip_across_narrow_and_wide_viewports() {
        for (w, h) in [
            (800.0, 600.0),
            (840.0, 520.0),
            (1024.0, 700.0),
            (1280.0, 780.0),
            (1600.0, 900.0),
        ] {
            let mut rt = Runtime::new(
                ViewerState::scene_viewer_relayed(),
                view,
                (w, h),
                Env::new(true, 1.0),
            );
            let _ = rt.frame(0.0);
            let bar = rt.presented("shell-top-bar").expect("shell-top-bar").0;
            for pill in [
                "carrier-tier-badge",
                "relayed-low-bandwidth-pill",
                "rtt-badge",
                "focus-badge",
            ] {
                let rect = rt
                    .presented(pill)
                    .unwrap_or_else(|| panic!("{pill} missing at {w}x{h}"))
                    .0;
                assert!(
                    rect[0] >= bar[0] - 0.5 && rect[0] + rect[2] <= bar[0] + bar[2] + 0.5,
                    "{pill} clips horizontally at {w}x{h}: pill={rect:?} bar={bar:?}"
                );
                assert!(
                    rect[1] >= bar[1] - 0.5 && rect[1] + rect[3] <= bar[1] + bar[3] + 0.5,
                    "{pill} clips vertically at {w}x{h}: pill={rect:?} bar={bar:?}"
                );
            }
        }
    }

    #[test]
    fn waterfall_hud_has_close_button_and_fits_narrow_viewport() {
        let mut rt = Runtime::new(
            ViewerState::scene_viewer_relayed(),
            view,
            (800.0, 600.0),
            Env::new(true, 1.0),
        );
        let _ = rt.frame(0.0);
        let hud = rt.presented("hud-bar").expect("hud-bar").0;
        let panel = rt.presented("waterfall-hud").expect("waterfall-hud").0;
        assert!(
            (panel[0] - hud[0]).abs() < 1.0,
            "waterfall-hud left edge should align with hud-bar: panel={panel:?} hud={hud:?}"
        );
        assert!(
            panel[1] >= hud[1] + hud[3] - 0.5,
            "waterfall-hud must sit below hud-bar: panel={panel:?} hud={hud:?}"
        );
        assert!(
            panel[0] + panel[2] <= 800.0,
            "waterfall-hud must not overflow 800px viewport: {panel:?}"
        );
        click(&mut rt, "waterfall-hud-close");
        assert!(!rt.state.waterfall.visible);
        assert!(rt.find("waterfall-hud").is_none());
    }

    #[test]
    fn production_seat_mode_hides_cli_sharing_form_and_flight_recorder_shortcut() {
        use crate::receiver::{RuneScreenShareHost, ViewerScope};
        use crate::state::SessionHandle;
        use plugged_in_desktop_surface::RuneVideoBridge;
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};

        let app = rune::App::new(rune::AppSpec::new(
            "seat-mode-ui-test",
            (1024.0, 700.0),
            ViewerState::default,
            view,
        ));
        let handle = app.handle();
        let host = RuneScreenShareHost::new(
            rune::NativeSurface::new(),
            Arc::new(Mutex::new(RuneVideoBridge::without_wgpu())),
            handle.clone(),
            ViewerScope::shared(),
        );
        let session = SessionHandle::new(
            host,
            None,
            None,
            handle,
            Arc::new(AtomicBool::new(false)),
            None,
        );

        let s = ViewerState {
            session: Some(session.clone()),
            status: ConnectionStatus::Waiting,
            ..ViewerState::default()
        };
        let mut rt = Runtime::new(s, view, (1024.0, 700.0), Env::new(true, 1.0));
        let _ = rt.frame(0.0);

        // Production seat mode Waiting view uses seat-mode guidance, not the failing harness form.
        assert!(rt.find("seat-mode-sharing-card").is_some());
        assert!(rt.find("host-share-card").is_none());
        assert!(rt.find("host-start-sharing").is_none());
        assert!(!shortcut_summary(false).contains("save flight recorder"));

        // Peers tab also hides the CLI-harness sharing form in production seat mode.
        click(&mut rt, "waiting-open-peers");
        assert_eq!(rt.state.tab, ShellTab::Peers);
        assert!(rt.find("host-share-card").is_none());
        assert!(rt.find("host-start-sharing").is_none());

        // Disconnected peer controls (keyframe + remote input) are disabled.
        assert!(rt.find("peers-force-idr").is_some());
        assert!(rt.find("peers-toggle-input").is_some());
        let before_input = rt.state.input_forwarding;
        click(&mut rt, "peers-toggle-input");
        assert_eq!(
            rt.state.input_forwarding, before_input,
            "disabled remote input toggle must not mutate state while disconnected"
        );

        // Topology virtual display toggle stays disabled and does not flip state.
        click(&mut rt, "tab-topology");
        assert_eq!(rt.state.tab, ShellTab::Topology);
        click(&mut rt, "toggle-virtual-display");
        assert!(!rt.state.topology.virtual_display_active);

        let _ = session.teardown();
    }

    #[test]
    fn disconnect_card_deduplicates_bottom_notice_and_escape_dismisses_plain_notice() {
        // Same disconnect notice shown by the card suppresses the duplicate bottom bar.
        let mut s = lost_viewer();
        s.show_disconnect_notice("Screen peer disconnected (127.0.0.1:24940)".into());
        let mut rt = Runtime::new(s, view, (1024.0, 700.0), Env::new(true, 1.0));
        let _ = rt.frame(0.0);
        assert!(rt.find("viewer-disconnect-dismiss").is_some());
        assert!(rt.find("shell-notice-bar").is_none());
        assert!(rt.find("dismiss-notice").is_none());

        // An unrelated notice still renders cleanly on the bottom bar.
        rt.update(|st, _| st.notice = Some("Copied redacted attempt summary.".into()));
        let _ = rt.frame(0.0);
        assert!(rt.find("shell-notice-bar").is_some());
        assert!(rt.find("dismiss-notice").is_some());

        // Plain Esc dismisses the bottom notice bar when not showing a disconnect card.
        let mut w = ViewerState::scene_viewer_live();
        w.notice = Some("Temporary notice".into());
        let mut rt_w = Runtime::new(w, view, (1024.0, 700.0), Env::new(true, 1.0));
        let _ = rt_w.frame(0.0);
        assert!(rt_w.find("shell-notice-bar").is_some());
        let (cx, cy) = rt_w.find("viewer-capture").expect("viewer-capture");
        rt_w.pointer_down(cx, cy);
        rt_w.pointer_up(cx, cy);
        let _ = rt_w.frame(0.0);
        rt_w.key(rune::KeyEvent {
            key: Key::Escape,
            mods: Mods::default(),
        });
        let _ = rt_w.frame(0.0);
        assert!(rt_w.state.notice.is_none());
        assert!(rt_w.find("shell-notice-bar").is_none());

        // Disconnect card peer formatting does not append an ephemeral port sharing the IP.
        let mut ephem = ReconnectUiState::default();
        ephem.last_peer_label = Some("127.0.0.1:24940".into());
        ephem.last_peer_addr = "127.0.0.1:37006".parse().ok();
        assert_eq!(disconnect_card_peer(&ephem), "127.0.0.1:24940");
    }

    #[test]
    fn live_linux_onboarding_hides_macos_only_settings_buttons() {
        let mut s = ViewerState::scene_onboarding();
        s.is_fixture_scene = false;
        let mut rt = Runtime::new(s, view, (1024.0, 700.0), Env::new(true, 1.0));
        let _ = rt.frame(0.0);
        assert_eq!(
            rt.find("perm-grant-screen-recording").is_some(),
            cfg!(target_os = "macos")
        );
    }

    #[test]
    fn waiting_harness_does_not_duplicate_sharing_form_on_peers_tab() {
        let mut rt = Runtime::new(
            ViewerState::scene_connect(),
            view,
            (1024.0, 700.0),
            Env::new(true, 1.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.find("host-share-card").is_some());
        click(&mut rt, "tab-peers");
        assert!(rt.find("host-share-card").is_none());
        assert!(rt.find("peers-sharing-on-viewer-note").is_some());
    }

    #[test]
    fn file_drop_inside_fitted_video_dispatches_exact_normalized_coords() {
        let mut s = ViewerState::scene_viewer_live();
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_log = std::sync::Arc::clone(&received);
        s.set_file_drop_sink(std::sync::Arc::new(move |drop| {
            sink_log
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(drop.clone());
            Ok(())
        }));
        let mut rt = Runtime::new(s, view, (1280.0, 900.0), Env::new(true, 1.0));
        rt.check_live_only(false);
        let _ = rt.frame(0.0);
        let _ = rt.frame(1.0 / 60.0);
        let rect = rt.presented("viewer-capture").expect("viewer-capture").0;
        let fit = fit_rect(
            rect[2],
            rect[3],
            rt.state.telemetry.width,
            rt.state.telemetry.height,
        );
        let local_x = fit.x + fit.w * 0.25;
        let local_y = fit.y + fit.h * 0.75;
        let win_pt = (rect[0] + local_x, rect[1] + local_y);
        let (_, _, expected_x, expected_y) = local_to_stream_norm(
            local_x,
            local_y,
            rect[2],
            rect[3],
            rt.state.telemetry.width,
            rt.state.telemetry.height,
        )
        .expect("point is inside fitted video");
        let files = vec![
            PathBuf::from("/tmp/report.pdf"),
            PathBuf::from("/tmp/notes.txt"),
        ];

        // Hover enters inside video rect: Copy-only feedback + overlay shown.
        rt.drag_files(files.clone(), Some(win_pt));
        let _ = rt.frame(2.0 / 60.0);
        assert_eq!(rt.drop_feedback(), Some(&DropFeedback::copy()));
        assert!(rt.find("viewer-file-drop-overlay").is_some());
        assert!(rt.find("viewer-file-drop-pill").is_some());
        assert_eq!(
            rt.state.file_drop.hover.map(|h| h.file_count),
            Some(files.len())
        );

        // Moving inside the video rect keeps the same render key and DropFeedback::copy().
        // Note: Rune `1f01326` always commits `Action::Files` (see `live_only_handler`), so we
        // verify our own render-key stability directly rather than `rt.stats.rebuilds`.
        let key_before = rt.state.file_drop_render_key();
        let moved_pt = (rect[0] + fit.x + fit.w * 0.5, rect[1] + fit.y + fit.h * 0.5);
        assert!(rt.drag_files_to(Some(moved_pt)));
        let _ = rt.frame(3.0 / 60.0);
        assert_eq!(rt.state.file_drop_render_key(), key_before);
        assert_eq!(rt.drop_feedback(), Some(&DropFeedback::copy()));
        assert!(
            !rt.state
                .update_file_drop_hover(&files, Some((fit.x + fit.w * 0.6, fit.y + fit.h * 0.6)))
        );

        // Drop at original point dispatches PendingFileDrop with exact normalized coordinates.
        rt.drop_files(files.clone(), Some(win_pt));
        let _ = rt.frame(4.0 / 60.0);
        assert!(rt.state.file_drop.hover.is_none());
        assert!(rt.find("viewer-file-drop-overlay").is_none());
        assert!(rt.state.file_drop.queued().is_empty());
        let sent = received.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].viewer_generation, rt.state.viewer_generation);
        assert_eq!(sent[0].paths, files);
        assert_eq!(sent[0].x_norm, expected_x);
        assert_eq!(sent[0].y_norm, expected_y);
        assert!(
            rt.state
                .notice
                .as_deref()
                .is_some_and(|n| n.starts_with("Sending 2 files to ")),
            "unexpected notice: {:?}",
            rt.state.notice
        );
    }

    #[test]
    fn file_drop_without_sink_shows_unavailable_feedback_and_queues_nothing() {
        let s = ViewerState::scene_viewer_live();
        assert!(!s.file_drop.has_sink());
        let mut rt = Runtime::new(s, view, (1280.0, 900.0), Env::new(true, 1.0));
        let _ = rt.frame(0.0);
        let rect = rt.presented("viewer-capture").expect("viewer-capture").0;
        let centre = (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5);
        let files = vec![PathBuf::from("/tmp/no-sink.txt")];

        rt.drag_files(files.clone(), Some(centre));
        let _ = rt.frame(1.0 / 60.0);
        assert_eq!(rt.drop_feedback(), Some(&DropFeedback::none()));
        assert_eq!(
            rt.state.file_drop.hover.map(|h| h.decision),
            Some(FileDropDecision::Blocked(
                crate::state::FILE_DROP_BLOCK_NO_SINK
            ))
        );
        assert!(rt.find("viewer-file-drop-pill").is_some());

        rt.drop_files(files, Some(centre));
        let _ = rt.frame(2.0 / 60.0);
        assert!(rt.state.file_drop.hover.is_none());
        assert!(rt.state.file_drop.queued().is_empty());
        assert!(matches!(
            rt.state.file_drop.last_status,
            Some(crate::state::FileDropStatus::Unsupported { ref message })
                if message == crate::state::FILE_DROP_BLOCK_NO_SINK
        ));
        assert!(
            rt.state.notice.as_deref().is_some_and(|n| {
                n.contains(crate::state::FILE_DROP_BLOCK_NO_SINK) && !n.contains("Queued")
            }),
            "unexpected notice: {:?}",
            rt.state.notice
        );
    }

    #[test]
    fn file_drop_on_letterbox_margin_is_rejected_without_clamping() {
        // Tall viewport guarantees generous top/bottom letterbox bars for 16:9 video.
        let mut s = ViewerState::scene_viewer_live();
        s.set_file_drop_sink(std::sync::Arc::new(|_| Ok(())));
        let mut rt = Runtime::new(s, view, (640.0, 900.0), Env::new(true, 1.0));
        let _ = rt.frame(0.0);
        let rect = rt.presented("viewer-capture").expect("viewer-capture").0;
        let fit = fit_rect(
            rect[2],
            rect[3],
            rt.state.telemetry.width,
            rt.state.telemetry.height,
        );
        assert!(fit.y > 20.0, "expected top letterbox bar, got fit={fit:?}");
        let letterbox_pt = (rect[0] + rect[2] * 0.5, rect[1] + fit.y * 0.5);
        let files = vec![PathBuf::from("/tmp/slide.png")];

        rt.drag_files(files.clone(), Some(letterbox_pt));
        let _ = rt.frame(1.0 / 60.0);
        assert_eq!(rt.drop_feedback(), Some(&DropFeedback::none()));
        assert_eq!(
            rt.state.file_drop.hover.map(|h| h.decision),
            Some(FileDropDecision::Blocked(
                crate::state::FILE_DROP_BLOCK_OUTSIDE_VIDEO
            ))
        );
        assert!(rt.find("viewer-file-drop-pill").is_some());

        rt.drop_files(files, Some(letterbox_pt));
        let _ = rt.frame(2.0 / 60.0);
        assert!(rt.state.file_drop.queued().is_empty());
        assert!(rt.state.file_drop.hover.is_none());
    }

    #[test]
    fn file_drop_rejects_view_only_reconnecting_and_paused_sessions() {
        for (label, setup, expected_reason) in [
            (
                "view_only",
                Box::new(|s: &mut ViewerState| s.set_input_forwarding(false))
                    as Box<dyn Fn(&mut ViewerState)>,
                crate::state::FILE_DROP_BLOCK_VIEW_ONLY,
            ),
            (
                "reconnecting",
                Box::new(|s: &mut ViewerState| s.status = ConnectionStatus::Reconnecting),
                crate::state::FILE_DROP_BLOCK_NOT_LIVE,
            ),
            (
                "disconnected_flag",
                Box::new(|s: &mut ViewerState| {
                    s.status = ConnectionStatus::Disconnected;
                    s.reconnect.in_flight = false;
                }),
                crate::state::FILE_DROP_BLOCK_NOT_LIVE,
            ),
        ] {
            let mut s = ViewerState::scene_viewer_live();
            setup(&mut s);
            let mut rt = Runtime::new(s, view, (1280.0, 800.0), Env::new(true, 1.0));
            let _ = rt.frame(0.0);
            let files = vec![PathBuf::from("/tmp/doc.txt")];
            let Some((rect, _)) = rt.presented("viewer-capture") else {
                // Disconnected state mounts the disconnect card instead of the viewer canvas.
                rt.drop_files(files, Some((640.0, 400.0)));
                let _ = rt.frame(1.0 / 60.0);
                assert!(rt.state.file_drop.queued().is_empty(), "{label}");
                continue;
            };
            let centre = (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5);
            rt.drag_files(files.clone(), Some(centre));
            let _ = rt.frame(1.0 / 60.0);
            assert_eq!(
                rt.drop_feedback(),
                Some(&DropFeedback::none()),
                "{label} hover feedback"
            );
            assert_eq!(
                rt.state.file_drop.hover.map(|h| h.decision),
                Some(FileDropDecision::Blocked(expected_reason)),
                "{label} hover reason"
            );

            rt.drop_files(files, Some(centre));
            let _ = rt.frame(2.0 / 60.0);
            assert!(rt.state.file_drop.queued().is_empty(), "{label} queued");
            assert_eq!(
                rt.state.notice.as_deref(),
                Some(expected_reason),
                "{label} notice"
            );
            assert!(rt.state.file_drop.hover.is_none(), "{label} hover cleared");
        }
    }

    #[test]
    fn file_drop_rejects_while_pointer_locked() {
        let s = ViewerState::scene_viewer_live();
        let mut rt = Runtime::new(s, view, (1280.0, 800.0), Env::new(true, 1.0));
        let _ = rt.frame(0.0);
        rt.update(|s, tx| {
            assert!(s.toggle_pointer_lock(tx, 1_000));
        });
        let _ = rt.frame(1.0 / 60.0);
        assert!(rt.state.capture.is_pointer_locked());
        let rect = rt.presented("viewer-capture").expect("viewer-capture").0;
        let centre = (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5);
        let files = vec![PathBuf::from("/tmp/map.pak")];

        rt.drag_files(files.clone(), Some(centre));
        let _ = rt.frame(2.0 / 60.0);
        assert_eq!(rt.drop_feedback(), Some(&DropFeedback::none()));
        assert_eq!(
            rt.state.file_drop.hover.map(|h| h.decision),
            Some(FileDropDecision::Blocked(
                crate::state::FILE_DROP_BLOCK_POINTER_LOCKED
            ))
        );

        rt.drop_files(files, Some(centre));
        let _ = rt.frame(3.0 / 60.0);
        assert!(rt.state.file_drop.queued().is_empty());
        assert_eq!(
            rt.state.notice.as_deref(),
            Some(crate::state::FILE_DROP_BLOCK_POINTER_LOCKED)
        );
    }

    #[test]
    fn file_drop_rejects_on_capped_recovery_relay_routes() {
        use plugged_in_protocol::NetworkPath;

        for route in [
            LinkRoute::live(
                CarrierTier::IrohRelay {
                    capped_recovery: false,
                },
                NetworkPath::Unavailable,
            ),
            LinkRoute::live(
                CarrierTier::TailscaleRelay,
                NetworkPath::TailscaleDerp {
                    region: "dub".into(),
                },
            ),
            LinkRoute::live(CarrierTier::TailscaleRelay, NetworkPath::TailscalePeerRelay),
        ] {
            let mut s = ViewerState::scene_viewer_live();
            s.telemetry.route = route.clone();
            assert!(s.telemetry.route.is_capped_recovery(), "{route:?}");
            let mut rt = Runtime::new(s, view, (1280.0, 800.0), Env::new(true, 1.0));
            let _ = rt.frame(0.0);
            let rect = rt.presented("viewer-capture").expect("viewer-capture").0;
            let centre = (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5);
            let files = vec![PathBuf::from("/tmp/archive.tar.zst")];

            rt.drag_files(files.clone(), Some(centre));
            let _ = rt.frame(1.0 / 60.0);
            assert_eq!(rt.drop_feedback(), Some(&DropFeedback::none()), "{route:?}");
            assert_eq!(
                rt.state.file_drop.hover.map(|h| h.decision),
                Some(FileDropDecision::Blocked(
                    crate::state::FILE_DROP_BLOCK_RELAYED
                )),
                "{route:?}"
            );

            rt.drop_files(files, Some(centre));
            let _ = rt.frame(2.0 / 60.0);
            assert!(rt.state.file_drop.queued().is_empty(), "{route:?}");
            assert_eq!(
                rt.state.notice.as_deref(),
                Some(crate::state::FILE_DROP_BLOCK_RELAYED),
                "{route:?}"
            );
        }
    }

    #[test]
    fn file_drop_rechecks_gates_at_drop_time_rejects_empty_and_missing_point_and_invokes_sink() {
        let mut s = ViewerState::scene_viewer_live();
        s.set_file_drop_sink(std::sync::Arc::new(|_| Ok(())));
        assert_eq!(
            s.submit_file_drop(&[], Some((640.0, 360.0))),
            FileDropDecision::Blocked(crate::state::FILE_DROP_BLOCK_EMPTY)
        );
        assert!(s.file_drop.queued().is_empty());
        assert_eq!(
            s.submit_file_drop(&[PathBuf::from("/tmp/a.txt")], None),
            FileDropDecision::Blocked(crate::state::FILE_DROP_BLOCK_OUTSIDE_VIDEO)
        );
        assert!(s.file_drop.queued().is_empty());

        // Mid-drag transition from interactive to ViewOnly must reject at drop time.
        let mut rt_state = ViewerState::scene_viewer_live();
        rt_state.set_file_drop_sink(std::sync::Arc::new(|_| Ok(())));
        let mut rt = Runtime::new(rt_state, view, (1280.0, 800.0), Env::new(true, 1.0));
        let _ = rt.frame(0.0);
        let rect = rt.presented("viewer-capture").expect("viewer-capture").0;
        let centre = (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5);
        let files = vec![PathBuf::from("/tmp/secret.bin")];
        rt.drag_files(files.clone(), Some(centre));
        let _ = rt.frame(1.0 / 60.0);
        assert_eq!(rt.drop_feedback(), Some(&DropFeedback::copy()));

        rt.update(|s, _| s.set_input_forwarding(false));
        let _ = rt.frame(2.0 / 60.0);
        rt.drop_files(files.clone(), Some(centre));
        let _ = rt.frame(3.0 / 60.0);
        assert!(rt.state.file_drop.queued().is_empty());
        assert_eq!(
            rt.state.notice.as_deref(),
            Some(crate::state::FILE_DROP_BLOCK_VIEW_ONLY)
        );

        // Pluggable sink receives validated PendingFileDrop when interactive again.
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_log = std::sync::Arc::clone(&received);
        rt.update(|s, _| {
            s.set_input_forwarding(true);
            s.set_file_drop_sink(std::sync::Arc::new(move |drop| {
                sink_log
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(drop.clone());
                Ok(())
            }));
        });
        let _ = rt.frame(4.0 / 60.0);
        rt.drop_files(files.clone(), Some(centre));
        let _ = rt.frame(5.0 / 60.0);
        assert!(rt.state.file_drop.queued().is_empty());
        let sent = received.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].viewer_generation, rt.state.viewer_generation);
        assert_eq!(sent[0].paths, files);
        assert!(
            rt.state
                .notice
                .as_deref()
                .is_some_and(|n| n.starts_with("Sending 1 file to ")),
            "unexpected sink notice: {:?}",
            rt.state.notice
        );
    }

    #[test]
    fn lazy_mount_pill_tracks_active_lazy_mounts_and_hides_on_close_or_reset() {
        use crate::state::FileDropStatus;

        let mut rt = Runtime::new(
            ViewerState::scene_viewer_live(),
            view,
            (1280.0, 800.0),
            Env::new(true, 1.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.find("viewer-lazy-mount-pill").is_none());

        rt.update(|s, _| {
            let drop_gen = s.viewer_generation;
            assert!(s.apply_file_drop_status(
                drop_gen,
                FileDropStatus::LazyMountActive {
                    transfer_id: 7,
                    total_entries: 1,
                    total_bytes: 128,
                    mount_confirmed: false,
                    mount_label: None,
                },
            ));
        });
        let _ = rt.frame(1.0 / 60.0);
        assert!(rt.find("viewer-lazy-mount-pill").is_some());
        assert_eq!(
            file_drop_lazy_mount_pill_label(&rt.state).as_deref(),
            Some("Sharing 1 on demand")
        );
        assert!(
            rt.state
                .notice
                .as_deref()
                .is_some_and(|n| n.starts_with("Sharing 1 file (128 B) on demand with "))
        );

        rt.update(|s, _| {
            let drop_gen = s.viewer_generation;
            assert!(s.apply_file_drop_status(
                drop_gen,
                FileDropStatus::LazyMountClosed {
                    transfer_id: 7,
                    closure: plugged_in_session::LazyOfferClosure::HostClosed,
                },
            ));
        });
        let _ = rt.frame(2.0 / 60.0);
        assert!(rt.find("viewer-lazy-mount-pill").is_none());
        assert_eq!(file_drop_lazy_mount_pill_label(&rt.state), None);
        assert!(
            rt.state
                .notice
                .as_deref()
                .is_some_and(|n| n.starts_with("Stopped sharing on demand with "))
        );

        // Confirmed mount from a T1.2 host displays "Mounted" notice and pill text.
        rt.update(|s, _| {
            let drop_gen = s.viewer_generation;
            assert!(s.apply_file_drop_status(
                drop_gen,
                FileDropStatus::LazyMountActive {
                    transfer_id: 8,
                    total_entries: 2,
                    total_bytes: 256,
                    mount_confirmed: true,
                    mount_label: Some("Plugged-In Share".into()),
                },
            ));
        });
        let _ = rt.frame(3.0 / 60.0);
        assert!(rt.find("viewer-lazy-mount-pill").is_some());
        assert_eq!(
            file_drop_lazy_mount_pill_label(&rt.state).as_deref(),
            Some("Mounted 1")
        );
        assert!(
            rt.state
                .notice
                .as_deref()
                .is_some_and(|n| n.starts_with("Mounted 2 files (256 B) on "))
        );

        // Mixed concurrent confirmed + unconfirmed mounts report both honestly.
        rt.update(|s, _| {
            let drop_gen = s.viewer_generation;
            assert!(s.apply_file_drop_status(
                drop_gen,
                FileDropStatus::LazyMountActive {
                    transfer_id: 9,
                    total_entries: 1,
                    total_bytes: 64,
                    mount_confirmed: false,
                    mount_label: None,
                },
            ));
        });
        let _ = rt.frame(4.0 / 60.0);
        assert_eq!(
            file_drop_lazy_mount_pill_label(&rt.state).as_deref(),
            Some("Sharing 2 on demand (1 mounted)")
        );

        // Also ensure resetting the viewer clears any active lazy mount pill.
        rt.update(|s, _| s.reset_viewer());
        let _ = rt.frame(5.0 / 60.0);
        assert!(rt.find("viewer-lazy-mount-pill").is_none());
        assert_eq!(file_drop_lazy_mount_pill_label(&rt.state), None);
        assert!(rt.state.file_drop.confirmed_lazy_mount_ids.is_empty());
        assert!(rt.state.file_drop.active_mounts.is_empty());
        assert!(!rt.state.file_drop.mount_popover_open);
    }

    #[test]
    fn transfer_progress_pill_formats_rate_and_cancel_button_invokes_exact_id() {
        use plugged_in_session::{PifsDirection, PifsTransferProgress};
        use std::sync::{Arc, Mutex};

        let cancelled = Arc::new(Mutex::new(Vec::<u64>::new()));
        let cancelled_cb = Arc::clone(&cancelled);
        let mut rt = Runtime::new(
            ViewerState::scene_viewer_live(),
            view,
            (1280.0, 800.0),
            Env::new(true, 1.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.find("viewer-transfer-progress-pill").is_none());

        rt.update(|s, _| {
            s.set_file_drop_actions(
                Arc::new(move |tid| {
                    cancelled_cb
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(tid);
                    true
                }),
                Arc::new(|_| false),
            );
            let drop_gen = s.viewer_generation;
            assert!(s.apply_file_drop_progress(
                drop_gen,
                PifsTransferProgress {
                    transfer_id: 42,
                    direction: PifsDirection::ViewerToHost,
                    files_completed: 1,
                    total_files: 2,
                    bytes_transferred: 8 * 1024 * 1024,
                    total_bytes: 16 * 1024 * 1024,
                    bytes_per_sec: (25.4_f64 * 1024.0 * 1024.0) as u64,
                },
            ));
            // Stale generation progress must be ignored.
            assert!(!s.apply_file_drop_progress(
                drop_gen.wrapping_sub(1),
                PifsTransferProgress {
                    transfer_id: 99,
                    direction: PifsDirection::ViewerToHost,
                    files_completed: 0,
                    total_files: 1,
                    bytes_transferred: 1024,
                    total_bytes: 2048,
                    bytes_per_sec: 1024,
                },
            ));
        });
        let _ = rt.frame(1.0 / 60.0);
        assert!(rt.find("viewer-transfer-progress-pill").is_some());
        assert_eq!(
            format_transfer_progress_label(&rt.state),
            Some((42, "Sending 8.0 MB / 16.0 MB (25.4 MB/s)".to_owned()))
        );

        let (x, y) = rt
            .find("viewer-transfer-cancel-btn")
            .expect("expected cancel button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        let _ = rt.frame(2.0 / 60.0);

        assert_eq!(
            *cancelled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![42]
        );
        assert!(rt.find("viewer-transfer-progress-pill").is_none());
        assert!(rt.state.file_drop.inflight_transfers.is_empty());
        assert_eq!(rt.state.notice.as_deref(), Some("Cancelled file transfer"));
    }

    #[test]
    fn lazy_mount_pill_opens_popover_and_unmounts_exact_sibling() {
        use crate::state::FileDropStatus;
        use std::sync::{Arc, Mutex};

        let unmounted = Arc::new(Mutex::new(Vec::<u64>::new()));
        let unmounted_cb = Arc::clone(&unmounted);
        let mut rt = Runtime::new(
            ViewerState::scene_viewer_live(),
            view,
            (1280.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.update(|s, _| {
            s.set_file_drop_actions(
                Arc::new(|_| false),
                Arc::new(move |tid| {
                    unmounted_cb
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(tid);
                    true
                }),
            );
            let drop_gen = s.viewer_generation;
            assert!(s.apply_file_drop_status(
                drop_gen,
                FileDropStatus::LazyMountActive {
                    transfer_id: 11,
                    total_entries: 1,
                    total_bytes: 512,
                    mount_confirmed: true,
                    mount_label: Some("Alpha".into()),
                },
            ));
            assert!(s.apply_file_drop_status(
                drop_gen,
                FileDropStatus::LazyMountActive {
                    transfer_id: 22,
                    total_entries: 3,
                    total_bytes: 4096,
                    mount_confirmed: false,
                    mount_label: Some("Beta".into()),
                },
            ));
        });
        let _ = rt.frame(0.0);
        assert!(rt.find("viewer-lazy-mount-pill").is_some());
        assert!(rt.find("viewer-lazy-mount-popover").is_none());

        let click = |rt: &mut Runtime<ViewerState>, key: &str| {
            let (x, y) = rt.find(key).expect("expected element key");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            let _ = rt.frame(1.0 / 60.0);
        };

        click(&mut rt, "viewer-lazy-mount-pill");
        assert!(rt.find("viewer-lazy-mount-popover").is_some());
        assert!(rt.find("viewer-lazy-unmount-11").is_some());
        assert!(rt.find("viewer-lazy-unmount-22").is_some());

        click(&mut rt, "viewer-lazy-unmount-11");
        assert_eq!(
            *unmounted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![11]
        );
        assert!(!rt.state.file_drop.active_mounts.contains_key(&11));
        assert!(rt.state.file_drop.active_mounts.contains_key(&22));
        assert!(rt.find("viewer-lazy-mount-popover").is_some());
        assert!(rt.find("viewer-lazy-unmount-11").is_none());
        assert!(rt.find("viewer-lazy-unmount-22").is_some());

        click(&mut rt, "viewer-lazy-unmount-22");
        assert_eq!(
            *unmounted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![11, 22]
        );
        assert!(rt.state.file_drop.active_mounts.is_empty());
        assert!(!rt.state.file_drop.mount_popover_open);
        assert!(rt.find("viewer-lazy-mount-popover").is_none());
        assert!(rt.find("viewer-lazy-mount-pill").is_none());
    }
}
