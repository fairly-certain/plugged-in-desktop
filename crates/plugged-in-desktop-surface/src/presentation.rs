//! Pure bounded frame-presentation ledger shared by desktop screen viewers.
//!
//! Tracks in-flight frame submissions, matches compositor draw completions newest-first, fences
//! recovery epochs, and exposes session-scoped confirmation counters without any Rune or UI
//! dependencies.

use std::collections::VecDeque;
use std::time::Instant;

/// Maximum number of in-flight presentation entries retained before evicting the oldest.
pub const MAX_PENDING_PRESENTATIONS: usize = 128;

/// A confirmed presentation returned once both the frame push and compositor draw have succeeded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletedPresentation {
    /// Frame identifier from the protocol.
    pub id: u32,
    /// Media/monotonic timestamp in microseconds at which the frame was presented.
    pub at_us: u64,
    /// Recovery epoch the submission belonged to.
    pub epoch: u64,
    /// Submit-to-GPU-completion duration in microseconds.
    pub present_us: u64,
    /// Monotonic submission sequence number.
    pub seq: u64,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    id: u32,
    seq: u64,
    start: Instant,
    start_us: u64,
    epoch: u64,
    accepted: bool,
    early: Option<CompletedPresentation>,
}

/// Session-scoped compositor GPU completion counters and validated submit-to-completion timing,
/// isolated from prior peers and pre-recovery frame submissions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PresentationConfirmation {
    pub session_completed: u64,
    pub recovery_epoch: u64,
    pub recovery_completed: u64,
    /// Submit-to-GPU-completion duration (µs) of the last validated current-epoch frame (`0` unset).
    pub last_present_us: u64,
}

/// Pure pending-frame, epoch-fencing and confirmation-counter state machine.
#[derive(Debug, Default)]
pub struct PresentationLedger {
    pending: VecDeque<Pending>,
    next_seq: u64,
    completed: u64,
    session_completed: u64,
    recovery_epoch: u64,
    recovery_completed: u64,
    last_present_us: u64,
    last_present_seq: u64,
}

impl PresentationLedger {
    /// Register a submitted frame before waking the renderer. Warm-up and id-zero filtering is
    /// the caller's responsibility. Oldest entries are evicted at [`MAX_PENDING_PRESENTATIONS`].
    pub fn begin(&mut self, id: u32, start: Instant, start_us: u64, epoch: u64) {
        if id == 0 {
            return;
        }
        if self.pending.len() >= MAX_PENDING_PRESENTATIONS {
            self.pending.pop_front();
        }
        self.next_seq = self.next_seq.saturating_add(1);
        self.pending.push_back(Pending {
            id,
            seq: self.next_seq,
            start,
            start_us,
            epoch,
            accepted: false,
            early: None,
        });
    }

    /// Mark the newest pending submission with `id` as having completed its push. Returns a
    /// confirmation only if an early compositor draw was already buffered.
    pub fn accepted(&mut self, id: u32) -> Option<CompletedPresentation> {
        let index = self.pending.iter().rposition(|p| p.id == id)?;
        let pending = self.pending.get_mut(index)?;
        if pending.accepted {
            return None;
        }
        pending.accepted = true;
        let early = pending.early?;
        self.pending.remove(index);
        Some(self.confirm(early))
    }

    /// Match a compositor draw completion to the newest pending submission with `id` whose
    /// submission started at or before `drawn`, anchoring the presentation timestamp to
    /// `start_us`.
    pub fn complete(
        &mut self,
        id: u32,
        drawn: Instant,
        completed: Instant,
    ) -> Option<CompletedPresentation> {
        self.complete_inner(id, drawn, completed, None)
    }

    /// Match a compositor draw completion like [`Self::complete`] but use an explicitly supplied
    /// presentation timestamp (`at_us`) instead of deriving one from `start_us`.
    pub fn complete_with_at_us(
        &mut self,
        id: u32,
        drawn: Instant,
        completed: Instant,
        at_us: u64,
    ) -> Option<CompletedPresentation> {
        self.complete_inner(id, drawn, completed, Some(at_us))
    }

