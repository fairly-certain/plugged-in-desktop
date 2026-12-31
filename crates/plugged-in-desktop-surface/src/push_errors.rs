//! Bounded, throttled tracking for `bridge.push_frame` presentation failures.

use std::time::{Duration, Instant};

/// Consecutive `bridge.push_frame` errors before escalating to a persistent-failure warning.
pub const PUSH_ERROR_PERSISTENT_THRESHOLD: u64 = 10;
/// Minimum interval between repeated presentation-error UI warnings (prevents 120 Hz spam).
pub const PUSH_ERROR_THROTTLE: Duration = Duration::from_secs(2);

/// Snapshot of `bridge.push_frame` presentation failures for receiver telemetry and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PushErrorSnapshot {
    pub consecutive: u64,
    pub total: u64,
    pub notices_emitted: u64,
}

/// Bounded, throttled tracker for consecutive `bridge.push_frame` failures.
#[derive(Debug, Default)]
pub struct PushErrorTracker {
    consecutive: u64,
    total: u64,
    notices_emitted: u64,
    last_error: Option<String>,
    last_notice_at: Option<Instant>,
    active_notice: Option<String>,
    escalated: bool,
}

impl PushErrorTracker {
    /// Reset consecutive failure state after a successful push, returning any active UI warning
    /// string so the receiver can clear it if still displayed.
    ///
    /// Keeps `last_notice_at` intact so alternating `Err`/`Ok` frames cannot bypass
    /// [`PUSH_ERROR_THROTTLE`]. Zero allocations on the healthy 120 Hz path.
    #[inline]
    pub fn record_success(&mut self) -> Option<String> {
        if self.consecutive == 0 && self.active_notice.is_none() {
            return None;
        }
        self.consecutive = 0;
        self.last_error = None;
        self.escalated = false;
        self.active_notice.take()
    }

    /// Record one `bridge.push_frame` failure at `now`, returning a bounded/throttled UI notice
    /// on the first failure (or once [`PUSH_ERROR_THROTTLE`] has elapsed since the previous
    /// notice) and once on reaching [`PUSH_ERROR_PERSISTENT_THRESHOLD`].
    pub fn record_error(&mut self, error: &str, now: Instant) -> Option<String> {
        self.consecutive = self.consecutive.saturating_add(1);
        self.total = self.total.saturating_add(1);
        self.last_error = Some(error.to_owned());

        let throttle_elapsed = self
            .last_notice_at
            .is_none_or(|at| now.saturating_duration_since(at) >= PUSH_ERROR_THROTTLE);
        let should_emit = if self.consecutive >= PUSH_ERROR_PERSISTENT_THRESHOLD && !self.escalated
        {
            self.escalated = true;
            true
        } else {
            throttle_elapsed
        };

        if !should_emit {
            return None;
        }

        self.last_notice_at = Some(now);
        self.notices_emitted = self.notices_emitted.saturating_add(1);
        let notice = if self.consecutive == 1 {
            format!("Frame presentation error: {error}")
        } else {
            format!(
                "Frame presentation failing ({} consecutive errors, {} total): {error}",
                self.consecutive, self.total
            )
        };
        self.active_notice = Some(notice.clone());
        Some(notice)
    }

    pub fn snapshot(&self) -> PushErrorSnapshot {
        PushErrorSnapshot {
            consecutive: self.consecutive,
            total: self.total,
            notices_emitted: self.notices_emitted,
        }
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.clone()
    }

