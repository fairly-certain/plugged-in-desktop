//! One tracker per Rune surface. Never rebind an old surface to a new viewer.
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

const LIMIT: usize = 128;
/// Consecutive `bridge.push_frame` errors before escalating to a persistent-failure warning.
pub(super) const PUSH_ERROR_PERSISTENT_THRESHOLD: u64 = 10;
/// Minimum interval between repeated presentation-error UI warnings (prevents 120 Hz spam).
pub(super) const PUSH_ERROR_THROTTLE: Duration = Duration::from_secs(2);

/// Snapshot of `bridge.push_frame` presentation failures for receiver telemetry and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PushErrorSnapshot {
    pub(crate) consecutive: u64,
    pub(crate) total: u64,
    #[cfg(test)]
    pub(crate) notices_emitted: u64,
}

/// Bounded, throttled tracker for consecutive `bridge.push_frame` failures.
#[derive(Debug, Default)]
pub(super) struct PushErrorTracker {
    consecutive: u64,
    total: u64,
    #[cfg(test)]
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
    pub(super) fn record_success(&mut self) -> Option<String> {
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
    pub(super) fn record_error(&mut self, error: &str, now: Instant) -> Option<String> {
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
        #[cfg(test)]
        {
            self.notices_emitted = self.notices_emitted.saturating_add(1);
        }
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

    pub(super) fn snapshot(&self) -> PushErrorSnapshot {
        PushErrorSnapshot {
            consecutive: self.consecutive,
            total: self.total,
            #[cfg(test)]
            notices_emitted: self.notices_emitted,
        }
    }

    pub(super) fn last_error(&self) -> Option<String> {
        self.last_error.clone()
    }

    pub(super) fn clear_session(&mut self) {
        self.consecutive = 0;
        self.last_error = None;
        self.last_notice_at = None;
        self.active_notice = None;
        self.escalated = false;
    }
}

type NotifyFn = Arc<dyn Fn(u32, u64) + Send + Sync>;

/// Single confirmed GPU frame ready to notify the session handle outside the tracker mutex.
pub(super) struct PresentConfirm {
    notify: NotifyFn,
    frame_id: u32,
    present_ts_us: u64,
}

impl PresentConfirm {
    pub(super) fn deliver(self) {
        (self.notify)(self.frame_id, self.present_ts_us);
    }
}

/// Buffered pre-bind GPU confirmations ready to flush outside the tracker mutex.
pub(super) struct PendingBind {
    notify: NotifyFn,
    queued: Vec<(u32, u64)>,
}

impl PendingBind {
    pub(super) fn deliver(self) {
        for (id, at) in self.queued {
            (self.notify)(id, at);
        }
    }
}

struct Pending {
    id: u32,
    start: Instant,
    accepted: bool,
    early: Option<u64>,
    epoch: u64,
}

/// Session-scoped compositor GPU completion counters, isolated from prior peers and pre-recovery
/// frame submissions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PresentationConfirmation {
    pub(crate) session_completed: u64,
    pub(crate) recovery_epoch: u64,
    pub(crate) recovery_completed: u64,
}

#[derive(Default)]
pub(super) struct Presentations {
    pending: VecDeque<Pending>,
    // A static screen can finish its only draw before spawn returns the session handle.
    awaiting_handle: VecDeque<(u32, u64)>,
    notify: Option<NotifyFn>,
    pub(super) completed: u64,
    session_completed: u64,
    recovery_epoch: u64,
    recovery_completed: u64,
    stopped: bool,
    push_errors: PushErrorTracker,
}

impl Presentations {
    pub(super) fn bind(
        &mut self,
        notify: impl Fn(u32, u64) + Send + Sync + 'static,
    ) -> Option<PendingBind> {
        if self.stopped || self.notify.is_some() {
            return None;
        }
        let notify: NotifyFn = Arc::new(notify);
        self.notify = Some(Arc::clone(&notify));
        if self.awaiting_handle.is_empty() {
            return None;
        }
        Some(PendingBind {
            notify,
            queued: self.awaiting_handle.drain(..).collect(),
        })
    }

