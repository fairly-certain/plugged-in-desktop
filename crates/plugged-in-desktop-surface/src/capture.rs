#![deny(unsafe_code)]

//! Pure-Rust Tier 2/3 input capture state machine, universal release-chord matcher, and
//! false-positive-free auto-pointer-lock detector shared by `plugged-in-desktop` and
//! `somewhere-desktop`.
//!
//! Keeps all state transitions deterministic and platform-independent so viewer UI layers only
//! apply the returned [`CaptureTransition`] / [`AutoLockAction`] effects (e.g. toggling
//! `PointerMode::locked()`, enabling/disabling `MacViewerInputTap`, switching `KeyTranslator`,
//! flashing the HUD pill, and emitting `ReleaseAll`).

/// Minimum continuous duration (`100 ms`) that the remote host cursor must stay hidden before
/// [`AutoPointerLockDetector`] engages Tier 3 FPS pointer lock.
pub const HIDDEN_LOCK_DEBOUNCE_US: u64 = 100_000;

/// Exclusion window (`400 ms`) after a bare typing `KeyDown` during which hiding the host cursor
/// (e.g. macOS/Linux hide-cursor-while-typing in a terminal or editor) must NOT trigger auto-lock.
pub const TYPING_EXCLUDE_WINDOW_US: u64 = 400_000;

/// Minimum continuous duration (`50 ms`) that the remote host cursor must stay visible while
/// auto-locked (e.g. opening an in-game pause menu) before [`AutoPointerLockDetector`] releases
/// pointer lock back to Tier 2.
pub const VISIBLE_UNLOCK_DEBOUNCE_US: u64 = 50_000;

/// Wire `CursorShape::Hidden` discriminant (`0`).
pub const CURSOR_SHAPE_HIDDEN: u8 = 0;

/// Wire `CursorShape::Arrow` discriminant (`1`).
pub const CURSOR_SHAPE_ARROW: u8 = 1;

/// Wire `CursorShape::IBeam` discriminant (`2`).
pub const CURSOR_SHAPE_IBEAM: u8 = 2;

/// HUD pill message shown when entering Tier 2 keyboard capture.
pub const HUD_KEYBOARD_CAPTURED: &str = "Keyboard captured · Press ⌃⌥Esc to release";

/// HUD pill message shown when entering Tier 3 FPS pointer lock.
pub const HUD_POINTER_LOCKED: &str =
    "Pointer locked (FPS) · Esc goes to remote · Press ⌃⌥Esc to release";

/// HUD pill message shown when releasing capture back to Tier 1.
pub const HUD_CAPTURE_RELEASED: &str = "Input capture released";

/// Active input-capture tier for a screen-sharing viewer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CaptureTier {
    /// Tier 1: Desktop uncaptured — single native cursor, `MouseAbs`, free window exit.
    #[default]
    Uncaptured,
    /// Tier 2: Immersive keyboard capture — canvas retains app/OS chords, free mouse exit.
    KeyboardCaptured,
    /// Tier 3: FPS pointer lock — `PointerMode::locked()`, relative `MouseAccum`, plain `Esc`
    /// passes through to the remote game.
    PointerLocked,
}

/// Reason Tier 3 FPS pointer lock was entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PointerLockReason {
    /// Explicitly triggered by the user (`⌃⌥M` or toolbar button).
    Manual,
    /// Automatically engaged after the remote game hid its cursor.
    AutoHostHidden,
}

/// Side-effect summary returned by every [`CaptureState`] transition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureTransition {
    /// `true` when [`CaptureTier`] changed.
    pub tier_changed: bool,
    /// `true` when pointer-lock engagement flipped (`PointerLocked` entered or exited).
    pub pointer_locked_changed: bool,
    /// `true` when the viewer must flush `KeyTranslator` and emit wire `ReleaseAll`.
    pub should_release_all: bool,
    /// Optional short-lived HUD pill message to surface to the user.
    pub hud_message: Option<&'static str>,
}