    fn complete_inner(
        &mut self,
        id: u32,
        drawn: Instant,
        completed: Instant,
        explicit_at_us: Option<u64>,
    ) -> Option<CompletedPresentation> {
        if completed < drawn {
            return None;
        }
        // Scan newest-first so steady-state 120 Hz completion is O(1) even when skipped frames
        // sit at the front of the bounded queue.
        let index = self
            .pending
            .iter()
            .rposition(|p| p.id == id && drawn >= p.start)?;
        let pending = self.pending.get(index)?;
        let present_us = u64::try_from(completed.saturating_duration_since(drawn).as_micros())
            .unwrap_or(u64::MAX);
        let at_us = match explicit_at_us {
            Some(at_us) => at_us,
            None => {
                let delta = u64::try_from(
                    completed
                        .saturating_duration_since(pending.start)
                        .as_micros(),
                )
                .ok()?;
                pending.start_us.checked_add(delta)?
            }
        };
        let presented = CompletedPresentation {
            id,
            at_us,
            epoch: pending.epoch,
            present_us,
            seq: pending.seq,
        };
        if !pending.accepted {
            let pending = self.pending.get_mut(index)?;
            pending.early.get_or_insert(presented);
            return None;
        }
        self.pending.remove(index);
        Some(self.confirm(presented))
    }

    /// Drop every pending entry matching `id` after a failed push or render.
    pub fn failed(&mut self, id: u32) {
        self.pending.retain(|pending| pending.id != id);
    }

    /// Drop only the newest unaccepted pending entry matching `id` after a failed push retry,
    /// preserving any earlier accepted submission with the same `id`.
    pub fn failed_unaccepted(&mut self, id: u32) -> bool {
        if let Some(index) = self
            .pending
            .iter()
            .rposition(|pending| pending.id == id && !pending.accepted)
        {
            self.pending.remove(index);
            true
        } else {
            false
        }
    }

    /// Discard all pending entries without touching session counters or the recovery epoch.
    pub fn clear(&mut self) {
        self.pending.clear();
    }

    /// Reset pending entries and all session-scoped confirmation state, keeping the lifetime
    /// completed counter and sequence monotonic.
    pub fn reset_session(&mut self) {
        self.pending.clear();
        self.session_completed = 0;
        self.recovery_epoch = 0;
        self.recovery_completed = 0;
        self.last_present_us = 0;
        self.last_present_seq = 0;
    }

    /// Advance the recovery epoch and clear stale recovery timing/counters.
    pub fn begin_recovery(&mut self) {
        self.recovery_epoch = self.recovery_epoch.saturating_add(1);
        self.recovery_completed = 0;
        self.last_present_us = 0;
        self.last_present_seq = 0;
    }

    /// Current recovery epoch.
    pub fn recovery_epoch(&self) -> u64 {
        self.recovery_epoch
    }

    /// Last assigned submission sequence number.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Lifetime number of confirmed presentations.
    pub fn completed(&self) -> u64 {
        self.completed
    }

    /// Snapshot of session-scoped confirmation counters and validated timing.
    pub fn confirmation_snapshot(&self) -> PresentationConfirmation {
        PresentationConfirmation {
            session_completed: self.session_completed,
            recovery_epoch: self.recovery_epoch,
            recovery_completed: self.recovery_completed,
            last_present_us: self.last_present_us,
        }
    }

