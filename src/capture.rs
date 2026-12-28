//! Tier 2 immersive keyboard capture, Tier 3 FPS pointer lock (`PointerMode::locked()` +
//! cumulative `InputKind::MouseAccum`), lock-free real-time `MacViewerInputTap` bridge, and
//! `AppSpec::poll` raw-pointer / HUD / auto-lock driver.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use arc_swap::ArcSwapOption;
use plugged_in_desktop_surface::capture::CaptureTier;
use plugged_in_protocol::{InputEvent, InputKind};
use plugged_in_session::{PinnedViewerHandle, ScreenShareHandle};
use rune::{Mods, PhysicalKeyCode, PointerButton, Tx, WakeKey};

use crate::state::ViewerState;

/// Lifetime of the subtle top-centre capture HUD pill (`2.2 s`).
pub(crate) const CAPTURE_HUD_TTL_US: u64 = 2_200_000;

/// HUD pill message shown when releasing capture via `⌃⌥Esc` or toolbar toggle.
pub(crate) const HUD_INPUT_RELEASED: &str = "Input released";

/// Keyed Rune wake for expiring the 2.2 s capture HUD pill.
pub(crate) const WAKE_KEY_CAPTURE_HUD: WakeKey = WakeKey::new(0x5049_4348); // "PICH"

/// Keyed Rune wake for advancing `AutoPointerLockDetector` debounce timers when no new `PICR`
/// packet arrives after a hide/show cursor transition.
pub(crate) const WAKE_KEY_AUTO_LOCK: WakeKey = WakeKey::new(0x5049_414C); // "PIAL"

/// Returns `true` when the Command/Super key is held in `mods`, accounting for Rune reporting
/// `mods.cmd == true` alongside `mods.ctrl` on non-macOS platforms.
#[inline]
#[must_use]
pub(crate) const fn has_super_or_mac_cmd(mods: Mods) -> bool {
    if cfg!(target_os = "macos") {
        mods.cmd || mods.logo
    } else {
        mods.logo
    }
}

/// Returns `true` for non-modifier typing keys (`KeyA..KeyZ`, digits, punctuation, `Space`,
/// `Enter`, `Backspace`) used to suppress hide-cursor-while-typing false positives in
/// `AutoPointerLockDetector`.
#[inline]
#[must_use]
pub(crate) const fn is_typing_physical_key(code: PhysicalKeyCode) -> bool {
    matches!(
        code,
        PhysicalKeyCode::KeyA
            | PhysicalKeyCode::KeyB
            | PhysicalKeyCode::KeyC
            | PhysicalKeyCode::KeyD
            | PhysicalKeyCode::KeyE
            | PhysicalKeyCode::KeyF
            | PhysicalKeyCode::KeyG
            | PhysicalKeyCode::KeyH
            | PhysicalKeyCode::KeyI
            | PhysicalKeyCode::KeyJ
            | PhysicalKeyCode::KeyK
            | PhysicalKeyCode::KeyL
            | PhysicalKeyCode::KeyM
            | PhysicalKeyCode::KeyN
            | PhysicalKeyCode::KeyO
            | PhysicalKeyCode::KeyP
            | PhysicalKeyCode::KeyQ
            | PhysicalKeyCode::KeyR
            | PhysicalKeyCode::KeyS
            | PhysicalKeyCode::KeyT
            | PhysicalKeyCode::KeyU
            | PhysicalKeyCode::KeyV
            | PhysicalKeyCode::KeyW
            | PhysicalKeyCode::KeyX
            | PhysicalKeyCode::KeyY
            | PhysicalKeyCode::KeyZ
            | PhysicalKeyCode::Digit0
            | PhysicalKeyCode::Digit1
            | PhysicalKeyCode::Digit2
            | PhysicalKeyCode::Digit3
            | PhysicalKeyCode::Digit4
            | PhysicalKeyCode::Digit5
            | PhysicalKeyCode::Digit6
            | PhysicalKeyCode::Digit7
            | PhysicalKeyCode::Digit8
            | PhysicalKeyCode::Digit9
            | PhysicalKeyCode::Space
            | PhysicalKeyCode::Enter
            | PhysicalKeyCode::Backspace
            | PhysicalKeyCode::Minus
            | PhysicalKeyCode::Equal
            | PhysicalKeyCode::BracketLeft
            | PhysicalKeyCode::BracketRight
            | PhysicalKeyCode::Backslash
            | PhysicalKeyCode::Semicolon
            | PhysicalKeyCode::Quote
            | PhysicalKeyCode::Backquote
            | PhysicalKeyCode::Comma
            | PhysicalKeyCode::Period
            | PhysicalKeyCode::Slash
    )
}