    pub(super) fn disconnect(&mut self) {
        self.pending.clear();
        self.awaiting_handle.clear();
        self.push_errors.clear_session();
        self.session_completed = 0;
        self.recovery_epoch = 0;
        self.recovery_completed = 0;
    }

    pub(super) fn begin_recovery(&mut self) {
        self.recovery_epoch = self.recovery_epoch.saturating_add(1);
        self.recovery_completed = 0;
    }

    pub(super) fn confirmation_snapshot(&self) -> PresentationConfirmation {
        PresentationConfirmation {
            session_completed: self.session_completed,
            recovery_epoch: self.recovery_epoch,
            recovery_completed: self.recovery_completed,
        }
    }

    pub(super) fn stop(&mut self) {
        self.stopped = true;
        self.disconnect();
        self.notify = None;
    }

    #[inline]
    pub(super) fn record_push_success(&mut self) -> Option<String> {
        self.push_errors.record_success()
    }

    pub(super) fn record_push_error(&mut self, error: &str, now: Instant) -> Option<String> {
        self.push_errors.record_error(error, now)
    }

    pub(super) fn push_error_snapshot(&self) -> PushErrorSnapshot {
        self.push_errors.snapshot()
    }

    pub(super) fn last_push_error(&self) -> Option<String> {
        self.push_errors.last_error()
    }

    // The bridge serialises pushes. Register before Rune can wake, but delay credit
    // until the push succeeds. Do not hold this lock across the renderer call.
    pub(super) fn begin(&mut self, id: u32, warmup: bool, start: Instant) {
        if self.stopped || warmup || id == 0 {
            return;
        }
        if self.pending.len() == LIMIT {
            self.pending.pop_front();
        }
        self.pending.push_back(Pending {
            id,
            start,
            accepted: false,
            early: None,
            epoch: self.recovery_epoch,
        });
    }

    pub(super) fn finish(&mut self, success: bool) -> Option<PresentConfirm> {
        let last = self.pending.back_mut()?;
        if last.accepted {
            return None;
        }
        if !success {
            self.pending.pop_back();
            None
        } else if let Some(at) = last.early {
            let id = last.id;
            let epoch = last.epoch;
            self.pending.pop_back();
            self.confirm(id, at, epoch)
        } else {
            last.accepted = true;
            None
        }
    }

    pub(super) fn complete(&mut self, id: u32, drawn: Instant, at: u64) -> Option<PresentConfirm> {
        // Scan newest-first so steady-state 120 Hz completion is O(1) even when skipped frames
        // sit at the front of the bounded queue.
        let index = self
            .pending
            .iter()
            .rposition(|p| p.id == id && drawn >= p.start)?;
        if self.pending[index].accepted {
            let epoch = self.pending[index].epoch;
            self.pending.remove(index);
            self.confirm(id, at, epoch)
        } else {
            self.pending[index].early.get_or_insert(at);
            None
        }
    }