    /// Number of pending frame submissions currently tracked.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    fn confirm(&mut self, presented: CompletedPresentation) -> CompletedPresentation {
        self.completed = self.completed.saturating_add(1);
        self.session_completed = self.session_completed.saturating_add(1);
        let valid_epoch = presented.epoch == self.recovery_epoch;
        if self.recovery_epoch > 0 && valid_epoch {
            self.recovery_completed = self.recovery_completed.saturating_add(1);
        }
        if valid_epoch && presented.seq > self.last_present_seq {
            self.last_present_seq = presented.seq;
            self.last_present_us = presented.present_us;
        }
        presented
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn newest_first_match_requires_drawn_at_or_after_start() {
        let old = Instant::now();
        let retry = old + Duration::from_secs(1);
        let mut ledger = PresentationLedger::default();

        ledger.begin(0, retry, 100, 0);
        assert_eq!(ledger.pending_len(), 0);
        assert_eq!(ledger.next_seq(), 0);

        ledger.begin(7, retry, 100, 0);
        assert_eq!(ledger.next_seq(), 1);
        assert_eq!(ledger.accepted(7), None);
        assert_eq!(ledger.complete(7, old, retry), None);
        assert_eq!(ledger.complete(7, retry, old), None);
        assert_eq!(ledger.complete(8, retry, retry), None);
        assert_eq!(ledger.completed(), 0);
        assert_eq!(
            ledger.complete(7, retry, retry),
            Some(CompletedPresentation {
                id: 7,
                at_us: 100,
                epoch: 0,
                present_us: 0,
                seq: 1,
            })
        );
        assert_eq!(ledger.complete(7, retry, retry), None);
        assert_eq!(ledger.completed(), 1);

        // Duplicate frame_id resolves newest-first for a draw after both starts, and falls back
        // to the older submission when the draw predates the newer start.
        let later = old + Duration::from_millis(5);
        ledger.begin(42, old, 1_000, 0);
        assert_eq!(ledger.accepted(42), None);
        ledger.begin(42, later, 2_000, 0);
        assert_eq!(ledger.accepted(42), None);
        assert_eq!(
            ledger.complete(42, later, later + Duration::from_millis(3)),
            Some(CompletedPresentation {
                id: 42,
                at_us: 5_000,
                epoch: 0,
                present_us: 3_000,
                seq: 3,
            })
        );
        assert_eq!(
            ledger.complete(42, old, old + Duration::from_millis(1)),
            Some(CompletedPresentation {
                id: 42,
                at_us: 2_000,
                epoch: 0,
                present_us: 1_000,
                seq: 2,
            })
        );
        assert_eq!(ledger.completed(), 3);
    }

    #[test]
    fn computed_at_us_anchors_to_start_us_and_rejects_overflow() {
        let t = Instant::now();
        let mut ledger = PresentationLedger::default();
        ledger.begin(1, t, 1_000_000, 0);
        assert_eq!(ledger.accepted(1), None);
        assert_eq!(
            ledger.complete(
                1,
                t + Duration::from_millis(2),
                t + Duration::from_millis(6)
            ),
            Some(CompletedPresentation {
                id: 1,
                at_us: 1_006_000,
                epoch: 0,
                present_us: 4_000,
                seq: 1,
            })
        );

        ledger.begin(2, t, u64::MAX, 0);
        assert_eq!(ledger.accepted(2), None);
        assert_eq!(ledger.complete(2, t, t + Duration::from_millis(1)), None);
        assert_eq!(ledger.completed(), 1);
    }

    #[test]
    fn bounded_pending_evicts_oldest_at_128() {
        let t = Instant::now();
        let mut ledger = PresentationLedger::default();
        for id in 1..=300 {
            ledger.begin(id, t, 100, 0);
            assert_eq!(ledger.accepted(id), None);
        }
        assert_eq!(ledger.pending_len(), MAX_PENDING_PRESENTATIONS);
        assert_eq!(ledger.next_seq(), 300);

        // Entries 1..=172 were evicted; 173..=300 remain.
        assert_eq!(ledger.complete(1, t, t), None);
        assert_eq!(ledger.complete(172, t, t), None);
        assert_eq!(
            ledger.complete(173, t, t),
            Some(CompletedPresentation {
                id: 173,
                at_us: 100,
                epoch: 0,
                present_us: 0,
                seq: 173,
            })
        );
        assert_eq!(
            ledger.complete(300, t, t),
            Some(CompletedPresentation {
                id: 300,
                at_us: 100,
                epoch: 0,
                present_us: 0,
                seq: 300,
            })
        );
        assert_eq!(ledger.pending_len(), MAX_PENDING_PRESENTATIONS - 2);
    }