/// Maps Rune's [`PointerButton`] to the wire `InputKind::MouseButton` button index
/// (`0=Primary, 1=Secondary, 2=Middle, 3=Back, 4=Forward`).
#[inline]
#[must_use]
pub(crate) const fn pointer_button_to_wire(button: PointerButton) -> Option<u16> {
    match button {
        PointerButton::Primary => Some(0),
        PointerButton::Secondary => Some(1),
        PointerButton::Middle => Some(2),
        PointerButton::Back => Some(3),
        PointerButton::Forward => Some(4),
        PointerButton::Other(n) => Some(n),
        _ => None,
    }
}

/// Normalise sensitivity into a safe positive finite multiplier (defaults to `1.0`).
#[inline]
#[must_use]
fn sanitize_sensitivity(sensitivity: f32) -> f32 {
    if sensitivity.is_finite() && sensitivity > 0.0 {
        sensitivity
    } else {
        1.0
    }
}

/// Sender-side cumulative relative mouse accumulator matching `plugged_in_protocol::MouseAccumulator`
/// wire convention (`InputKind::MouseAccum`: `val_a = acc_x`, `val_b = acc_y`, wrapping `i32`),
/// preserving fractional `f32` remainders across Rune raw pointer polls.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct RelativeMouseAccumulator {
    acc_x: i32,
    acc_y: i32,
    rel_rem_x: f32,
    rel_rem_y: f32,
}

impl RelativeMouseAccumulator {
    /// Reset cumulative totals and fractional remainders (called on entering/exiting Tier 3).
    pub(crate) fn reset(&mut self) {
        self.acc_x = 0;
        self.acc_y = 0;
        self.rel_rem_x = 0.0;
        self.rel_rem_y = 0.0;
    }

    /// Fold one `f32` relative delta scaled by `sensitivity` and return the new cumulative
    /// `(acc_x, acc_y)` pair if at least 1 integer pixel accumulated on either axis.
    #[must_use]
    pub(crate) fn push_f32(&mut self, dx: f32, dy: f32, sensitivity: f32) -> Option<(i32, i32)> {
        if !dx.is_finite() || !dy.is_finite() {
            return None;
        }
        let sens = sanitize_sensitivity(sensitivity);
        let total_x = self.rel_rem_x + dx * sens;
        let total_y = self.rel_rem_y + dy * sens;
        let ix = total_x.trunc() as i32;
        let iy = total_y.trunc() as i32;
        self.rel_rem_x = total_x - ix as f32;
        self.rel_rem_y = total_y - iy as f32;
        if ix == 0 && iy == 0 {
            return None;
        }
        self.acc_x = self.acc_x.wrapping_add(ix);
        self.acc_y = self.acc_y.wrapping_add(iy);
        Some((self.acc_x, self.acc_y))
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn totals(&self) -> (i32, i32) {
        (self.acc_x, self.acc_y)
    }
}

/// Rare control / OS-chord event sent from the RT `MacViewerInputTap` callback thread to the UI
/// thread (drained in [`poll_viewer`]).
#[cfg_attr(
    not(any(target_os = "macos", test)),
    allow(dead_code, reason = "macOS-only capture helper exercised in tests")
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TapUiEvent {
    /// OS-eaten chord key edge (`Cmd+Tab`, `Cmd+Space`, `Cmd+H`, `Cmd+M`, `Ctrl+Arrows`) routed
    /// through `ViewerState::forward_physical_key` so `KeyTranslator` translates `Cmd+Tab -> Alt+Tab`.
    Key { hid: u8, pressed: bool },
    /// RT callback detected `⌃⌥Esc` / `⌃⌥⇧Esc` and already atomically disabled itself.
    ReleaseChordTriggered,
    /// macOS timed out or disabled the tap; UI thread sends `ReleaseAll`.
    TapDisabledByTimeout,
}

/// Lock-free bridge connecting the real-time macOS `CGEventTap` callback thread to the active
/// `PinnedViewerHandle` (1000 Hz zero-hop mouse/button/scroll forwarding) and the Rune UI thread
/// (rare OS chords, release chord, timeout recovery).
pub(crate) struct RtTapBridge {
    /// Shared lock-free slot pointing at the active [`PinnedViewerHandle`].
    pinned_viewer: Arc<ArcSwapOption<PinnedViewerHandle>>,
    /// Optional explicit CLI harness session for `--listen` benchmarks/testing.
    harness_session: ArcSwapOption<ScreenShareHandle>,
    /// Shared monotonic input sequence counter (same counter as `ViewerState`, preventing `SeqWindow`
    /// collisions between RT mouse events and UI keyboard events).
    #[cfg_attr(
        not(any(target_os = "macos", test)),
        allow(dead_code, reason = "macOS-only capture helper exercised in tests")
    )]
    seq: Arc<AtomicU64>,
    /// Count of RT-forwarded input events (added into `ViewerState::live_input_events_sent`).
    events_sent: AtomicU64,
    /// `true` while interactive input forwarding is permitted.
    input_allowed: AtomicBool,
    /// `true` ONLY while `MacViewerInputTap` is actively streaming Tier 3 pointer events on the RT
    /// thread (causes `poll_viewer` to discard Rune's drained raw motion/buttons for zero
    /// double-delivery).
    streaming_pointer: AtomicBool,
    /// Cumulative relative mouse totals for `InputKind::MouseAccum` (`val_a = acc_x, val_b = acc_y`).
    acc_x: AtomicI32,
    acc_y: AtomicI32,
    /// `f32::to_bits()` fractional sub-pixel remainders so non-integer sensitivity never drops
    /// slow single-count relative mouse deltas on the RT tap thread.
    rel_rem_x_bits: AtomicU32,
    rel_rem_y_bits: AtomicU32,
    /// `f32::to_bits()` pointer lock sensitivity multiplier.
    sensitivity_bits: AtomicU32,
    /// Rare OS-chord / release / timeout events queued for UI-thread drain in `poll_viewer`.
    ui_events: Mutex<VecDeque<TapUiEvent>>,
    /// Rune window waker so queued `TapUiEvent`s wake `poll_viewer` immediately.
    waker: OnceLock<rune::Waker>,
    /// Test-only capture of RT-forwarded `InputEvent`s (never allocated in production).
    #[cfg(test)]
    rt_wire_log: Mutex<Vec<InputEvent>>,
}