    pub fn clear_session(&mut self) {
        self.consecutive = 0;
        self.last_error = None;
        self.last_notice_at = None;
        self.active_notice = None;
        self.escalated = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_error_tracker_throttles_escalates_and_resets_on_success() {
        let mut tracker = PushErrorTracker::default();
        let t0 = Instant::now();

        // First error surfaces immediately.
        let first = tracker
            .record_error("vulkan import failed", t0)
            .expect("first error emits a notice");
        assert!(first.contains("Frame presentation error: vulkan import failed"));
        assert_eq!(
            tracker.snapshot(),
            PushErrorSnapshot {
                consecutive: 1,
                total: 1,
                notices_emitted: 1,
            }
        );

        // Errors #2..#9 within the throttle window are suppressed (no 120 Hz spam).
        for step in 2..PUSH_ERROR_PERSISTENT_THRESHOLD {
            let at = t0 + Duration::from_millis(step * 8);
            assert!(
                tracker.record_error("vulkan import failed", at).is_none(),
                "error #{step} inside throttle window must not spam notices"
            );
        }
        assert_eq!(tracker.snapshot().consecutive, 9);
        assert_eq!(tracker.snapshot().total, 9);
        assert_eq!(tracker.snapshot().notices_emitted, 1);

        // Crossing the persistent threshold escalates once.
        let t_escalate = t0 + Duration::from_millis(80);
        let escalated = tracker
            .record_error("vulkan import failed", t_escalate)
            .expect("threshold crossing must escalate");
        assert!(escalated.contains("10 consecutive errors"));
        assert!(escalated.contains("10 total"));
        assert_eq!(tracker.snapshot().notices_emitted, 2);

        // Further errors inside PUSH_ERROR_THROTTLE stay suppressed.
        for step in 1..=5_u64 {
            assert!(
                tracker
                    .record_error(
                        "vulkan import failed",
                        t_escalate + Duration::from_millis(step * 100),
                    )
                    .is_none()
            );
        }
        assert_eq!(tracker.snapshot().consecutive, 15);
        assert_eq!(tracker.snapshot().notices_emitted, 2);

        // Once PUSH_ERROR_THROTTLE elapses, a periodic update surfaces.
        let t_periodic = t_escalate + PUSH_ERROR_THROTTLE;
        let periodic = tracker
            .record_error("gpu device lost", t_periodic)
            .expect("throttled reminder after interval");
        assert!(periodic.contains("16 consecutive errors"));
        assert!(periodic.contains("gpu device lost"));
        assert_eq!(tracker.snapshot().notices_emitted, 3);
        assert_eq!(tracker.last_error().as_deref(), Some("gpu device lost"));

        // A successful push resets consecutive errors and returns the active warning to clear,
        // while keeping `last_notice_at` so rapid Err/Ok oscillation stays throttled.
        let cleared = tracker.record_success();
        assert_eq!(cleared.as_deref(), Some(periodic.as_str()));
        assert_eq!(tracker.record_success(), None);
        assert_eq!(
            tracker.snapshot(),
            PushErrorSnapshot {
                consecutive: 0,
                total: 16,
                notices_emitted: 3,
            }
        );
        assert_eq!(tracker.last_error(), None);

        // An immediate failure inside the session-wide throttle window stays suppressed.
        assert!(
            tracker
                .record_error("surface invalid", t_periodic + Duration::from_millis(16))
                .is_none(),
            "recovery must not reset the 2 s notice throttle"
        );
        assert_eq!(
            tracker.snapshot(),
            PushErrorSnapshot {
                consecutive: 1,
                total: 17,
                notices_emitted: 3,
            }
        );
        assert_eq!(tracker.last_error().as_deref(), Some("surface invalid"));

        // Once PUSH_ERROR_THROTTLE elapses from the prior notice, a fresh failure surfaces.
        tracker.record_success();
        let after_window = tracker
            .record_error("surface invalid", t_periodic + PUSH_ERROR_THROTTLE)
            .expect("first error after throttle window elapses must surface");
        assert!(after_window.contains("Frame presentation error: surface invalid"));
        assert_eq!(
            tracker.snapshot(),
            PushErrorSnapshot {
                consecutive: 1,
                total: 18,
                notices_emitted: 4,
            }
        );
    }

    #[test]
    fn push_error_tracker_throttles_alternating_err_ok_over_two_seconds() {
        let mut tracker = PushErrorTracker::default();
        let t0 = Instant::now();
        let mut emitted = 0_u64;
        let mut cleared_notices = 0_u64;

        // 240 alternating Err/Ok frames across 2 seconds (120 Hz) with distinct error strings.
        for step in 0..240_u64 {
            let now = t0 + Duration::from_micros(step * 2_000_000 / 240);
            if step.is_multiple_of(2) {
                let err_idx = step / 2;
                let err = format!("transient surface error #{err_idx}");
                if tracker.record_error(&err, now).is_some() {
                    emitted += 1;
                }
                assert_eq!(tracker.snapshot().consecutive, 1);
                assert_eq!(tracker.last_error().as_deref(), Some(err.as_str()));
            } else {
                if tracker.record_success().is_some() {
                    cleared_notices += 1;
                }
                assert_eq!(
                    tracker.snapshot().consecutive,
                    0,
                    "Ok must reset consecutive_errors immediately"
                );
                assert_eq!(tracker.last_error(), None);
            }
        }

        assert_eq!(tracker.snapshot().total, 120);
        assert_eq!(tracker.snapshot().consecutive, 0);
        assert_eq!(tracker.snapshot().notices_emitted, emitted);
        assert!(
            (1..=2).contains(&emitted),
            "alternating Err/Ok over 2 s must stay bounded (got {emitted} notices)"
        );
        assert_eq!(
            cleared_notices, emitted,
            "only emitted warnings should queue a UI notice-clear closure on Ok"
        );

        // At exactly 2 s after t0, the throttle window opens and allows one more notice.
        assert!(
            tracker
                .record_error("post-window error", t0 + PUSH_ERROR_THROTTLE)
                .is_some()
        );
        assert_eq!(tracker.snapshot().notices_emitted, emitted + 1);
    }

    #[test]
    fn clear_session_resets_error_and_throttle_state() {
        let mut tracker = PushErrorTracker::default();
        let t0 = Instant::now();
        let notice = tracker
            .record_error("vulkan import failed", t0)
            .expect("first error emits a notice");

        tracker.clear_session();
        assert_eq!(tracker.snapshot().consecutive, 0);
        assert_eq!(tracker.snapshot().total, 1);
        assert_eq!(tracker.last_error(), None);

        // Clearing the session also resets the throttle window and active notice.
        let fresh = tracker
            .record_error("vulkan import failed", t0)
            .expect("post-clear error emits immediately");
        assert_eq!(fresh, notice);
        assert_eq!(tracker.snapshot().notices_emitted, 2);
    }
}
