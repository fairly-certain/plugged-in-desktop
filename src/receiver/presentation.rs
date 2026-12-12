//! One tracker per Rune surface. Never rebind an old surface to a new viewer.
use std::collections::VecDeque;
use std::time::Instant;

const LIMIT: usize = 128;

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
    notify: Option<Box<dyn Fn(u32, u64) + Send + Sync>>,
    pub(super) completed: u64,
    stopped: bool,
}

impl Presentations {
    pub(super) fn bind(&mut self, notify: impl Fn(u32, u64) + Send + Sync + 'static) {
        if self.stopped || self.notify.is_some() {
            return;
        }
        for (id, at) in self.awaiting_handle.drain(..) {
            notify(id, at);
        }
        self.notify = Some(Box::new(notify));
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

    pub(super) fn finish(&mut self, success: bool) {
        let Some(last) = self.pending.back_mut() else {
            return;
        };
        if last.accepted {
            return;
        }
        if !success {
            self.pending.pop_back();
        } else if let Some(at) = last.early {
            let id = last.id;
            self.pending.pop_back();
            self.confirm(id, at);
        } else {
            last.accepted = true;
        }
    }

    pub(super) fn complete(&mut self, id: u32, drawn: Instant, at: u64) {
        let Some(index) = self
            .pending
            .iter()
            .position(|p| p.id == id && drawn >= p.start)
        else {
            return;
        };
        if self.pending[index].accepted {
            self.pending.remove(index);
            self.confirm(id, at);
        } else {
            self.pending[index].early.get_or_insert(at);
        }
    }

    fn confirm(&mut self, id: u32, at: u64) {
        self.completed += 1;
        if let Some(notify) = &self.notify {
            notify(id, at);
        } else {
            if self.awaiting_handle.len() == LIMIT {
                self.awaiting_handle.pop_front();
            }
            self.awaiting_handle.push_back((id, at));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn stopped_surface_cannot_credit_restarted_ids() {
        let start = Instant::now();
        let retry = start + Duration::from_secs(1);
        let mut old = Presentations::default();
        old.bind(|_, _| panic!("retired viewer got a completion"));
        old.begin(1, false, start);
        old.finish(true);
        old.stop();

        let mut new = Presentations::default();
        let (tx, rx) = mpsc::channel();
        new.bind(move |id, at| tx.send((id, at)).expect("observer"));
        new.begin(1, false, retry);
        new.finish(true);
        old.complete(1, retry, 10);
        new.complete(1, start, 11);
        assert_eq!((old.completed, new.completed), (0, 0));
        new.complete(1, retry, 12);
        new.complete(1, retry, 13);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(1, 12)]);
    }

    #[test]
    fn static_frame_finishes_before_push_returns_and_before_handle_exists() {
        let mut frames = Presentations::default();
        let t = Instant::now();
        frames.begin(7, false, t);
        frames.complete(7, t, 20);
        frames.complete(7, t, 21);
        assert_eq!(frames.completed, 0);
        frames.finish(true);
        let (tx, rx) = mpsc::channel();
        frames.bind(move |id, at| tx.send((id, at)).expect("observer"));
        frames.complete(7, t, 22);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(7, 20)]);
        assert_eq!(frames.completed, 1);
    }

    #[test]
    fn warmup_and_failed_push_do_not_consume_retry() {
        let mut frames = Presentations::default();
        let t = Instant::now();
        for (id, warmup, success) in [(0, false, true), (4, true, true), (4, false, false)] {
            frames.begin(id, warmup, t);
            frames.complete(id, t, 1);
            frames.finish(success);
            frames.complete(id, t, 2);
        }
        let retry = t + Duration::from_millis(1);
        frames.begin(4, false, retry);
        frames.finish(true);
        frames.complete(4, t, 3);
        assert_eq!(frames.completed, 0);
        frames.complete(4, retry, 4);
        assert_eq!(frames.completed, 1);
    }

    #[test]
    fn disconnect_discards_pending_draws_but_preserves_the_harness_counter() {
        let t = Instant::now();
        let mut frames = Presentations::default();
        for id in 1..=2 {
            frames.begin(id, false, t);
            frames.finish(true);
        }
        frames.complete(2, t, 1);
        frames.disconnect();
        frames.complete(1, t, 2);
        let retry = t + Duration::from_secs(1);
        frames.begin(1, false, retry);
        frames.finish(true);
        frames.complete(1, t, 3);
        frames.complete(1, retry, 4);
        frames.complete(1, retry, 5);
        assert_eq!(frames.completed, 2);
    }

    #[test]
    fn skipped_frames_and_unbound_notifications_stay_bounded() {
        let t = Instant::now();
        let mut frames = Presentations::default();
        for id in 1..=300 {
            frames.begin(id, false, t);
            frames.finish(true);
        }
        assert_eq!(frames.pending.len(), LIMIT);
        frames.complete(1, t, 1);
        assert_eq!(frames.completed, 0);
        for id in (1..=300).rev() {
            frames.complete(id, t, 2);
        }
        assert_eq!(frames.completed, LIMIT as u64);
        frames.begin(301, false, t);
        frames.finish(true);
        frames.complete(301, t, 3);
        assert_eq!(frames.awaiting_handle.len(), LIMIT);
        frames.stop();
        frames.bind(|_, _| panic!("stop must discard buffered events"));
    }
}