impl fmt::Debug for RtTapBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtTapBridge")
            .field("has_pinned_viewer", &self.pinned_viewer.load().is_some())
            .field("has_harness", &self.harness_session.load().is_some())
            .field("input_allowed", &self.input_allowed.load(Ordering::Relaxed))
            .field("streaming_pointer", &self.is_streaming_pointer())
            .field("acc_x", &self.acc_x.load(Ordering::Relaxed))
            .field("acc_y", &self.acc_y.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl RtTapBridge {
    #[must_use]
    pub(crate) fn new(
        pinned_viewer: Arc<ArcSwapOption<PinnedViewerHandle>>,
        seq: Arc<AtomicU64>,
    ) -> Self {
        Self {
            pinned_viewer,
            harness_session: ArcSwapOption::empty(),
            seq,
            events_sent: AtomicU64::new(0),
            input_allowed: AtomicBool::new(false),
            streaming_pointer: AtomicBool::new(false),
            acc_x: AtomicI32::new(0),
            acc_y: AtomicI32::new(0),
            rel_rem_x_bits: AtomicU32::new(0.0_f32.to_bits()),
            rel_rem_y_bits: AtomicU32::new(0.0_f32.to_bits()),
            sensitivity_bits: AtomicU32::new(1.0_f32.to_bits()),
            ui_events: Mutex::new(VecDeque::new()),
            waker: OnceLock::new(),
            #[cfg(test)]
            rt_wire_log: Mutex::new(Vec::new()),
        }
    }

    /// Attach an optional explicit CLI harness session for `--listen` benchmarks/testing.
    pub(crate) fn set_harness_session(&self, harness_session: Option<Arc<ScreenShareHandle>>) {
        self.harness_session.store(harness_session);
    }

    pub(crate) fn set_waker(&self, waker: rune::Waker) {
        let _ = self.waker.set(waker);
    }

    pub(crate) fn set_input_allowed(&self, allowed: bool) {
        self.input_allowed.store(allowed, Ordering::Release);
    }

    pub(crate) fn set_sensitivity(&self, sensitivity: f32) {
        let sens = sanitize_sensitivity(sensitivity);
        self.sensitivity_bits
            .store(sens.to_bits(), Ordering::Release);
    }

    #[cfg_attr(
        not(any(target_os = "macos", test)),
        allow(dead_code, reason = "macOS-only capture helper exercised in tests")
    )]
    pub(crate) fn set_streaming_pointer(&self, streaming: bool) {
        self.streaming_pointer.store(streaming, Ordering::Release);
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_streaming_pointer(&self) -> bool {
        self.streaming_pointer.load(Ordering::Acquire)
    }

    #[inline]
    #[must_use]
    pub(crate) fn events_sent(&self) -> u64 {
        self.events_sent.load(Ordering::Relaxed)
    }

    pub(crate) fn reset_mouse_accum(&self) {
        self.acc_x.store(0, Ordering::Release);
        self.acc_y.store(0, Ordering::Release);
        self.rel_rem_x_bits
            .store(0.0_f32.to_bits(), Ordering::Release);
        self.rel_rem_y_bits
            .store(0.0_f32.to_bits(), Ordering::Release);
    }

    #[cfg_attr(
        not(any(target_os = "macos", test)),
        allow(dead_code, reason = "macOS-only capture helper exercised in tests")
    )]
    #[inline]
    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    /// Lock-free forward of a single [`InputEvent`] directly from the RT tap thread into the live
    /// `PinnedViewerHandle` (or CLI harness fallback).
    #[cfg_attr(
        not(any(target_os = "macos", test)),
        allow(dead_code, reason = "macOS-only capture helper exercised in tests")
    )]
    fn forward_rt_event(&self, kind: InputKind, code: u16, val_a: i32, val_b: i32) {
        if !self.input_allowed.load(Ordering::Acquire) {
            return;
        }
        let seq = self.next_seq();
        let ts = plugged_in_media::now_monotonic_us();
        let ev = InputEvent::new(seq, ts, kind, code, val_a, val_b);
        self.events_sent.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        self.rt_wire_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ev);
        if let Some(viewer) = self.pinned_viewer.load().as_deref() {
            if viewer.allow_input() {
                viewer.forward_input(ev);
            }
        } else if let Some(harness) = self.harness_session.load().as_deref() {
            harness.send(plugged_in_session::SessionCommand::ForwardInput(ev));
        }
    }

    /// Lock-free RT handler for raw relative mouse motion (`InputKind::MouseAccum`).
    #[cfg_attr(
        not(any(target_os = "macos", test)),
        allow(dead_code, reason = "macOS-only capture helper exercised in tests")
    )]
    pub(crate) fn handle_rt_mouse_relative(&self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        let sens = sanitize_sensitivity(f32::from_bits(
            self.sensitivity_bits.load(Ordering::Acquire),
        ));
        let (ix, iy) = if (sens - 1.0).abs() < 1e-4 {
            (dx, dy)
        } else {
            (
                accumulate_scaled_delta(&self.rel_rem_x_bits, dx, sens),
                accumulate_scaled_delta(&self.rel_rem_y_bits, dy, sens),
            )
        };
        if ix == 0 && iy == 0 {
            return;
        }
        let acc_x = self.acc_x.fetch_add(ix, Ordering::AcqRel).wrapping_add(ix);
        let acc_y = self.acc_y.fetch_add(iy, Ordering::AcqRel).wrapping_add(iy);
        self.forward_rt_event(InputKind::MouseAccum, 0, acc_x, acc_y);
    }

    /// Lock-free RT handler for mouse button press/release (`InputKind::MouseButton`).
    #[cfg_attr(
        not(any(target_os = "macos", test)),
        allow(dead_code, reason = "macOS-only capture helper exercised in tests")
    )]
    pub(crate) fn handle_rt_mouse_button(&self, button: u16, pressed: bool) {
        self.forward_rt_event(InputKind::MouseButton, button, i32::from(pressed), 0);
    }

    /// Lock-free RT handler for continuous trackpad scroll (`InputKind::ScrollContinuous`).
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "macOS-only capture helper")
    )]
    pub(crate) fn handle_rt_scroll_continuous(&self, packed_code: u16, dx: i32, dy: i32) {
        self.forward_rt_event(InputKind::ScrollContinuous, packed_code, dx, dy);
    }

    /// Lock-free RT handler for discrete wheel scroll (`InputKind::ScrollDiscrete`).
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "macOS-only capture helper")
    )]
    pub(crate) fn handle_rt_scroll_discrete(&self, dx: i32, dy: i32) {
        self.forward_rt_event(InputKind::ScrollDiscrete, 0, dx, dy);
    }

    /// Queue a rare UI-thread event (`Key`, `ReleaseChordTriggered`, `TapDisabledByTimeout`) and
    /// wake Rune's event loop so `poll_viewer` drains it promptly.
    #[cfg_attr(
        not(any(target_os = "macos", test)),
        allow(dead_code, reason = "macOS-only capture helper exercised in tests")
    )]
    pub(crate) fn push_ui_event(&self, event: TapUiEvent) {
        if matches!(event, TapUiEvent::ReleaseChordTriggered) {
            self.streaming_pointer.store(false, Ordering::Release);
        }
        {
            let mut q = self
                .ui_events
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            q.push_back(event);
        }
        if let Some(waker) = self.waker.get() {
            waker();
        }
    }

    /// Drain queued UI-thread events without holding the queue lock while executing handlers.
    pub(crate) fn drain_ui_events(&self) -> Vec<TapUiEvent> {
        let mut q = self
            .ui_events
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if q.is_empty() {
            return Vec::new();
        }
        q.drain(..).collect()
    }

    /// Dispatch one [`plugged_in_platform::MacViewerTapEvent`] directly from the RT callback.
    #[cfg(target_os = "macos")]
    pub(crate) fn handle_mac_tap_event(&self, event: plugged_in_platform::MacViewerTapEvent) {
        use plugged_in_platform::MacViewerTapEvent;
        match event {
            MacViewerTapEvent::MouseRelative { dx, dy } => {
                self.handle_rt_mouse_relative(dx, dy);
            }
            MacViewerTapEvent::MouseButton { button, pressed } => {
                self.handle_rt_mouse_button(button, pressed);
            }
            MacViewerTapEvent::ScrollContinuous {
                packed_code,
                dx,
                dy,
            } => {
                self.handle_rt_scroll_continuous(packed_code, dx, dy);
            }
            MacViewerTapEvent::ScrollDiscrete { dx, dy } => {
                self.handle_rt_scroll_discrete(dx, dy);
            }
            MacViewerTapEvent::Key { hid, pressed } => {
                self.push_ui_event(TapUiEvent::Key { hid, pressed });
            }
            MacViewerTapEvent::ReleaseChordTriggered => {
                self.push_ui_event(TapUiEvent::ReleaseChordTriggered);
            }
            MacViewerTapEvent::TapDisabledByTimeout => {
                self.push_ui_event(TapUiEvent::TapDisabledByTimeout);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn take_rt_wire_log(&self) -> Vec<InputEvent> {
        std::mem::take(
            &mut *self
                .rt_wire_log
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

/// Optional macOS `MacViewerInputTap` lifecycle wrapper.
///
/// Never calls `prompt_macos_accessibility_trust()` automatically on startup; only starts the
/// tap lazily when entering Tier 2 / Tier 3 and `macos_accessibility_trusted()` is already `true`.
#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
pub(crate) struct MacTapController {
    tap: Option<plugged_in_platform::MacViewerInputTap>,
}

#[cfg(target_os = "macos")]
impl MacTapController {
    pub(crate) fn new() -> Self {
        Self { tap: None }
    }

    fn ensure_started(&mut self, bridge: &Arc<RtTapBridge>) -> bool {
        if self.tap.is_some() {
            return true;
        }
        if !plugged_in_platform::macos_accessibility_trusted() {
            return false;
        }
        let rt_bridge = Arc::clone(bridge);
        match plugged_in_platform::MacViewerInputTap::start(move |ev| {
            rt_bridge.handle_mac_tap_event(ev);
        }) {
            Ok(tap) => {
                self.tap = Some(tap);
                true
            }
            Err(_) => false,
        }
    }

    /// Synchronise `MacViewerInputTap` mode and `window_is_key` gate with current capture state.
    pub(crate) fn sync(
        &mut self,
        bridge: &Arc<RtTapBridge>,
        tier: CaptureTier,
        window_is_key: bool,
        can_forward: bool,
        is_fixture_scene: bool,
    ) {
        use plugged_in_platform::MacViewerTapMode;

        let desired = if !can_forward || !window_is_key || is_fixture_scene {
            MacViewerTapMode::Disabled
        } else {
            match tier {
                CaptureTier::Uncaptured => MacViewerTapMode::Disabled,
                CaptureTier::KeyboardCaptured => MacViewerTapMode::KeyboardSystemChordsOnly,
                CaptureTier::PointerLocked => MacViewerTapMode::FullPointerAndKeyboard,
            }
        };

        if desired != MacViewerTapMode::Disabled && self.tap.is_none() {
            let _ = self.ensure_started(bridge);
        }

        if let Some(tap) = &self.tap {
            tap.set_window_is_key(window_is_key);
            tap.set_mode(desired);
            let streaming = desired == MacViewerTapMode::FullPointerAndKeyboard && tap.is_active();
            bridge.set_streaming_pointer(streaming);
        } else {
            bridge.set_streaming_pointer(false);
        }
    }

    /// Immediately update `window_is_key` on the live tap (lock-free atomic store).
    pub(crate) fn set_window_is_key(&self, is_key: bool) {
        if let Some(tap) = &self.tap {
            tap.set_window_is_key(is_key);
        }
    }

    /// Immediately disable the tap without tearing down its thread.
    pub(crate) fn disable(&mut self, bridge: &Arc<RtTapBridge>) {
        bridge.set_streaming_pointer(false);
        if let Some(tap) = &self.tap {
            tap.set_mode(plugged_in_platform::MacViewerTapMode::Disabled);
        }
    }

    /// Stop and join the tap thread cleanly on app exit teardown.
    pub(crate) fn shutdown(&mut self, bridge: &Arc<RtTapBridge>) {
        self.disable(bridge);
        self.tap = None;
    }
}

/// Frame-start `AppSpec::poll` callback:
/// - Flushes any pending `PointerMode` transition
/// - Auto-enters Tier 2 on fullscreen transition when interactive and focused
/// - Drains queued `MacViewerInputTap` UI events (`Cmd+Tab`, `⌃⌥Esc`, timeout)
/// - Drains Rune raw pointer motion & buttons in Tier 3 (discarded when RT tap is active)
/// - Advances `AutoPointerLockDetector` debounce timers
/// - Expires the 2.2 s capture HUD pill
///
/// Calls `tx.live_only()` and returns `false` whenever nothing UI-visible changed so `poll`
/// causes zero unnecessary view rebuilds.
pub(crate) fn poll_viewer(state: &mut ViewerState, _t: f64, tx: &mut Tx) -> bool {
    let now_us = plugged_in_media::now_monotonic_us();
    poll_viewer_at(state, tx, now_us)
}

/// Deterministic timestamp variant of [`poll_viewer`] for unit tests.
pub(crate) fn poll_viewer_at(state: &mut ViewerState, tx: &mut Tx, now_us: u64) -> bool {
    let mut ui_changed = false;

    state.flush_pointer_mode(tx);

    // Auto-enter Tier 2 keyboard capture on entering immersive fullscreen while interactive.
    let is_fullscreen = state.immersive_fullscreen.load(Ordering::Acquire);
    if is_fullscreen && !state.was_immersive_fullscreen {
        state.was_immersive_fullscreen = true;
        if state.can_forward_input()
            && state.window_is_focused
            && state.capture.tier() == CaptureTier::Uncaptured
            && state.enter_keyboard_capture(Some(tx), now_us)
        {
            ui_changed = true;
        }
    } else if !is_fullscreen {
        state.was_immersive_fullscreen = false;
    }

    // Drain rare OS-chord / release / timeout events emitted by `MacViewerInputTap`.
    for ev in state.rt_bridge.drain_ui_events() {
        match ev {
            TapUiEvent::Key { hid, pressed } => {
                if state.can_forward_input() {
                    state.forward_physical_key(hid, pressed);
                }
            }
            TapUiEvent::ReleaseChordTriggered => {
                if state.release_capture(Some(tx), now_us) {
                    ui_changed = true;
                }
            }
            TapUiEvent::TapDisabledByTimeout => {
                state.release_all_remote();
            }
        }
    }

    // Drain Rune raw pointer motion & buttons in Tier 3. Always drain while pointer-locked so
    // buffered deltas never leak after unlock; discard when the RT `MacViewerInputTap` is already
    // streaming Tier 3 pointer events directly (zero double-delivery).
    if state.capture.is_pointer_locked() {
        let [dx, dy] = tx.take_raw_pointer_motion();
        let buttons = tx.take_raw_pointer_buttons();
        if !state.is_rt_tap_streaming_pointer() {
            state.process_rune_raw_pointer(dx, dy, &buttons);
        }
    }

    // Advance `AutoPointerLockDetector` debounce timers even if no new `PICR` packet arrived.
    if state.evaluate_auto_lock(Some(tx), now_us) {
        ui_changed = true;
    }

    // Expire the 2.2 s capture HUD pill when its TTL elapses.
    if state.expire_capture_hud(now_us) {
        ui_changed = true;
    } else if let Some((_, expires_us)) = state.capture_hud_message {
        let remaining_us = expires_us.saturating_sub(now_us).max(1_000);
        tx.wake_after_key(WAKE_KEY_CAPTURE_HUD, Duration::from_micros(remaining_us));
    }

    if !ui_changed {
        tx.live_only();
    }
    ui_changed
}

/// Lock-free fractional-remainder scaling for RT mouse deltas so slow single-count moves at
/// non-integer sensitivity (e.g. `0.4`) accumulate accurately instead of rounding to zero.
#[cfg_attr(
    not(any(target_os = "macos", test)),
    allow(dead_code, reason = "macOS-only capture helper exercised in tests")
)]
fn accumulate_scaled_delta(rem_bits: &AtomicU32, delta: i32, sens: f32) -> i32 {
    if delta == 0 {
        return 0;
    }
    let scaled = delta as f32 * sens;
    let mut current_bits = rem_bits.load(Ordering::Acquire);
    loop {
        let prev_rem = f32::from_bits(current_bits);
        let safe_rem = if prev_rem.is_finite() { prev_rem } else { 0.0 };
        let total = safe_rem + scaled;
        let clamped = total.clamp(i32::MIN as f32, i32::MAX as f32);
        let whole = clamped.trunc() as i32;
        let next_rem = if (clamped - total).abs() > 0.0 {
            0.0
        } else {
            total - whole as f32
        };
        let next_bits = if next_rem.is_finite() {
            next_rem.to_bits()
        } else {
            0.0_f32.to_bits()
        };
        match rem_bits.compare_exchange_weak(
            current_bits,
            next_bits,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return whole,
            Err(observed) => current_bits = observed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugged_in_desktop_surface::capture::{HUD_POINTER_LOCKED, PointerLockReason};
    use plugged_in_protocol::{KeyboardProfile, MouseAccumulator, hid};
    use rune::PointerButtonEvent;

    use crate::state::WireInput;

    #[test]
    fn relative_mouse_accumulator_preserves_fractional_remainders_and_matches_protocol() {
        let mut sender = RelativeMouseAccumulator::default();
        let mut remote = MouseAccumulator::new();

        // Sub-pixel deltas accumulate without dropping until crossing >= 1.0 px.
        assert_eq!(sender.push_f32(0.4, -0.3, 1.0), None);
        assert_eq!(sender.push_f32(0.4, -0.3, 1.0), None);
        let (ax1, ay1) = sender.push_f32(0.4, -0.6, 1.0).expect("crossed 1 px");
        assert_eq!((ax1, ay1), (1, -1));
        assert_eq!(remote.apply_remote(1, ax1, ay1), Some((1, -1)));

        // Remaining (0.2, -0.2) plus sensitivity 2.0 on (1.4, 0.6) -> (3.0, 1.0).
        let (ax2, ay2) = sender.push_f32(1.4, 0.6, 2.0).expect("scaled delta");
        assert_eq!((ax2, ay2), (4, 0));
        // Simulate packet 2 dropped, packet 3 arrives with +5, +3 -> remote self-heals full delta!
        let (ax3, ay3) = sender.push_f32(5.0, 3.0, 1.0).expect("delta 3");
        assert_eq!((ax3, ay3), (9, 3));
        assert_eq!(remote.apply_remote(3, ax3, ay3), Some((8, 4)));
        assert_eq!(sender.totals(), (9, 3));

        // Non-finite inputs are ignored cleanly.
        assert_eq!(sender.push_f32(f32::NAN, 1.0, 1.0), None);
        assert_eq!(sender.push_f32(1.0, f32::INFINITY, 1.0), None);

        // Reset zeroes cumulative totals and remainders.
        sender.reset();
        assert_eq!(sender.totals(), (0, 0));
        assert_eq!(sender.push_f32(0.5, 0.5, 1.0), None);
    }

    #[test]
    fn dual_engine_deduplication_discards_rune_raw_pointer_when_rt_tap_is_streaming() {
        let mut st = ViewerState::scene_viewer_live();
        let mut tx = Tx::default();
        assert!(st.enter_pointer_lock(PointerLockReason::Manual, Some(&mut tx), 1_000_000));
        st.wire_log.clear();

        // 1. Zero-TCC fallback (RT tap NOT streaming): Rune raw motion & buttons flow cleanly.
        assert!(!st.is_rt_tap_streaming_pointer());
        st.pointer_lock_sensitivity = 1.5;
        st.process_rune_raw_pointer(
            4.0,
            -2.0,
            &[
                PointerButtonEvent::down(PointerButton::Primary),
                PointerButtonEvent::down(PointerButton::Secondary),
                PointerButtonEvent::down(PointerButton::Middle),
                PointerButtonEvent::down(PointerButton::Back),
                PointerButtonEvent::up(PointerButton::Forward),
            ],
        );
        assert_eq!(
            st.wire_log,
            [
                WireInput::Event {
                    kind: InputKind::MouseAccum,
                    code: 0,
                    val_a: 6,
                    val_b: -3,
                },
                WireInput::Event {
                    kind: InputKind::MouseButton,
                    code: 0,
                    val_a: 1,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::MouseButton,
                    code: 1,
                    val_a: 1,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::MouseButton,
                    code: 2,
                    val_a: 1,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::MouseButton,
                    code: 3,
                    val_a: 1,
                    val_b: 0,
                },
                WireInput::Event {
                    kind: InputKind::MouseButton,
                    code: 4,
                    val_a: 0,
                    val_b: 0,
                },
            ]
        );

        // 2. RT MacViewerInputTap active: Rune's raw pointer drain is DISCARDED (zero double-delivery),
        //    while RT tap events stream directly with monotonic shared sequence numbers.
        st.wire_log.clear();
        st.pointer_lock_sensitivity = 1.0;
        st.sync_capture_backends(None);
        st.rt_bridge.set_streaming_pointer(true);
        assert!(st.is_rt_tap_streaming_pointer());

        st.process_rune_raw_pointer(
            10.0,
            10.0,
            &[PointerButtonEvent::down(PointerButton::Primary)],
        );
        assert!(
            st.wire_log.is_empty(),
            "Rune raw pointer events must be discarded while RT tap streams Tier 3"
        );

        let seq_before = st.input_seq;
        st.rt_bridge.handle_rt_mouse_relative(7, -4);
        st.rt_bridge.handle_rt_mouse_relative(3, 9);
        st.rt_bridge.handle_rt_mouse_button(0, true);
        let rt_events = st.rt_bridge.take_rt_wire_log();
        assert_eq!(rt_events.len(), 3);
        assert_eq!(rt_events[0].kind, InputKind::MouseAccum);
        assert_eq!((rt_events[0].val_a, rt_events[0].val_b), (7, -4));
        assert_eq!(rt_events[1].kind, InputKind::MouseAccum);
        assert_eq!((rt_events[1].val_a, rt_events[1].val_b), (10, 5));
        assert_eq!(rt_events[2].kind, InputKind::MouseButton);
        assert_eq!((rt_events[2].code, rt_events[2].val_a), (0, 1));
        // Sequence numbers never collide with UI-thread events.
        assert_eq!(rt_events[0].seq, seq_before + 1);
        assert_eq!(rt_events[1].seq, seq_before + 2);
        assert_eq!(rt_events[2].seq, seq_before + 3);
        assert_eq!(st.next_input_seq(), seq_before + 4);
    }

    #[test]
    fn rt_tap_ui_events_translate_cmd_tab_and_handle_release_chord_and_timeout() {
        let mut st = ViewerState::scene_viewer_live();
        st.set_keyboard_profile(KeyboardProfile::MacToLinux);
        let mut tx = Tx::default();

        // Enter Tier 2 keyboard capture, hold physical Cmd, and inject RT-intercepted Tab.
        assert!(st.enter_keyboard_capture(Some(&mut tx), 1_000_000));
        st.wire_log.clear();
        assert!(!st.forward_physical_key(hid::KEY_LEFT_GUI, true));
        st.rt_bridge.push_ui_event(TapUiEvent::Key {
            hid: hid::KEY_TAB,
            pressed: true,
        });
        st.rt_bridge.push_ui_event(TapUiEvent::Key {
            hid: hid::KEY_TAB,
            pressed: false,
        });
        assert!(!poll_viewer_at(&mut st, &mut tx, 1_100_000));
        assert_eq!(
            st.wire_log,
            [
                WireInput::key_down(u16::from(hid::KEY_LEFT_ALT)),
                WireInput::key_down(u16::from(hid::KEY_TAB)),
                WireInput::key_up(u16::from(hid::KEY_TAB)),
            ]
        );

        // TapDisabledByTimeout emits ReleaseAll.
        st.wire_log.clear();
        st.rt_bridge.push_ui_event(TapUiEvent::TapDisabledByTimeout);
        assert!(!poll_viewer_at(&mut st, &mut tx, 1_200_000));
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);

        // Enter Tier 3 (switches to Physical), then fire RT ReleaseChordTriggered.
        assert!(st.enter_pointer_lock(PointerLockReason::Manual, Some(&mut tx), 2_000_000));
        assert_eq!(st.keyboard_profile(), KeyboardProfile::Physical);
        assert_eq!(
            st.capture_hud_message.map(|(m, _)| m),
            Some(HUD_POINTER_LOCKED)
        );
        st.rt_bridge.set_streaming_pointer(true);
        st.wire_log.clear();

        st.rt_bridge
            .push_ui_event(TapUiEvent::ReleaseChordTriggered);
        // RT push immediately clears streaming_pointer before UI poll even runs.
        assert!(!st.is_rt_tap_streaming_pointer());
        assert!(poll_viewer_at(&mut st, &mut tx, 2_100_000));
        assert_eq!(st.capture.tier(), CaptureTier::Uncaptured);
        assert_eq!(st.keyboard_profile(), KeyboardProfile::MacToLinux);
        assert_eq!(
            st.capture_hud_message.map(|(m, _)| m),
            Some(HUD_INPUT_RELEASED)
        );
        assert_eq!(st.wire_log, [WireInput::ReleaseAll]);
    }

    #[test]
    fn capture_hud_expires_at_2_2_seconds_and_idle_poll_does_not_rebuild() {
        let mut st = ViewerState::scene_viewer_live();
        let mut tx = Tx::default();
        assert!(st.enter_keyboard_capture(Some(&mut tx), 5_000_000));
        assert!(st.capture_hud_message.is_some());

        // Before 2.2 s TTL: poll returns false (zero rebuilds).
        assert!(!poll_viewer_at(
            &mut st,
            &mut tx,
            5_000_000 + CAPTURE_HUD_TTL_US - 1
        ));
        assert!(st.capture_hud_message.is_some());

        // At 2.2 s TTL: poll expires pill and returns true once.
        assert!(poll_viewer_at(
            &mut st,
            &mut tx,
            5_000_000 + CAPTURE_HUD_TTL_US
        ));
        assert!(st.capture_hud_message.is_none());

        // Subsequent idle polls return false.
        assert!(!poll_viewer_at(
            &mut st,
            &mut tx,
            5_000_000 + CAPTURE_HUD_TTL_US + 500_000
        ));
    }

    #[test]
    fn rt_mouse_relative_preserves_subpixel_remainders_and_resets_cleanly() {
        let bridge = RtTapBridge::new(
            Arc::new(ArcSwapOption::empty()),
            Arc::new(AtomicU64::new(0)),
        );
        bridge.set_input_allowed(true);
        bridge.set_sensitivity(0.4);

        // Five single-count moves at sensitivity 0.4 total 2.0 counts; without remainder
        // preservation, `.round()` would drop every move to 0.
        for _ in 0..5 {
            bridge.handle_rt_mouse_relative(1, -1);
        }
        let log = bridge
            .rt_wire_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            log.len(),
            2,
            "expected 2 emitted MouseAccum events, got {log:?}"
        );
        assert_eq!((log[0].val_a, log[0].val_b), (1, -1));
        assert_eq!((log[1].val_a, log[1].val_b), (2, -2));
        drop(log);

        // Reset clears both cumulative totals and fractional remainders.
        bridge.handle_rt_mouse_relative(1, 0);
        bridge.reset_mouse_accum();
        bridge.handle_rt_mouse_relative(1, 0);
        let log = bridge
            .rt_wire_log
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(log.len(), 2, "reset must clear fractional remainder");
    }
}