    #[test]
    fn failed_removes_pending_matches_and_prevents_completion() {
        let t = Instant::now();
        let mut ledger = PresentationLedger::default();

        ledger.begin(5, t, 10, 0);
        assert_eq!(ledger.accepted(5), None);
        ledger.failed(5);
        assert_eq!(ledger.pending_len(), 0);
        assert_eq!(ledger.complete(5, t, t), None);

        // Early draw followed by failed push is discarded without counting.
        ledger.begin(6, t, 20, 0);
        assert_eq!(ledger.complete(6, t, t), None);
        ledger.failed(6);
        assert_eq!(ledger.accepted(6), None);
        assert_eq!(ledger.completed(), 0);
        ledger.failed(99);
        assert_eq!(ledger.pending_len(), 0);
    }

    #[test]
    fn epoch_mismatch_rejected_for_recovery_counters_and_last_present() {
        let t0 = Instant::now();
        let mut ledger = PresentationLedger::default();

        ledger.begin(1, t0, 10, 0);
        assert_eq!(ledger.accepted(1), None);
        assert!(
            ledger
                .complete(1, t0, t0 + Duration::from_millis(3))
                .is_some()
        );
        assert_eq!(
            ledger.confirmation_snapshot(),
            PresentationConfirmation {
                session_completed: 1,
                recovery_epoch: 0,
                recovery_completed: 0,
                last_present_us: 3_000,
            }
        );

        // In-flight pre-recovery frame completes after the epoch bump: session count still
        // increments, but recovery metrics and last_present_us stay fenced off.
        ledger.begin(2, t0, 20, 0);
        assert_eq!(ledger.accepted(2), None);
        ledger.begin_recovery();
        assert_eq!(ledger.recovery_epoch(), 1);
        assert_eq!(ledger.confirmation_snapshot().last_present_us, 0);
        assert!(
            ledger
                .complete(2, t0, t0 + Duration::from_millis(25))
                .is_some()
        );
        assert_eq!(
            ledger.confirmation_snapshot(),
            PresentationConfirmation {
                session_completed: 2,
                recovery_epoch: 1,
                recovery_completed: 0,
                last_present_us: 0,
            }
        );

        // Current-epoch frame credits recovery completion and timing.
        ledger.begin(3, t0, 30, 1);
        assert_eq!(ledger.accepted(3), None);
        assert!(
            ledger
                .complete(3, t0, t0 + Duration::from_millis(2))
                .is_some()
        );
        assert_eq!(
            ledger.confirmation_snapshot(),
            PresentationConfirmation {
                session_completed: 3,
                recovery_epoch: 1,
                recovery_completed: 1,
                last_present_us: 2_000,
            }
        );

        // Explicit stale-epoch submission does not overwrite newer valid telemetry.
        ledger.begin(4, t0, 40, 0);
        assert_eq!(ledger.accepted(4), None);
        assert!(
            ledger
                .complete(4, t0, t0 + Duration::from_millis(9))
                .is_some()
        );
        assert_eq!(
            ledger.confirmation_snapshot(),
            PresentationConfirmation {
                session_completed: 4,
                recovery_epoch: 1,
                recovery_completed: 1,
                last_present_us: 2_000,
            }
        );

        // Reversed callback order must not regress last_present_us.
        ledger.begin(5, t0, 50, 1);
        assert_eq!(ledger.accepted(5), None);
        ledger.begin(6, t0 + Duration::from_millis(1), 60, 1);
        assert_eq!(ledger.accepted(6), None);
        assert!(
            ledger
                .complete(
                    6,
                    t0 + Duration::from_millis(1),
                    t0 + Duration::from_millis(3)
                )
                .is_some()
        );
        assert_eq!(ledger.confirmation_snapshot().last_present_us, 2_000);
        assert!(
            ledger
                .complete(5, t0, t0 + Duration::from_millis(19))
                .is_some()
        );
        assert_eq!(ledger.confirmation_snapshot().last_present_us, 2_000);

        // Another recovery bump resets recovery counters and timing.
        ledger.begin_recovery();
        assert_eq!(
            ledger.confirmation_snapshot(),
            PresentationConfirmation {
                session_completed: 6,
                recovery_epoch: 2,
                recovery_completed: 0,
                last_present_us: 0,
            }
        );
    }

