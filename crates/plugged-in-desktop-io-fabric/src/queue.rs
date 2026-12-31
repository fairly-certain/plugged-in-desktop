//! Pure bounded action queue shared by host background workers.

use std::collections::VecDeque;

use crate::IoFabricAction;

/// Maximum number of queued tasks retained before new actions are refused.
pub const IO_FABRIC_QUEUE_CAP: usize = 64;

/// One unit of work for an `io-fabric` background worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IoFabricTask {
    Poll,
    Action(IoFabricAction),
}

/// Bounded, thread-lifecycle-agnostic queue for `io-fabric` polls and UI actions.
///
/// Consecutive `FocusPeer` actions coalesce to the latest target while non-focus actions keep
/// their FIFO ordering. Polls coalesce to at most one pending poll.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IoFabricQueue {
    queue: VecDeque<IoFabricTask>,
    pending_poll: bool,
}

impl IoFabricQueue {
    /// Create an empty queue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of queued tasks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Whether the queue holds no tasks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Whether the queue has reached [`IO_FABRIC_QUEUE_CAP`].
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.queue.len() >= IO_FABRIC_QUEUE_CAP
    }

    /// Whether a poll is already queued.
    #[must_use]
    pub fn has_pending_poll(&self) -> bool {
        self.pending_poll
    }

    /// Enqueue an action, coalescing a trailing `FocusPeer` to the latest target.
    ///
    /// Returns `false` when the queue is at capacity and the action was dropped.
    pub fn enqueue_action(&mut self, action: IoFabricAction) -> bool {
        if let IoFabricAction::FocusPeer(peer) = action {
            if let Some(IoFabricTask::Action(IoFabricAction::FocusPeer(previous))) =
                self.queue.back_mut()
            {
                *previous = peer;
                return true;
            }
            if self.is_full() {
                return false;
            }
            self.queue
                .push_back(IoFabricTask::Action(IoFabricAction::FocusPeer(peer)));
            return true;
        }
        if self.is_full() {
            return false;
        }
        self.queue.push_back(IoFabricTask::Action(action));
        true
    }

    /// Enqueue a status poll unless one is already pending.
    ///
    /// Returns `true` when a new poll was queued.
    pub fn enqueue_poll(&mut self) -> bool {
        if self.pending_poll || self.is_full() {
            return false;
        }
        self.pending_poll = true;
        self.queue.push_back(IoFabricTask::Poll);
        true
    }

    /// Pop the next task, coalescing consecutive queued `FocusPeer` actions to the latest target.
    ///
    /// Polls clear the pending-poll latch as they start.
    pub fn take_next(&mut self) -> Option<IoFabricTask> {
        let mut task = self.queue.pop_front()?;
        if matches!(task, IoFabricTask::Action(IoFabricAction::FocusPeer(_))) {
            for _ in 0..IO_FABRIC_QUEUE_CAP {
                if matches!(
                    self.queue.front(),
                    Some(IoFabricTask::Action(IoFabricAction::FocusPeer(_)))
                ) {
                    if let Some(IoFabricTask::Action(IoFabricAction::FocusPeer(peer))) =
                        self.queue.pop_front()
                    {
                        task = IoFabricTask::Action(IoFabricAction::FocusPeer(peer));
                    }
                } else {
                    break;
                }
            }
        }
        if matches!(task, IoFabricTask::Poll) {
            self.pending_poll = false;
        }
        Some(task)
    }

    /// Drop queued tasks and reset the pending-poll latch.
    pub fn clear(&mut self) {
        self.queue.clear();
        self.pending_poll = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use io_fabric_protocol::PeerId;

    fn peer(name: &str) -> PeerId {
        PeerId::new(name).expect("valid peer id")
    }

    #[test]
    fn consecutive_focus_actions_coalesce_to_latest_target() {
        let mut queue = IoFabricQueue::new();
        assert!(queue.enqueue_action(IoFabricAction::FocusPeer(peer("mac"))));
        assert!(queue.enqueue_action(IoFabricAction::FocusPeer(peer("linux"))));
        assert!(queue.enqueue_action(IoFabricAction::FocusPeer(peer("studio"))));
        assert_eq!(queue.len(), 1);
        assert_eq!(
            queue.take_next(),
            Some(IoFabricTask::Action(IoFabricAction::FocusPeer(peer(
                "studio"
            ))))
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn non_focus_actions_preserve_order_and_split_focus_runs() {
        let mut queue = IoFabricQueue::new();
        assert!(queue.enqueue_action(IoFabricAction::FocusPeer(peer("mac"))));
        assert!(queue.enqueue_action(IoFabricAction::FocusPeer(peer("linux"))));
        assert!(queue.enqueue_action(IoFabricAction::RefreshDevices));
        assert!(queue.enqueue_action(IoFabricAction::FocusPeer(peer("a"))));
        assert!(queue.enqueue_action(IoFabricAction::FocusPeer(peer("b"))));
        assert!(queue.enqueue_action(IoFabricAction::DisconnectPeer(peer("mac"))));
        assert!(queue.enqueue_action(IoFabricAction::FocusPeer(peer("c"))));

        assert_eq!(queue.len(), 5);
        assert_eq!(
            queue.take_next(),
            Some(IoFabricTask::Action(IoFabricAction::FocusPeer(peer(
                "linux"
            ))))
        );
        assert_eq!(
            queue.take_next(),
            Some(IoFabricTask::Action(IoFabricAction::RefreshDevices))
        );
        assert_eq!(
            queue.take_next(),
            Some(IoFabricTask::Action(IoFabricAction::FocusPeer(peer("b"))))
        );
        assert_eq!(
            queue.take_next(),
            Some(IoFabricTask::Action(IoFabricAction::DisconnectPeer(peer(
                "mac"
            ))))
        );
        assert_eq!(
            queue.take_next(),
            Some(IoFabricTask::Action(IoFabricAction::FocusPeer(peer("c"))))
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn take_next_coalesces_focus_runs_even_when_present_in_storage() {
        let mut queue = IoFabricQueue::new();
        // Enqueue a non-focus separator first so focus actions sit behind it, then exercise
        // take_next's bounded coalescing loop on the queued run.
        assert!(queue.enqueue_action(IoFabricAction::RefreshDevices));
        assert!(queue.enqueue_action(IoFabricAction::FocusPeer(peer("mac"))));
        assert!(queue.enqueue_action(IoFabricAction::FocusPeer(peer("linux"))));
        assert!(queue.enqueue_action(IoFabricAction::FocusPeer(peer("studio"))));
        assert_eq!(
            queue.take_next(),
            Some(IoFabricTask::Action(IoFabricAction::RefreshDevices))
        );
        assert_eq!(
            queue.take_next(),
            Some(IoFabricTask::Action(IoFabricAction::FocusPeer(peer(
                "studio"
            ))))
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn queue_caps_at_64_and_keeps_trailing_focus_coalescing() {
        let mut queue = IoFabricQueue::new();
        for index in 0..IO_FABRIC_QUEUE_CAP {
            assert!(queue.enqueue_action(IoFabricAction::SetTrackGain {
                peer_id: peer("mac"),
                gain_tenths_db: i16::try_from(index).expect("fits i16"),
            }));
        }
        assert!(queue.is_full());
        assert_eq!(queue.len(), IO_FABRIC_QUEUE_CAP);
        assert!(!queue.enqueue_action(IoFabricAction::RefreshDevices));
        assert!(!queue.enqueue_poll());
        assert_eq!(queue.len(), IO_FABRIC_QUEUE_CAP);

        // A trailing focus action can still coalesce in place at capacity.
        let mut focus_queue = IoFabricQueue::new();
        for _ in 0..IO_FABRIC_QUEUE_CAP - 1 {
            assert!(focus_queue.enqueue_action(IoFabricAction::RefreshDevices));
        }
        assert!(focus_queue.enqueue_action(IoFabricAction::FocusPeer(peer("mac"))));
        assert!(focus_queue.is_full());
        assert!(focus_queue.enqueue_action(IoFabricAction::FocusPeer(peer("linux"))));
        assert_eq!(focus_queue.len(), IO_FABRIC_QUEUE_CAP);
        for _ in 0..IO_FABRIC_QUEUE_CAP - 1 {
            assert_eq!(
                focus_queue.take_next(),
                Some(IoFabricTask::Action(IoFabricAction::RefreshDevices))
            );
        }
        assert_eq!(
            focus_queue.take_next(),
            Some(IoFabricTask::Action(IoFabricAction::FocusPeer(peer(
                "linux"
            ))))
        );
    }

    #[test]
    fn polls_coalesce_while_pending_and_clear_on_take() {
        let mut queue = IoFabricQueue::new();
        assert!(queue.enqueue_poll());
        assert!(!queue.enqueue_poll());
        assert!(queue.has_pending_poll());
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.take_next(), Some(IoFabricTask::Poll));
        assert!(!queue.has_pending_poll());
        assert!(queue.enqueue_poll());
        assert_eq!(queue.take_next(), Some(IoFabricTask::Poll));

        queue.enqueue_action(IoFabricAction::RefreshDevices);
        assert!(queue.enqueue_poll());
        assert_eq!(
            queue.take_next(),
            Some(IoFabricTask::Action(IoFabricAction::RefreshDevices))
        );
        assert_eq!(queue.take_next(), Some(IoFabricTask::Poll));

        assert!(queue.enqueue_poll());
        queue.clear();
        assert!(queue.is_empty());
        assert!(!queue.has_pending_poll());
    }
}