impl CaptureTransition {
    /// No-op transition with no state change or side effects.
    pub const NONE: Self = Self {
        tier_changed: false,
        pointer_locked_changed: false,
        should_release_all: false,
        hud_message: None,
    };
}

/// Pure three-tier capture state machine enforcing zero-stuck-key exit invariants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureState {
    tier: CaptureTier,
    lock_reason: Option<PointerLockReason>,
}

impl CaptureState {
    /// Creates a new uncaptured state (Tier 1).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            tier: CaptureTier::Uncaptured,
            lock_reason: None,
        }
    }

    /// Returns the active [`CaptureTier`].
    #[must_use]
    pub const fn tier(&self) -> CaptureTier {
        self.tier
    }

    /// Returns the active [`PointerLockReason`] when in [`CaptureTier::PointerLocked`].
    #[must_use]
    pub const fn lock_reason(&self) -> Option<PointerLockReason> {
        self.lock_reason
    }

    /// Returns `true` while Tier 3 FPS pointer lock is active.
    #[must_use]
    pub const fn is_pointer_locked(&self) -> bool {
        matches!(self.tier, CaptureTier::PointerLocked)
    }

    /// Returns `true` when Tier 3 pointer lock was engaged automatically by
    /// [`AutoPointerLockDetector`].
    #[must_use]
    pub const fn is_auto_pointer_locked(&self) -> bool {
        matches!(self.tier, CaptureTier::PointerLocked)
            && matches!(self.lock_reason, Some(PointerLockReason::AutoHostHidden))
    }

    /// Returns `true` when in Tier 2 (`KeyboardCaptured`) or Tier 3 (`PointerLocked`).
    #[must_use]
    pub const fn is_captured(&self) -> bool {
        !matches!(self.tier, CaptureTier::Uncaptured)
    }

    /// Transitions into Tier 2 (`KeyboardCaptured`).
    ///
    /// - From `Uncaptured`: enters `KeyboardCaptured` and returns the keyboard-captured HUD pill.
    /// - From `KeyboardCaptured`: no-op.
    /// - From `PointerLocked`: releases pointer lock down to `KeyboardCaptured` (e.g. auto-unlock
    ///   when a game pause menu shows the cursor) and requests `ReleaseAll` so no FPS keys or
    ///   buttons stick across the tier exit.
    pub fn enter_keyboard_capture(&mut self) -> CaptureTransition {
        match self.tier {
            CaptureTier::Uncaptured => {
                self.tier = CaptureTier::KeyboardCaptured;
                self.lock_reason = None;
                CaptureTransition {
                    tier_changed: true,
                    pointer_locked_changed: false,
                    should_release_all: false,
                    hud_message: Some(HUD_KEYBOARD_CAPTURED),
                }
            }
            CaptureTier::KeyboardCaptured => CaptureTransition::NONE,
            CaptureTier::PointerLocked => {
                self.tier = CaptureTier::KeyboardCaptured;
                self.lock_reason = None;
                CaptureTransition {
                    tier_changed: true,
                    pointer_locked_changed: true,
                    should_release_all: true,
                    hud_message: Some(HUD_KEYBOARD_CAPTURED),
                }
            }
        }
    }

    /// Transitions into Tier 3 (`PointerLocked`) with `reason`.
    ///
    /// If already pointer-locked, updates `lock_reason` (for example upgrading an auto-lock to
    /// [`PointerLockReason::Manual`]) without emitting a redundant transition or HUD pill.
    pub fn enter_pointer_lock(&mut self, reason: PointerLockReason) -> CaptureTransition {
        if self.tier == CaptureTier::PointerLocked {
            self.lock_reason = Some(reason);
            return CaptureTransition::NONE;
        }
        self.tier = CaptureTier::PointerLocked;
        self.lock_reason = Some(reason);
        CaptureTransition {
            tier_changed: true,
            pointer_locked_changed: true,
            should_release_all: false,
            hud_message: Some(HUD_POINTER_LOCKED),
        }
    }

    /// Releases capture back to Tier 1 (`Uncaptured`) on an explicit user release (`⌃⌥Esc` or
    /// toolbar toggle). No-op if already `Uncaptured`.
    pub fn release_to_uncaptured(&mut self) -> CaptureTransition {
        let prev = self.tier;
        if prev == CaptureTier::Uncaptured {
            self.lock_reason = None;
            return CaptureTransition::NONE;
        }
        self.tier = CaptureTier::Uncaptured;
        self.lock_reason = None;
        CaptureTransition {
            tier_changed: true,
            pointer_locked_changed: prev == CaptureTier::PointerLocked,
            should_release_all: true,
            hud_message: Some(HUD_CAPTURE_RELEASED),
        }
    }

    /// Handles window/canvas focus loss: always resets to [`CaptureTier::Uncaptured`] and requests
    /// `ReleaseAll`.
    pub fn on_focus_lost(&mut self) -> CaptureTransition {
        self.force_uncaptured_with_release(None)
    }

    /// Handles downgrade to `ViewOnly` or `Control Paused`: always resets to
    /// [`CaptureTier::Uncaptured`] and requests `ReleaseAll`.
    pub fn on_view_only_or_paused(&mut self) -> CaptureTransition {
        self.force_uncaptured_with_release(None)
    }

    /// Handles session disconnect or reconnect teardown: always resets to
    /// [`CaptureTier::Uncaptured`] and requests `ReleaseAll`.
    pub fn on_disconnect(&mut self) -> CaptureTransition {
        self.force_uncaptured_with_release(None)
    }

    fn force_uncaptured_with_release(
        &mut self,
        hud_message: Option<&'static str>,
    ) -> CaptureTransition {
        let prev = self.tier;
        self.tier = CaptureTier::Uncaptured;
        self.lock_reason = None;
        CaptureTransition {
            tier_changed: prev != CaptureTier::Uncaptured,
            pointer_locked_changed: prev == CaptureTier::PointerLocked,
            should_release_all: true,
            hud_message: if prev != CaptureTier::Uncaptured {
                hud_message
            } else {
                None
            },
        }
    }
}