    #[test]
    fn confirmation_snapshot_counts_early_completion_and_session_reset() {
        let t = Instant::now();
        let mut ledger = PresentationLedger::default();
        assert_eq!(
            ledger.confirmation_snapshot(),
            PresentationConfirmation::default()
        );

        // Early completion keeps its first timestamp until push acceptance.
        ledger.begin(4, t, 50, 0);
        assert_eq!(ledger.complete(4, t, t + Duration::from_millis(6)), None);
        assert_eq!(ledger.complete(4, t, t + Duration::from_millis(20)), None);
        assert_eq!(ledger.completed(), 0);
        assert_eq!(
            ledger.accepted(4),
            Some(CompletedPresentation {
                id: 4,
                at_us: 6_050,
                epoch: 0,
                present_us: 6_000,
                seq: 1,
            })
        );
        assert_eq!(ledger.completed(), 1);
        assert_eq!(
            ledger.confirmation_snapshot(),
            PresentationConfirmation {
                session_completed: 1,
                recovery_epoch: 0,
                recovery_completed: 0,
                last_present_us: 6_000,
            }
        );

        // clear() drops pending entries but preserves confirmation state.
        ledger.begin(8, t, 80, 0);
        assert_eq!(ledger.pending_len(), 1);
        ledger.clear();
        assert_eq!(ledger.pending_len(), 0);
        assert_eq!(ledger.complete(8, t, t), None);
        assert_eq!(ledger.confirmation_snapshot().session_completed, 1);
        assert_eq!(ledger.confirmation_snapshot().last_present_us, 6_000);

        // Session reset clears session counters and epoch, preserving lifetime completed count
        // and monotonic sequence.
        ledger.begin_recovery();
        ledger.reset_session();
        assert_eq!(ledger.pending_len(), 0);
        assert_eq!(ledger.completed(), 1);
        assert_eq!(ledger.next_seq(), 2);
        assert_eq!(
            ledger.confirmation_snapshot(),
            PresentationConfirmation::default()
        );
    }

    #[test]
    fn failed_unaccepted_preserves_earlier_accepted_submission_with_same_id() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(5);
        let mut ledger = PresentationLedger::default();

        // First submission is accepted and awaiting compositor completion.
        ledger.begin(9, t0, 100, 0);
        assert_eq!(ledger.accepted(9), None);

        // A retry with the same frame id fails before acceptance.
        ledger.begin(9, t1, 200, 0);
        assert!(ledger.failed_unaccepted(9));
        assert!(!ledger.failed_unaccepted(9));
        assert_eq!(ledger.pending_len(), 1);

        // The original accepted submission still completes cleanly.
        assert_eq!(
            ledger.complete(9, t0, t0 + Duration::from_millis(4)),
            Some(CompletedPresentation {
                id: 9,
                at_us: 4_100,
                epoch: 0,
                present_us: 4_000,
                seq: 1,
            })
        );
        assert_eq!(ledger.pending_len(), 0);
        assert_eq!(ledger.completed(), 1);
    }
}