    fn confirm(&mut self, id: u32, at: u64, epoch: u64) -> Option<PresentConfirm> {
        self.completed += 1;
        self.session_completed = self.session_completed.saturating_add(1);
        if self.recovery_epoch > 0 && epoch == self.recovery_epoch {
            self.recovery_completed = self.recovery_completed.saturating_add(1);
        }
        if let Some(notify) = &self.notify {
            Some(PresentConfirm {
                notify: Arc::clone(notify),
                frame_id: id,
                present_ts_us: at,
            })
        } else {
            if self.awaiting_handle.len() == LIMIT {
                self.awaiting_handle.pop_front();
            }
            self.awaiting_handle.push_back((id, at));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, mpsc};

    #[test]
    fn stopped_surface_cannot_credit_restarted_ids() {
        let start = Instant::now();
        let retry = start + Duration::from_secs(1);
        let mut old = Presentations::default();
        if let Some(pending) = old.bind(|_, _| panic!("retired viewer got a completion")) {
            pending.deliver();
        }
        old.begin(1, false, start);
        if let Some(confirm) = old.finish(true) {
            confirm.deliver();
        }
        old.stop();

        let mut new = Presentations::default();
        let (tx, rx) = mpsc::channel();
        if let Some(pending) = new.bind(move |id, at| tx.send((id, at)).expect("observer")) {
            pending.deliver();
        }
        new.begin(1, false, retry);
        if let Some(confirm) = new.finish(true) {
            confirm.deliver();
        }
        if let Some(confirm) = old.complete(1, retry, 10) {
            confirm.deliver();
        }
        if let Some(confirm) = new.complete(1, start, 11) {
            confirm.deliver();
        }
        assert_eq!((old.completed, new.completed), (0, 0));
        if let Some(confirm) = new.complete(1, retry, 12) {
            confirm.deliver();
        }
        if let Some(confirm) = new.complete(1, retry, 13) {
            confirm.deliver();
        }
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(1, 12)]);
    }

