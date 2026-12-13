//! One tracker per Rune surface. Never rebind an old surface to a new viewer.
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

const LIMIT: usize = 128;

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
}

#[derive(Default)]
pub(super) struct Presentations {
    pending: VecDeque<Pending>,
    // A static screen can finish its only draw before spawn returns the session handle.
    awaiting_handle: VecDeque<(u32, u64)>,
    notify: Option<NotifyFn>,
    pub(super) completed: u64,
    stopped: bool,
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
    }

    pub(super) fn stop(&mut self) {
        self.stopped = true;
        self.disconnect();
        self.notify = None;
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
            self.pending.pop_back();
            self.confirm(id, at)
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
            self.pending.remove(index);
            self.confirm(id, at)
        } else {
            self.pending[index].early.get_or_insert(at);
            None
        }
    }

    fn confirm(&mut self, id: u32, at: u64) -> Option<PresentConfirm> {
        self.completed += 1;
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
    use std::time::Duration;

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
}