/// Returns `true` when the pressed key combination matches the universal capture release chord
/// (`Ctrl + Option/Alt + Escape` or `Ctrl + Option/Alt + Shift + Escape`, ignoring `Shift` and
/// requiring `!cmd`).
#[must_use]
pub const fn is_release_chord(ctrl: bool, alt: bool, cmd: bool, is_escape: bool) -> bool {
    ctrl && alt && !cmd && is_escape
}

/// Decision returned by [`AutoPointerLockDetector::on_cursor_sample`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AutoLockAction {
    #[default]
    None,
    /// Remote host cursor remained hidden past [`HIDDEN_LOCK_DEBOUNCE_US`] outside the typing
    /// exclusion window: enter Tier 3 pointer lock with [`PointerLockReason::AutoHostHidden`].
    EngageAutoLock,
    /// Remote host cursor remained visible past [`VISIBLE_UNLOCK_DEBOUNCE_US`] while auto-locked:
    /// step down from Tier 3 to Tier 2 and sync `MouseAbs` to the host cursor coordinates.
    ReleaseAutoLock,
}

/// False-positive-free heuristic for automatically engaging and releasing Tier 3 FPS pointer lock
/// when a remote game hides or shows its cursor over `PICR`.
///
/// Prevents trapping hide-cursor-while-typing by requiring:
/// - `can_auto_lock == true` (feature enabled, canvas focused, pointer inside `fit_rect`,
///   interactive session),
/// - hidden state persisted for at least [`HIDDEN_LOCK_DEBOUNCE_US`] (`100 ms`),
/// - last visible cursor shape was NOT `IBeam` (`2`),
/// - no bare typing `KeyDown` occurred within the preceding [`TYPING_EXCLUDE_WINDOW_US`]
///   (`400 ms`), and
/// - auto-lock was not manually suppressed via `⌃⌥Esc` until the next click inside the video
///   rectangle or a full `visible: true -> false` cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoPointerLockDetector {
    last_typing_keydown_us: Option<u64>,
    last_visible_shape_code: u8,
    hidden_since_us: Option<u64>,
    visible_since_us: Option<u64>,
    suppressed_until_click_or_cycle: bool,
}