    #[test]
    fn static_frame_finishes_before_push_returns_and_before_handle_exists() {
        let mut frames = Presentations::default();
        let t = Instant::now();
        frames.begin(7, false, t);
        assert!(frames.complete(7, t, 20).is_none());
        assert!(frames.complete(7, t, 21).is_none());
        assert_eq!(frames.completed, 0);
        assert!(frames.finish(true).is_none());
        let (tx, rx) = mpsc::channel();
        if let Some(pending) = frames.bind(move |id, at| tx.send((id, at)).expect("observer")) {
            pending.deliver();
        }
        if let Some(confirm) = frames.complete(7, t, 22) {
            confirm.deliver();
        }
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(7, 20)]);
        assert_eq!(frames.completed, 1);
    }

    #[test]
    fn warmup_and_failed_push_do_not_consume_retry() {
        let mut frames = Presentations::default();
        let t = Instant::now();
        for (id, warmup, success) in [(0, false, true), (4, true, true), (4, false, false)] {
            frames.begin(id, warmup, t);
            assert!(frames.complete(id, t, 1).is_none());
            assert!(frames.finish(success).is_none());
            assert!(frames.complete(id, t, 2).is_none());
        }
        let retry = t + Duration::from_millis(1);
        frames.begin(4, false, retry);
        assert!(frames.finish(true).is_none());
        assert!(frames.complete(4, t, 3).is_none());
        assert_eq!(frames.completed, 0);
        assert!(frames.complete(4, retry, 4).is_none());
        assert_eq!(frames.completed, 1);
    }

    #[test]
    fn disconnect_discards_pending_draws_but_preserves_the_harness_counter() {
        let t = Instant::now();
        let mut frames = Presentations::default();
        for id in 1..=2 {
            frames.begin(id, false, t);
            assert!(frames.finish(true).is_none());
        }
        assert!(frames.complete(2, t, 1).is_none());
        frames.disconnect();
        assert!(frames.complete(1, t, 2).is_none());
        let retry = t + Duration::from_secs(1);
        frames.begin(1, false, retry);
        assert!(frames.finish(true).is_none());
        assert!(frames.complete(1, t, 3).is_none());
        assert!(frames.complete(1, retry, 4).is_none());
        assert!(frames.complete(1, retry, 5).is_none());
        assert_eq!(frames.completed, 2);
    }

    #[test]
    fn skipped_frames_and_unbound_notifications_stay_bounded() {
        let t = Instant::now();
        let mut frames = Presentations::default();
        for id in 1..=300 {
            frames.begin(id, false, t);
            assert!(frames.finish(true).is_none());
        }
        assert_eq!(frames.pending.len(), LIMIT);
        assert!(frames.complete(1, t, 1).is_none());
        assert_eq!(frames.completed, 0);
        for id in (1..=300).rev() {
            let _ = frames.complete(id, t, 2);
        }
        assert_eq!(frames.completed, LIMIT as u64);
        frames.begin(301, false, t);
        assert!(frames.finish(true).is_none());
        assert!(frames.complete(301, t, 3).is_none());
        assert_eq!(frames.awaiting_handle.len(), LIMIT);
        frames.stop();
        assert!(
            frames
                .bind(|_, _| panic!("stop must discard buffered events"))
                .is_none()
        );
    }

    #[test]
    fn notification_delivery_runs_outside_presentations_lock_and_matches_newest_entry() {
        let tracker = Arc::new(Mutex::new(Presentations::default()));
        let t = Instant::now();
        let seen = Arc::new(Mutex::new(Vec::new()));
        {
            let tracker_ref = Arc::clone(&tracker);
            let seen_ref = Arc::clone(&seen);
            let pending = tracker.lock().expect("lock tracker").bind(move |id, at| {
                // Attempting try_lock proves the Presentations mutex is NOT held during notify.
                assert!(
                    tracker_ref.try_lock().is_ok(),
                    "notify callback must run after releasing Presentations mutex"
                );
                seen_ref.lock().expect("lock seen").push((id, at));
            });
            if let Some(pending) = pending {
                pending.deliver();
            }
        }

        // Duplicate frame_id with newer timestamp resolves newest-first via rposition.
        let t_later = t + Duration::from_millis(8);
        {
            let mut guard = tracker.lock().expect("lock tracker");
            guard.begin(42, false, t);
            assert!(guard.finish(true).is_none());
            guard.begin(42, false, t_later);
            assert!(guard.finish(true).is_none());
        }
        let confirm = tracker
            .lock()
            .expect("lock tracker")
            .complete(42, t_later, 1000)
            .expect("confirmed");
        confirm.deliver();
        assert_eq!(*seen.lock().expect("lock seen"), vec![(42, 1000)]);
    }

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
    fn disconnect_resets_session_completions_and_recovery_ignores_pre_recovery_submissions() {
        let t0 = Instant::now();
        let mut tracker = Presentations::default();

        // Pre-recovery submission #1 completes normally.
        tracker.begin(1, false, t0);
        let _ = tracker.finish(true);
        let _ = tracker.complete(1, t0, 100);
        assert_eq!(
            tracker.confirmation_snapshot(),
            PresentationConfirmation {
                session_completed: 1,
                recovery_epoch: 0,
                recovery_completed: 0,
            }
        );

        // Pre-recovery submission #2 is in flight when recovery starts.
        tracker.begin(2, false, t0);
        let _ = tracker.finish(true);
        tracker.begin_recovery();
        // Completing pre-recovery submission #2 MUST NOT credit `recovery_completed`.
        let _ = tracker.complete(2, t0, 200);
        assert_eq!(
            tracker.confirmation_snapshot(),
            PresentationConfirmation {
                session_completed: 2,
                recovery_epoch: 1,
                recovery_completed: 0,
            }
        );

        // Post-recovery submission #3 completes and credits `recovery_completed`.
        tracker.begin(3, false, t0);
        let _ = tracker.finish(true);
        let _ = tracker.complete(3, t0, 300);
        assert_eq!(
            tracker.confirmation_snapshot(),
            PresentationConfirmation {
                session_completed: 3,
                recovery_epoch: 1,
                recovery_completed: 1,
            }
        );

        // Disconnect resets session-scoped counters so a reused host cannot leak prior peers.
        tracker.disconnect();
        assert_eq!(
            tracker.confirmation_snapshot(),
            PresentationConfirmation {
                session_completed: 0,
                recovery_epoch: 0,
                recovery_completed: 0,
            }
        );
    }
}