impl Default for AutoPointerLockDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoPointerLockDetector {
    /// Creates a fresh detector assuming an initial visible arrow cursor and no suppression.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_typing_keydown_us: None,
            last_visible_shape_code: CURSOR_SHAPE_ARROW,
            hidden_since_us: None,
            visible_since_us: None,
            suppressed_until_click_or_cycle: false,
        }
    }

    /// Returns `true` when a manual `⌃⌥Esc` release currently suppresses auto-re-lock.
    #[must_use]
    pub const fn is_suppressed(&self) -> bool {
        self.suppressed_until_click_or_cycle
    }

    /// Returns the last visible host `CursorShape` wire discriminant observed by the detector.
    #[must_use]
    pub const fn last_visible_shape_code(&self) -> u8 {
        self.last_visible_shape_code
    }

    /// Records a bare typing `KeyDown` timestamp (`us`) to suppress hide-cursor-while-typing
    /// false positives for [`TYPING_EXCLUDE_WINDOW_US`].
    pub fn on_typing_key_down(&mut self, now_us: u64) {
        self.last_typing_keydown_us = Some(now_us);
        self.hidden_since_us = None;
    }

    /// Records an intentional pointer click inside the fitted video rectangle, clearing any
    /// manual-release suppression so clicking back into a hidden-cursor game can auto-lock again.
    pub fn on_pointer_click_in_video(&mut self) {
        self.suppressed_until_click_or_cycle = false;
    }

    /// Records an explicit manual release (`⌃⌥Esc`): suppresses auto-re-lock until the next
    /// pointer click inside the video rectangle or a full `visible: true -> false` cycle.
    pub fn on_manual_release(&mut self) {
        self.suppressed_until_click_or_cycle = true;
        self.hidden_since_us = None;
        self.visible_since_us = None;
    }

    /// Evaluates one remote `PICR` cursor sample at monotonic timestamp `now_us`.
    #[must_use]
    pub fn on_cursor_sample(
        &mut self,
        visible: bool,
        shape_code: u8,
        can_auto_lock: bool,
        is_auto_locked: bool,
        now_us: u64,
    ) -> AutoLockAction {
        let effectively_visible = visible && shape_code != CURSOR_SHAPE_HIDDEN;

        if effectively_visible {
            self.hidden_since_us = None;
            self.last_visible_shape_code = shape_code;
            // Observing a visible cursor completes the `true` half of a `visible: true -> false`
            // cycle, lifting any prior manual-release suppression for a future hide transition.
            self.suppressed_until_click_or_cycle = false;

            if !is_auto_locked {
                self.visible_since_us = None;
                return AutoLockAction::None;
            }

            let since = match self.visible_since_us {
                Some(prev) if now_us >= prev => prev,
                _ => {
                    self.visible_since_us = Some(now_us);
                    now_us
                }
            };
            if now_us - since >= VISIBLE_UNLOCK_DEBOUNCE_US {
                self.visible_since_us = None;
                return AutoLockAction::ReleaseAutoLock;
            }
            return AutoLockAction::None;
        }

        // Cursor is effectively hidden (`!visible || shape_code == 0`).
        self.visible_since_us = None;

        if is_auto_locked || !can_auto_lock || self.suppressed_until_click_or_cycle {
            self.hidden_since_us = None;
            return AutoLockAction::None;
        }

        // Exclude hide-cursor-while-typing in editors/terminals.
        if self.last_visible_shape_code == CURSOR_SHAPE_IBEAM {
            self.hidden_since_us = None;
            return AutoLockAction::None;
        }
        if let Some(typed_us) = self.last_typing_keydown_us
            && now_us.saturating_sub(typed_us) < TYPING_EXCLUDE_WINDOW_US
        {
            self.hidden_since_us = None;
            return AutoLockAction::None;
        }

        let since = match self.hidden_since_us {
            Some(prev) if now_us >= prev => prev,
            _ => {
                self.hidden_since_us = Some(now_us);
                now_us
            }
        };
        if now_us - since >= HIDDEN_LOCK_DEBOUNCE_US {
            self.hidden_since_us = None;
            return AutoLockAction::EngageAutoLock;
        }
        AutoLockAction::None
    }

    /// Resets all timers, shape history, and suppression flags (e.g. on disconnect or session
    /// reset).
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_chord_matches_ctrl_alt_esc_with_or_without_shift_and_rejects_cmd() {
        assert!(is_release_chord(true, true, false, true));
        assert!(!is_release_chord(true, true, true, true));
        assert!(!is_release_chord(true, false, false, true));
        assert!(!is_release_chord(false, true, false, true));
        assert!(!is_release_chord(true, true, false, false));
        assert!(!is_release_chord(false, false, false, true));
    }

    #[test]
    fn capture_state_transitions_and_tier_exits() {
        let mut state = CaptureState::new();
        assert_eq!(state.tier(), CaptureTier::Uncaptured);
        assert_eq!(state.lock_reason(), None);
        assert!(!state.is_captured());
        assert!(!state.is_pointer_locked());
        assert!(!state.is_auto_pointer_locked());

        // Releasing while already uncaptured is a no-op.
        assert_eq!(state.release_to_uncaptured(), CaptureTransition::NONE);

        // Tier 1 -> Tier 2.
        assert_eq!(
            state.enter_keyboard_capture(),
            CaptureTransition {
                tier_changed: true,
                pointer_locked_changed: false,
                should_release_all: false,
                hud_message: Some(HUD_KEYBOARD_CAPTURED),
            }
        );
        assert_eq!(state.tier(), CaptureTier::KeyboardCaptured);
        assert!(state.is_captured());
        assert!(!state.is_pointer_locked());

        // Re-entering Tier 2 is a no-op.
        assert_eq!(state.enter_keyboard_capture(), CaptureTransition::NONE);

        // Tier 2 -> Tier 3 (auto-lock).
        assert_eq!(
            state.enter_pointer_lock(PointerLockReason::AutoHostHidden),
            CaptureTransition {
                tier_changed: true,
                pointer_locked_changed: true,
                should_release_all: false,
                hud_message: Some(HUD_POINTER_LOCKED),
            }
        );
        assert_eq!(state.tier(), CaptureTier::PointerLocked);
        assert_eq!(state.lock_reason(), Some(PointerLockReason::AutoHostHidden));
        assert!(state.is_pointer_locked());
        assert!(state.is_auto_pointer_locked());

        // Upgrading lock reason while locked emits no duplicate transition.
        assert_eq!(
            state.enter_pointer_lock(PointerLockReason::Manual),
            CaptureTransition::NONE
        );
        assert_eq!(state.lock_reason(), Some(PointerLockReason::Manual));
        assert!(!state.is_auto_pointer_locked());

        // Stepping down from Tier 3 -> Tier 2 releases pointer lock and flushes held keys.
        assert_eq!(
            state.enter_keyboard_capture(),
            CaptureTransition {
                tier_changed: true,
                pointer_locked_changed: true,
                should_release_all: true,
                hud_message: Some(HUD_KEYBOARD_CAPTURED),
            }
        );
        assert_eq!(state.tier(), CaptureTier::KeyboardCaptured);
        assert_eq!(state.lock_reason(), None);

        // Manual release from Tier 2 -> Tier 1.
        assert_eq!(
            state.release_to_uncaptured(),
            CaptureTransition {
                tier_changed: true,
                pointer_locked_changed: false,
                should_release_all: true,
                hud_message: Some(HUD_CAPTURE_RELEASED),
            }
        );
        assert_eq!(state.tier(), CaptureTier::Uncaptured);

        // Manual release from Tier 3 -> Tier 1.
        let _ = state.enter_pointer_lock(PointerLockReason::Manual);
        assert_eq!(
            state.release_to_uncaptured(),
            CaptureTransition {
                tier_changed: true,
                pointer_locked_changed: true,
                should_release_all: true,
                hud_message: Some(HUD_CAPTURE_RELEASED),
            }
        );
        assert_eq!(state.tier(), CaptureTier::Uncaptured);
    }

    #[test]
    fn focus_lost_view_only_and_disconnect_always_reset_to_uncaptured_with_release_all() {
        type CaptureTrigger = (&'static str, fn(&mut CaptureState) -> CaptureTransition);
        let triggers: [CaptureTrigger; 3] = [
            ("FocusLost", CaptureState::on_focus_lost),
            ("ViewOnly/Paused", CaptureState::on_view_only_or_paused),
            ("Disconnect", CaptureState::on_disconnect),
        ];

        for (label, trigger) in triggers {
            // From Uncaptured: still requests ReleaseAll, no tier flip.
            let mut s = CaptureState::new();
            assert_eq!(
                trigger(&mut s),
                CaptureTransition {
                    tier_changed: false,
                    pointer_locked_changed: false,
                    should_release_all: true,
                    hud_message: None,
                },
                "{label} from Uncaptured"
            );
            assert_eq!(s.tier(), CaptureTier::Uncaptured);

            // From KeyboardCaptured: tier flips, pointer_locked does not, ReleaseAll true.
            let _ = s.enter_keyboard_capture();
            assert_eq!(
                trigger(&mut s),
                CaptureTransition {
                    tier_changed: true,
                    pointer_locked_changed: false,
                    should_release_all: true,
                    hud_message: None,
                },
                "{label} from KeyboardCaptured"
            );
            assert_eq!(s.tier(), CaptureTier::Uncaptured);

            // From PointerLocked: tier flips, pointer_locked flips, ReleaseAll true.
            let _ = s.enter_pointer_lock(PointerLockReason::AutoHostHidden);
            assert_eq!(
                trigger(&mut s),
                CaptureTransition {
                    tier_changed: true,
                    pointer_locked_changed: true,
                    should_release_all: true,
                    hud_message: None,
                },
                "{label} from PointerLocked"
            );
            assert_eq!(s.tier(), CaptureTier::Uncaptured);
            assert_eq!(s.lock_reason(), None);
        }
    }

    #[test]
    fn hide_while_typing_never_triggers_auto_lock() {
        let mut det = AutoPointerLockDetector::new();

        // Case 1: Cursor was IBeam in an editor/terminal and then hides for > 100 ms.
        assert_eq!(
            det.on_cursor_sample(true, CURSOR_SHAPE_IBEAM, true, false, 1_000_000),
            AutoLockAction::None
        );
        assert_eq!(det.last_visible_shape_code(), CURSOR_SHAPE_IBEAM);
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_IBEAM, true, false, 1_100_000),
            AutoLockAction::None
        );
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 1_500_000),
            AutoLockAction::None
        );

        // Case 2: Cursor was Arrow, user types, and OS hides cursor within 400 ms.
        assert_eq!(
            det.on_cursor_sample(true, CURSOR_SHAPE_ARROW, true, false, 2_000_000),
            AutoLockAction::None
        );
        det.on_typing_key_down(2_100_000);
        // Hidden at 2.15 s and still hidden at 2.49 s (within 400 ms of typing) -> no lock.
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 2_150_000),
            AutoLockAction::None
        );
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 2_499_999),
            AutoLockAction::None
        );
        // Once past 400 ms after typing, debounce starts fresh (needs full 100 ms hidden).
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 2_500_000),
            AutoLockAction::None
        );
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 2_599_999),
            AutoLockAction::None
        );
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 2_600_000),
            AutoLockAction::EngageAutoLock
        );
    }

    #[test]
    fn game_click_and_120ms_hidden_locks_then_60ms_visible_menu_unlocks() {
        let mut det = AutoPointerLockDetector::new();

        // Game shows Arrow cursor, user clicks in video, game hides cursor.
        assert_eq!(
            det.on_cursor_sample(true, CURSOR_SHAPE_ARROW, true, false, 1_000_000),
            AutoLockAction::None
        );
        det.on_pointer_click_in_video();
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 1_010_000),
            AutoLockAction::None
        );
        // 80 ms later: still under 100 ms debounce.
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 1_090_000),
            AutoLockAction::None
        );
        // 120 ms after hidden start -> EngageAutoLock!
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 1_130_000),
            AutoLockAction::EngageAutoLock
        );

        // Now auto-locked: hidden samples do nothing.
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, true, 1_200_000),
            AutoLockAction::None
        );

        // User opens pause menu (Esc passed to game) -> cursor becomes visible.
        assert_eq!(
            det.on_cursor_sample(true, CURSOR_SHAPE_ARROW, true, true, 2_000_000),
            AutoLockAction::None
        );
        // 40 ms later: under 50 ms visible unlock debounce.
        assert_eq!(
            det.on_cursor_sample(true, CURSOR_SHAPE_ARROW, true, true, 2_040_000),
            AutoLockAction::None
        );
        // 60 ms after becoming visible -> ReleaseAutoLock!
        assert_eq!(
            det.on_cursor_sample(true, CURSOR_SHAPE_ARROW, true, true, 2_060_000),
            AutoLockAction::ReleaseAutoLock
        );
    }

    #[test]
    fn manual_release_suppresses_relock_until_click_or_visible_to_hidden_cycle() {
        let mut det = AutoPointerLockDetector::new();

        // User presses Ctrl+Opt+Esc while game cursor is hidden.
        det.on_manual_release();
        assert!(det.is_suppressed());

        // Continued hidden samples must NOT re-lock.
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 1_000_000),
            AutoLockAction::None
        );
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 1_500_000),
            AutoLockAction::None
        );
        assert!(det.is_suppressed());

        // Path A: Intentional click inside video clears suppression -> 100 ms hidden locks again.
        det.on_pointer_click_in_video();
        assert!(!det.is_suppressed());
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 2_000_000),
            AutoLockAction::None
        );
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 2_100_000),
            AutoLockAction::EngageAutoLock
        );

        // Path B: Manual release again -> visible -> hidden cycle clears suppression.
        det.on_manual_release();
        assert!(det.is_suppressed());
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 3_000_000),
            AutoLockAction::None
        );
        // Host shows cursor (`visible: true`), then hides it again (`visible: false`).
        assert_eq!(
            det.on_cursor_sample(true, CURSOR_SHAPE_ARROW, true, false, 3_200_000),
            AutoLockAction::None
        );
        assert!(!det.is_suppressed());
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 3_300_000),
            AutoLockAction::None
        );
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 3_400_000),
            AutoLockAction::EngageAutoLock
        );
    }

    #[test]
    fn can_auto_lock_false_and_reset_clear_pending_timers() {
        let mut det = AutoPointerLockDetector::new();

        // Hidden while can_auto_lock == false never starts or fires debounce.
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, false, false, 1_000_000),
            AutoLockAction::None
        );
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, false, false, 1_500_000),
            AutoLockAction::None
        );

        // Once can_auto_lock flips true, full 100 ms debounce is required.
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 1_600_000),
            AutoLockAction::None
        );
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 1_699_999),
            AutoLockAction::None
        );

        // Reset wipes timers, suppression, and IBeam history.
        det.on_manual_release();
        det.reset();
        assert!(!det.is_suppressed());
        assert_eq!(det.last_visible_shape_code(), CURSOR_SHAPE_ARROW);
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 2_000_000),
            AutoLockAction::None
        );
        assert_eq!(
            det.on_cursor_sample(false, CURSOR_SHAPE_HIDDEN, true, false, 2_100_000),
            AutoLockAction::EngageAutoLock
        );
    }
}
