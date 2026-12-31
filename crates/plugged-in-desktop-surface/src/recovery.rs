//! Bounded self-healing policy for the `plugged-in-wgpu` fallback renderer and the Linux
//! DMA-BUF zero-copy path (finding `F-17`, invariant `A07`).
//!
//! Everything here takes an explicit monotonic [`Instant`] or an injected clock, so the policy is
//! deterministic under test and holds no process-wide latch:
//!
//! - [`WgpuRecoveryState`]: a failed renderer init cools down for
//!   [`WGPU_INIT_RETRY_COOLDOWN`], measured from the moment the failure was observed, and is then
//!   retried. Every attempt to replace a dead renderer (device loss, terminal GPU timeout,
//!   retirement) is charged against [`WGPU_RECREATE_BUDGET`] per [`WGPU_RECREATE_WINDOW`],
//!   whether or not the attempt succeeds.
//! - `RendererSlot`: init runs on one helper thread and the caller waits at most
//!   [`WGPU_INIT_TIMEOUT`] for it. A stalled init is never duplicated.
//! - `DmabufRejectTracker`: asynchronous Vulkan import rejections are scoped to the current
//!   surface/compositor scope and expire after [`DMABUF_REJECT_TTL`].

use std::collections::VecDeque;
use std::fmt;
#[cfg(any(target_os = "linux", test))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// Wait after a failed `HeadlessVideoRenderer` init before the next init attempt.
pub const WGPU_INIT_RETRY_COOLDOWN: Duration = Duration::from_secs(2);
/// Longest one call waits for a `HeadlessVideoRenderer` init running on the helper thread. The
/// caller holds the bridge lock for at most this long.
pub const WGPU_INIT_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum renderer replacement attempts after device loss inside one [`WGPU_RECREATE_WINDOW`].
/// Failed attempts count.
pub const WGPU_RECREATE_BUDGET: usize = 2;
/// Sliding window for [`WGPU_RECREATE_BUDGET`].
pub const WGPU_RECREATE_WINDOW: Duration = Duration::from_secs(10);
/// Lifetime of one asynchronous DMA-BUF `(fourcc, modifier)` rejection.
pub const DMABUF_REJECT_TTL: Duration = Duration::from_secs(60);

/// Why the fallback renderer is unavailable right now. Every variant is recoverable: the caller
/// may retry after [`Self::retry_after`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WgpuRecoveryError {
    /// This init attempt failed. The next attempt is allowed after the cooldown.
    InitFailed { error: String },
    /// An earlier init attempt failed and its cooldown has not expired. No init was attempted.
    CoolingDown {
        retry_after: Duration,
        last_error: String,
    },
    /// [`WGPU_RECREATE_BUDGET`] replacement attempts were already made inside
    /// [`WGPU_RECREATE_WINDOW`]. No recreation was attempted.
    RecreationBudgetExhausted { retry_after: Duration },
    /// An init is still running on the helper thread after `elapsed`. No second init was
    /// started. Its result is picked up by a later call.
    InitPending { elapsed: Duration },
}

impl WgpuRecoveryError {
    /// Time until the next attempt can succeed. Zero for [`Self::InitPending`]: the running init
    /// has no known end, so the caller just asks again.
    pub const fn retry_after(&self) -> Duration {
        match self {
            Self::InitFailed { .. } => WGPU_INIT_RETRY_COOLDOWN,
            Self::CoolingDown { retry_after, .. }
            | Self::RecreationBudgetExhausted { retry_after } => *retry_after,
            Self::InitPending { .. } => Duration::ZERO,
        }
    }
}

impl fmt::Display for WgpuRecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InitFailed { error } => write!(
                f,
                "plugged-in-wgpu HeadlessVideoRenderer init failed ({error}); next attempt in {} ms",
                WGPU_INIT_RETRY_COOLDOWN.as_millis()
            ),
            Self::CoolingDown {
                retry_after,
                last_error,
            } => write!(
                f,
                "plugged-in-wgpu HeadlessVideoRenderer is cooling down after an init failure ({last_error}); next attempt in {} ms",
                retry_after.as_millis()
            ),
            Self::RecreationBudgetExhausted { retry_after } => write!(
                f,
                "plugged-in-wgpu HeadlessVideoRenderer recreation budget exhausted ({WGPU_RECREATE_BUDGET} per {} s); next attempt in {} ms",
                WGPU_RECREATE_WINDOW.as_secs(),
                retry_after.as_millis()
            ),
            Self::InitPending { elapsed } => write!(
                f,
                "plugged-in-wgpu HeadlessVideoRenderer init is still running after {} ms; no second init was started",
                elapsed.as_millis()
            ),
        }
    }
}

impl std::error::Error for WgpuRecoveryError {}

/// Cooldown and recreation budget for one fallback renderer.
#[derive(Debug, Default)]
pub struct WgpuRecoveryState {
    cooldown_until: Option<Instant>,
    last_init_error: Option<String>,
    /// Start times of replacement attempts still inside [`WGPU_RECREATE_WINDOW`], oldest first.
    recreations: VecDeque<Instant>,
}

impl WgpuRecoveryState {
    pub fn new() -> Self {
        Self::default()
    }

    /// `Ok` when an init attempt is allowed at `now`.
    pub fn init_gate(&self, now: Instant) -> Result<(), WgpuRecoveryError> {
        if let Some(until) = self.cooldown_until
            && now < until
        {
            return Err(WgpuRecoveryError::CoolingDown {
                retry_after: until.saturating_duration_since(now),
                last_error: self.last_init_error.clone().unwrap_or_default(),
            });
        }
        Ok(())
    }

    /// Record a failed init attempt and start its cooldown. `now` is the time the failure was
    /// observed, after init returned, so a slow failure still gets the whole cooldown.
    pub fn record_init_failure(&mut self, now: Instant, error: &str) {
        self.cooldown_until = Some(now.checked_add(WGPU_INIT_RETRY_COOLDOWN).unwrap_or(now));
        self.last_init_error = Some(error.to_owned());
    }

    /// Record a successful init attempt and clear the cooldown.
    pub fn record_init_success(&mut self) {
        self.reset_cooldown();
    }

    /// Clear the init cooldown (new surface generation or compositor reset). The recreation
    /// budget is kept, so a caller that advances generations in a loop cannot bypass it.
    pub fn reset_cooldown(&mut self) {
        self.cooldown_until = None;
        self.last_init_error = None;
    }

    /// Claim one replacement-attempt slot at `now`, or report when the next slot frees up.
    pub fn begin_recreation(&mut self, now: Instant) -> Result<(), WgpuRecoveryError> {
        while let Some(&oldest) = self.recreations.front() {
            if now.saturating_duration_since(oldest) < WGPU_RECREATE_WINDOW {
                break;
            }
            self.recreations.pop_front();
        }
        if self.recreations.len() >= WGPU_RECREATE_BUDGET {
            let retry_after = self.recreations.front().map_or(Duration::ZERO, |&oldest| {
                WGPU_RECREATE_WINDOW.saturating_sub(now.saturating_duration_since(oldest))
            });
            return Err(WgpuRecoveryError::RecreationBudgetExhausted { retry_after });
        }
        self.recreations.push_back(now);
        Ok(())
    }

    /// Recreations claimed inside the window that contains the most recent claim.
    pub fn recreations_in_window(&self) -> usize {
        self.recreations.len()
    }
}

/// One renderer init running on the helper thread.
#[derive(Debug)]
struct InFlightInit<R> {
    /// The worker sends exactly one result. `Mutex` keeps the slot `Sync`; it is only reached
    /// through `&mut self`.
    result: Mutex<mpsc::Receiver<Result<R, String>>>,
    /// [`RendererSlot::init_epoch`] when the worker was started.
    epoch: u64,
    started: Instant,
}

impl<R> InFlightInit<R> {
    /// Wait up to `wait` for the worker. `None` while it is still running. A worker that died
    /// without sending counts as a failed init.
    fn poll(&mut self, wait: Duration) -> Option<Result<R, String>> {
        let result = self
            .result
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let worker_gone = if wait.is_zero() {
            match result.try_recv() {
                Ok(done) => return Some(done),
                Err(mpsc::TryRecvError::Empty) => false,
                Err(mpsc::TryRecvError::Disconnected) => true,
            }
        } else {
            match result.recv_timeout(wait) {
                Ok(done) => return Some(done),
                Err(mpsc::RecvTimeoutError::Timeout) => false,
                Err(mpsc::RecvTimeoutError::Disconnected) => true,
            }
        };
        worker_gone.then(|| Err("renderer init worker exited without a result".to_owned()))
    }
}

/// Owner of one optional renderer `R` plus its [`WgpuRecoveryState`].
///
/// Generic over `R` so the lazy-init, cooldown and recreation state machine runs under test
/// without a GPU. The bridge uses `R = plugged_in_wgpu::HeadlessVideoRenderer`.
#[derive(Debug)]
pub(crate) struct RendererSlot<R> {
    renderer: Option<R>,
    /// A renderer was supplied or requested at least once. Stays set while it is unavailable,
    /// so callers keep getting the explicit recovery error instead of silently bypassing it.
    wanted: bool,
    /// A dead renderer was dropped and no replacement has been installed yet. Stays set across
    /// failed replacement attempts, so each of them is charged against the recreation budget.
    pending_recreation: bool,
    recovery: WgpuRecoveryState,
    /// Number of replacement renderers installed after a device loss or retirement.
    generation: u64,
    /// At most one init worker at a time.
    in_flight: Option<InFlightInit<R>>,
    /// Bumps on [`Self::reset_cooldown`]. A worker result from an older epoch is discarded.
    init_epoch: u64,
    /// See [`WGPU_INIT_TIMEOUT`].
    init_timeout: Duration,
    /// Init workers started.
    #[cfg(test)]
    workers_started: u64,
}

impl<R> RendererSlot<R> {
    pub(crate) fn empty() -> Self {
        Self {
            renderer: None,
            wanted: false,
            pending_recreation: false,
            recovery: WgpuRecoveryState::new(),
            generation: 0,
            in_flight: None,
            init_epoch: 0,
            init_timeout: WGPU_INIT_TIMEOUT,
            #[cfg(test)]
            workers_started: 0,
        }
    }

    pub(crate) fn with_renderer(renderer: R) -> Self {
        Self {
            renderer: Some(renderer),
            wanted: true,
            ..Self::empty()
        }
    }

    pub(crate) const fn renderer(&self) -> Option<&R> {
        self.renderer.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn renderer_mut(&mut self) -> Option<&mut R> {
        self.renderer.as_mut()
    }

    /// `true` once a renderer was supplied or requested, including while it is cooling down,
    /// dead, or out of recreation budget.
    pub(crate) const fn is_configured(&self) -> bool {
        self.wanted
    }

    pub(crate) const fn generation(&self) -> u64 {
        self.generation
    }

    /// Clear the init cooldown (new surface generation or compositor reset) and start a new init
    /// epoch: the result of an init worker that is still running is discarded when it arrives.
    /// The recreation budget is kept.
    pub(crate) fn reset_cooldown(&mut self) {
        self.recovery.reset_cooldown();
        self.init_epoch = self.init_epoch.wrapping_add(1);
    }

    /// Drop the renderer if `is_dead` reports it lost or retired, and mark a replacement as owed.
    /// Returns `true` when a dead renderer was dropped. Dropping runs the renderer's own bounded
    /// teardown.
    pub(crate) fn retire_if_dead(&mut self, is_dead: impl FnOnce(&R) -> bool) -> bool {
        if self.renderer.as_ref().is_some_and(is_dead) {
            self.renderer = None;
            self.pending_recreation = true;
            return true;
        }
        false
    }

    /// Install or reject the result of one finished init attempt. A failure starts its cooldown
    /// at `clock()`, read after init returned.
    fn finish_attempt(
        &mut self,
        result: Result<R, String>,
        clock: &dyn Fn() -> Instant,
    ) -> Result<(), WgpuRecoveryError> {
        match result {
            Ok(renderer) => {
                self.recovery.record_init_success();
                if self.pending_recreation {
                    self.pending_recreation = false;
                    self.generation = self.generation.wrapping_add(1);
                }
                self.renderer = Some(renderer);
                Ok(())
            }
            Err(error) => {
                self.recovery.record_init_failure(clock(), &error);
                Err(WgpuRecoveryError::InitFailed { error })
            }
        }
    }
}

impl<R: Send + 'static> RendererSlot<R> {
    /// Return a live renderer, reading the time from `clock`.
    ///
    /// - A dead renderer is dropped and a replacement is owed.
    /// - While an earlier init is still running, [`WgpuRecoveryError::InitPending`] is returned
    ///   at once and no second init starts. Its late result is installed, or discarded when
    ///   [`Self::reset_cooldown`] ran in between.
    /// - Otherwise the cooldown is checked first. A replacement attempt then claims one
    ///   recreation budget slot, stamped right before the attempt. First-time lazy init claims
    ///   none.
    /// - `init` runs at most once per call, on a helper thread. The call waits at most
    ///   [`WGPU_INIT_TIMEOUT`] for it.
    pub(crate) fn ensure_with(
        &mut self,
        clock: &dyn Fn() -> Instant,
        is_dead: impl FnOnce(&R) -> bool,
        init: impl FnOnce() -> Result<R, String> + Send + 'static,
    ) -> Result<&mut R, WgpuRecoveryError> {
        self.wanted = true;
        self.retire_if_dead(is_dead);
        if self.renderer.is_none() {
            self.acquire(clock, init)?;
        }
        self.renderer
            .as_mut()
            .ok_or_else(|| WgpuRecoveryError::InitFailed {
                error: "renderer slot is empty after init".to_owned(),
            })
    }

    fn acquire(
        &mut self,
        clock: &dyn Fn() -> Instant,
        init: impl FnOnce() -> Result<R, String> + Send + 'static,
    ) -> Result<(), WgpuRecoveryError> {
        if let Some(mut flight) = self.in_flight.take() {
            match flight.poll(Duration::ZERO) {
                None => {
                    let elapsed = clock().saturating_duration_since(flight.started);
                    self.in_flight = Some(flight);
                    return Err(WgpuRecoveryError::InitPending { elapsed });
                }
                Some(result) if flight.epoch == self.init_epoch => {
                    return self.finish_attempt(result, clock);
                }
                // Started before a surface generation advance or compositor reset: discard the
                // late result (dropping a renderer runs its bounded teardown) and start over.
                Some(stale) => drop(stale),
            }
        }

        let started = clock();
        self.recovery.init_gate(started)?;
        if self.pending_recreation {
            self.recovery.begin_recreation(started)?;
        }

        let (send, result) = mpsc::sync_channel(1);
        #[expect(
            clippy::disallowed_methods,
            reason = "home(recovery::acquire): `pi-wgpu-init` worker reports one result through a sync_channel and exits; the JoinHandle is dropped, and the result receiver is kept in `InFlightInit`"
        )]
        let spawned = std::thread::Builder::new()
            .name("pi-wgpu-init".to_owned())
            .spawn(move || {
                // The slot may be gone by now. Then the result is dropped here.
                let _ = send.send(init());
            });
        if let Err(err) = spawned {
            return self.finish_attempt(Err(format!("spawn renderer init worker: {err}")), clock);
        }
        #[cfg(test)]
        {
            self.workers_started += 1;
        }
        let mut flight = InFlightInit {
            result: Mutex::new(result),
            epoch: self.init_epoch,
            started,
        };
        match flight.poll(self.init_timeout) {
            Some(result) => self.finish_attempt(result, clock),
            None => {
                self.in_flight = Some(flight);
                Err(WgpuRecoveryError::InitPending {
                    elapsed: self.init_timeout,
                })
            }
        }
    }
}

/// One asynchronous Vulkan import rejection.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug)]
struct DmabufReject {
    fourcc: u32,
    modifier: u64,
    expires_at: Instant,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default)]
struct DmabufRejectState {
    /// Current surface/compositor scope. Rejections reported for an older scope are ignored.
    scope: u64,
    entries: Vec<DmabufReject>,
}

/// Tracker for explicit DRM `(fourcc, modifier)` pairs rejected asynchronously by Rune's Vulkan
/// importer (`Dmabuf::on_read(Err)`), so later frames fall back cleanly.
///
/// A rejection belongs to the scope that pushed the frame and expires after
/// [`DMABUF_REJECT_TTL`]. [`Self::reset_scope`] (surface generation advance or compositor reset)
/// forgets every rejection and makes late callbacks from the old scope no-ops. The fast path is
/// one atomic load while nothing is rejected.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default)]
pub(crate) struct DmabufRejectTracker {
    any_rejected: AtomicBool,
    /// Bumps on every accepted rejection and every scope reset. `DmabufFormatCache` compares it
    /// to drop its cached compositor format list.
    invalidation_seq: AtomicU64,
    state: Mutex<DmabufRejectState>,
}

#[cfg(any(target_os = "linux", test))]
impl DmabufRejectTracker {
    fn lock(&self) -> std::sync::MutexGuard<'_, DmabufRejectState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Scope to stamp on frames pushed now.
    pub(crate) fn scope(&self) -> u64 {
        self.lock().scope
    }

    pub(crate) fn invalidation_seq(&self) -> u64 {
        self.invalidation_seq.load(Ordering::Acquire)
    }

    /// `true` while `(fourcc, modifier)` has an unexpired rejection in the current scope.
    pub(crate) fn is_rejected_at(&self, fourcc: u32, modifier: u64, now: Instant) -> bool {
        if !self.any_rejected.load(Ordering::Acquire) {
            return false;
        }
        let mut state = self.lock();
        state.entries.retain(|entry| now < entry.expires_at);
        if state.entries.is_empty() {
            self.any_rejected.store(false, Ordering::Release);
            return false;
        }
        state
            .entries
            .iter()
            .any(|entry| entry.fourcc == fourcc && entry.modifier == modifier)
    }

    /// Record a rejection observed at `now` for a frame pushed in `scope`. Returns `false` and
    /// records nothing when `scope` has been superseded.
    pub(crate) fn record_at(&self, fourcc: u32, modifier: u64, scope: u64, now: Instant) -> bool {
        let mut state = self.lock();
        if state.scope != scope {
            return false;
        }
        let expires_at = now.checked_add(DMABUF_REJECT_TTL).unwrap_or(now);
        if let Some(entry) = state
            .entries
            .iter_mut()
            .find(|entry| entry.fourcc == fourcc && entry.modifier == modifier)
        {
            entry.expires_at = expires_at;
        } else {
            state.entries.push(DmabufReject {
                fourcc,
                modifier,
                expires_at,
            });
        }
        self.any_rejected.store(true, Ordering::Release);
        self.invalidation_seq.fetch_add(1, Ordering::AcqRel);
        true
    }

    /// Start a new scope: forget every rejection and ignore late callbacks from older scopes.
    /// Returns the new scope.
    pub(crate) fn reset_scope(&self) -> u64 {
        let mut state = self.lock();
        state.scope = state.scope.wrapping_add(1);
        state.entries.clear();
        self.any_rejected.store(false, Ordering::Release);
        self.invalidation_seq.fetch_add(1, Ordering::AcqRel);
        state.scope
    }
}

/// Cached Vulkan DMA-BUF import format list, dropped whenever the [`DmabufRejectTracker`]
/// reports an asynchronous rejection or a scope reset so fresh compositor capabilities are
/// queried again. Avoids 240/s global-mutex clones on the 120 Hz Linux frame hot path.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default)]
pub(crate) struct DmabufFormatCache {
    formats: Option<Vec<(u32, u64)>>,
    seen_invalidation_seq: u64,
}

#[cfg(any(target_os = "linux", test))]
impl DmabufFormatCache {
    pub(crate) fn invalidate(&mut self) {
        self.formats = None;
    }

    /// Return the cached format list, calling `query` first when the cache is empty or the
    /// tracker has invalidated it. `query` returns `None` while no import target is noted; that
    /// answer is not cached.
    pub(crate) fn formats(
        &mut self,
        tracker: &DmabufRejectTracker,
        query: impl FnOnce() -> Option<Vec<(u32, u64)>>,
    ) -> Option<&[(u32, u64)]> {
        let seq = tracker.invalidation_seq();
        if seq != self.seen_invalidation_seq {
            self.seen_invalidation_seq = seq;
            self.formats = None;
        }
        if self.formats.is_none() {
            self.formats = query();
        }
        self.formats.as_deref()
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "home(tests): unit tests yield briefly while driving recovery worker"
)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;

    const NV12: u32 = u32::from_le_bytes(*b"NV12");
    const TILED_MOD: u64 = 0x0200_0000_1040_1b04;
    const LINEAR_MOD: u64 = 0;

    /// Fake renderer: `dead` simulates device loss or retirement.
    #[derive(Debug)]
    struct FakeRenderer {
        id: u32,
        dead: bool,
    }

    fn is_dead(renderer: &FakeRenderer) -> bool {
        renderer.dead
    }

    type Slot = RendererSlot<FakeRenderer>;
    type InitResult = Result<FakeRenderer, String>;

    /// `ensure_with` at a fixed time.
    fn ensure_at(
        slot: &mut Slot,
        now: Instant,
        init: impl FnOnce() -> InitResult + Send + 'static,
    ) -> Result<&mut FakeRenderer, WgpuRecoveryError> {
        slot.ensure_with(&move || now, is_dead, init)
    }

    fn live(id: u32) -> InitResult {
        Ok(FakeRenderer { id, dead: false })
    }

    /// Init that counts its runs in `calls` and then returns `result`.
    fn counted(
        calls: &Arc<AtomicU32>,
        result: InitResult,
    ) -> impl FnOnce() -> InitResult + Send + 'static {
        let calls = Arc::clone(calls);
        move || {
            calls.fetch_add(1, Ordering::AcqRel);
            result
        }
    }

    /// Manually advanced clock shared between a test and its init closures.
    #[derive(Clone)]
    struct FakeClock {
        base: Instant,
        offset_ms: Arc<AtomicU64>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                offset_ms: Arc::default(),
            }
        }

        fn now(&self) -> Instant {
            self.base + Duration::from_millis(self.offset_ms.load(Ordering::Acquire))
        }

        fn advance(&self, by: Duration) {
            let ms = u64::try_from(by.as_millis()).expect("test duration fits u64");
            self.offset_ms.fetch_add(ms, Ordering::AcqRel);
        }

        fn set(&self, since_base: Duration) {
            let ms = u64::try_from(since_base.as_millis()).expect("test duration fits u64");
            self.offset_ms.store(ms, Ordering::Release);
        }
    }

    #[test]
    fn a07_first_init_failure_cools_down_then_heals_without_permanent_latch() {
        let t0 = Instant::now();
        let mut slot = Slot::empty();
        assert!(!slot.is_configured());

        let calls = Arc::new(AtomicU32::new(0));
        let err = ensure_at(&mut slot, t0, counted(&calls, Err("no adapter".to_owned())))
            .expect_err("first init fails");
        assert_eq!(
            err,
            WgpuRecoveryError::InitFailed {
                error: "no adapter".to_owned()
            }
        );
        assert_eq!(err.retry_after(), WGPU_INIT_RETRY_COOLDOWN);

        // Inside the cooldown no init runs and the error names the remaining wait.
        let err = ensure_at(
            &mut slot,
            t0 + Duration::from_millis(1_500),
            counted(&calls, live(9)),
        )
        .expect_err("cooling down");
        assert_eq!(
            err,
            WgpuRecoveryError::CoolingDown {
                retry_after: Duration::from_millis(500),
                last_error: "no adapter".to_owned(),
            }
        );
        assert_eq!(
            calls.load(Ordering::Acquire),
            1,
            "init must not run during the cooldown"
        );
        assert!(slot.renderer().is_none());
        assert!(
            slot.is_configured(),
            "a requested renderer stays wanted while it cools down"
        );

        // Once the cooldown expires the next attempt runs and heals.
        let renderer = ensure_at(
            &mut slot,
            t0 + WGPU_INIT_RETRY_COOLDOWN,
            counted(&calls, live(1)),
        )
        .expect("init heals after the cooldown");
        assert_eq!(renderer.id, 1);
        assert_eq!(calls.load(Ordering::Acquire), 2);
        assert!(slot.is_configured());
        assert_eq!(slot.generation(), 0, "lazy init is not a recreation");
        assert_eq!(
            slot.recovery.recreations_in_window(),
            0,
            "lazy init claims no recreation budget"
        );

        // A live renderer is reused with no further init.
        let renderer = ensure_at(
            &mut slot,
            t0 + Duration::from_secs(3),
            counted(&calls, Err("must not run".to_owned())),
        )
        .expect("reuse live renderer");
        assert_eq!(renderer.id, 1);
        assert_eq!(calls.load(Ordering::Acquire), 2);
    }

    #[test]
    fn a07_repeated_init_failures_keep_retrying_every_cooldown() {
        let t0 = Instant::now();
        let mut slot = Slot::empty();
        for attempt in 0..5u32 {
            let now = t0 + WGPU_INIT_RETRY_COOLDOWN * attempt;
            let err = ensure_at(&mut slot, now, move || Err(format!("fail {attempt}")))
                .expect_err("init fails");
            assert_eq!(
                err,
                WgpuRecoveryError::InitFailed {
                    error: format!("fail {attempt}")
                }
            );
        }
        let renderer = ensure_at(&mut slot, t0 + WGPU_INIT_RETRY_COOLDOWN * 5, || live(7))
            .expect("sixth attempt heals");
        assert_eq!(renderer.id, 7);
        assert_eq!(
            slot.recovery.recreations_in_window(),
            0,
            "first-time lazy init retries are never charged as recreations"
        );
    }

    #[test]
    fn a07_reset_cooldown_allows_immediate_retry() {
        let t0 = Instant::now();
        let mut slot = Slot::empty();
        ensure_at(&mut slot, t0, || Err("transient".to_owned())).expect_err("first init fails");
        slot.reset_cooldown();
        let renderer = ensure_at(&mut slot, t0 + Duration::from_millis(1), || live(2))
            .expect("retry right after an explicit reset");
        assert_eq!(renderer.id, 2);
    }

    #[test]
    fn a07_device_loss_recreates_twice_per_window_then_terminal_then_recovers() {
        let t0 = Instant::now();
        let mut slot = RendererSlot::with_renderer(FakeRenderer { id: 0, dead: false });
        let kill = |slot: &mut Slot, now: Instant| {
            ensure_at(slot, now, || Err("unexpected init".to_owned()))
                .expect("live renderer")
                .dead = true;
        };

        // Loss 1 at t0 and loss 2 at t0 + 1 s both heal.
        kill(&mut slot, t0);
        let renderer = ensure_at(&mut slot, t0, || live(1)).expect("first recreation");
        assert_eq!(renderer.id, 1);
        assert_eq!(slot.generation(), 1);

        let t1 = t0 + Duration::from_secs(1);
        kill(&mut slot, t1);
        let renderer = ensure_at(&mut slot, t1, || live(2)).expect("second recreation");
        assert_eq!(renderer.id, 2);
        assert_eq!(slot.generation(), 2);

        // Loss 3 inside the window is terminal: explicit error, no init, dead renderer dropped.
        let t2 = t0 + Duration::from_secs(4);
        kill(&mut slot, t2);
        let calls = Arc::new(AtomicU32::new(0));
        let err = ensure_at(&mut slot, t2, counted(&calls, live(3)))
            .expect_err("third loss inside 10 s exhausts the budget");
        assert_eq!(
            err,
            WgpuRecoveryError::RecreationBudgetExhausted {
                retry_after: Duration::from_secs(6)
            }
        );
        assert_eq!(calls.load(Ordering::Acquire), 0);
        assert!(slot.renderer().is_none(), "dead renderer must be dropped");
        assert!(slot.is_configured(), "a replacement is still owed");
        assert_eq!(slot.generation(), 2);
        assert!(err.to_string().contains("recreation budget exhausted"));

        // Still terminal just before the oldest recreation leaves the window.
        let err = ensure_at(
            &mut slot,
            t0 + Duration::from_millis(9_999),
            counted(&calls, live(3)),
        )
        .expect_err("budget still exhausted");
        assert_eq!(err.retry_after(), Duration::from_millis(1));
        assert_eq!(calls.load(Ordering::Acquire), 0);

        // The window slides: 10 s after the first recreation a slot frees and the renderer heals.
        let renderer = ensure_at(
            &mut slot,
            t0 + WGPU_RECREATE_WINDOW,
            counted(&calls, live(3)),
        )
        .expect("recovers after the window");
        assert_eq!(renderer.id, 3);
        assert_eq!(calls.load(Ordering::Acquire), 1);
        assert_eq!(slot.generation(), 3);
    }

    #[test]
    fn a07_failed_replacement_cools_down_and_its_retry_is_charged_again() {
        let t0 = Instant::now();
        let mut slot = RendererSlot::with_renderer(FakeRenderer { id: 0, dead: true });
        let err = ensure_at(&mut slot, t0, || Err("device still resetting".to_owned()))
            .expect_err("recreation init fails");
        assert!(matches!(err, WgpuRecoveryError::InitFailed { .. }));
        assert_eq!(slot.generation(), 0, "nothing was replaced yet");
        assert_eq!(slot.recovery.recreations_in_window(), 1);
        assert!(slot.renderer().is_none());
        assert!(slot.is_configured());

        // The cooldown is checked before the budget: a refused call claims no slot.
        let err = ensure_at(&mut slot, t0 + Duration::from_secs(1), || live(1))
            .expect_err("cooling down");
        assert!(matches!(err, WgpuRecoveryError::CoolingDown { .. }));
        assert_eq!(slot.recovery.recreations_in_window(), 1);

        let renderer = ensure_at(&mut slot, t0 + WGPU_INIT_RETRY_COOLDOWN, || live(1))
            .expect("heals after the cooldown");
        assert_eq!(renderer.id, 1);
        assert_eq!(slot.generation(), 1, "one renderer was replaced");
        assert_eq!(
            slot.recovery.recreations_in_window(),
            2,
            "the retry is a second replacement attempt"
        );
    }

    #[test]
    fn a07_failed_replacements_exhaust_budget_across_generation_and_compositor_resets() {
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let calls = Arc::new(AtomicU32::new(0));
        let failing = || counted(&calls, Err("device still resetting".to_owned()));
        let mut slot = RendererSlot::with_renderer(FakeRenderer { id: 0, dead: true });

        // Replacement attempts at 0 s and 2 s both run and both fail.
        for secs in [0, 2] {
            let err = ensure_at(&mut slot, at(secs), failing()).expect_err("replacement fails");
            assert!(matches!(err, WgpuRecoveryError::InitFailed { .. }), "{err}");
        }
        assert_eq!(calls.load(Ordering::Acquire), 2);
        assert_eq!(slot.recovery.recreations_in_window(), 2);

        // 4 s: the cooldown is over but both budget slots are spent. No init runs.
        let exhausted = WgpuRecoveryError::RecreationBudgetExhausted {
            retry_after: Duration::from_secs(6),
        };
        assert_eq!(
            ensure_at(&mut slot, at(4), failing()).expect_err("budget exhausted at 4 s"),
            exhausted
        );

        // A surface generation advance or compositor reset clears the cooldown only.
        slot.reset_cooldown();
        assert_eq!(
            ensure_at(&mut slot, at(4), failing()).expect_err("still exhausted after a reset"),
            exhausted
        );
        slot.reset_cooldown();
        for secs in [6, 8] {
            let err = ensure_at(&mut slot, at(secs), failing()).expect_err("still exhausted");
            assert!(
                matches!(err, WgpuRecoveryError::RecreationBudgetExhausted { .. }),
                "{err}"
            );
        }
        assert_eq!(
            calls.load(Ordering::Acquire),
            2,
            "2 attempts in 10 s, not 5"
        );
        assert_eq!(slot.generation(), 0);

        // 10 s: the attempt from 0 s leaves the window and exactly one fresh attempt is allowed.
        let renderer = ensure_at(&mut slot, at(10), counted(&calls, live(1)))
            .expect("fresh attempt once the window slides");
        assert_eq!(renderer.id, 1);
        assert_eq!(calls.load(Ordering::Acquire), 3);
        assert_eq!(slot.generation(), 1);
        assert_eq!(slot.recovery.recreations_in_window(), 2);
    }

    #[test]
    fn a07_slow_init_failure_cools_down_from_its_completion_time() {
        let clock = FakeClock::new();
        let read = {
            let clock = clock.clone();
            move || clock.now()
        };
        let t0 = clock.now();
        let calls = Arc::new(AtomicU32::new(0));
        let mut slot = Slot::empty();

        // Init starts at 0 s, takes 3 s, then fails.
        let slow_failure = {
            let clock = clock.clone();
            let calls = Arc::clone(&calls);
            move || {
                calls.fetch_add(1, Ordering::AcqRel);
                clock.advance(Duration::from_secs(3));
                Err("timed out talking to the driver".to_owned())
            }
        };
        let err = slot
            .ensure_with(&read, is_dead, slow_failure)
            .expect_err("slow init fails");
        assert!(matches!(err, WgpuRecoveryError::InitFailed { .. }), "{err}");
        assert_eq!(clock.now(), t0 + Duration::from_secs(3));

        // The cooldown runs from the failure at 3 s, not from the start at 0 s.
        let err = slot
            .ensure_with(&read, is_dead, counted(&calls, live(1)))
            .expect_err("cooling down right after the failure");
        assert_eq!(
            err,
            WgpuRecoveryError::CoolingDown {
                retry_after: WGPU_INIT_RETRY_COOLDOWN,
                last_error: "timed out talking to the driver".to_owned(),
            }
        );
        clock.set(Duration::from_millis(4_999));
        let err = slot
            .ensure_with(&read, is_dead, counted(&calls, live(1)))
            .expect_err("still cooling down at 4.999 s");
        assert_eq!(err.retry_after(), Duration::from_millis(1));
        assert_eq!(calls.load(Ordering::Acquire), 1);

        clock.set(Duration::from_secs(5));
        let renderer = slot
            .ensure_with(&read, is_dead, counted(&calls, live(1)))
            .expect("retry allowed 2 s after the failure completed");
        assert_eq!(renderer.id, 1);
        assert_eq!(calls.load(Ordering::Acquire), 2);
    }

    #[test]
    fn a07_slow_replacement_is_stamped_at_its_start_and_cools_down_from_completion() {
        let clock = FakeClock::new();
        let read = {
            let clock = clock.clone();
            move || clock.now()
        };
        let mut slot = RendererSlot::with_renderer(FakeRenderer { id: 0, dead: true });

        // The dead renderer is noticed at 1 s. Its replacement takes 3 s and fails at 4 s.
        clock.set(Duration::from_secs(1));
        let slow_failure = {
            let clock = clock.clone();
            move || {
                clock.advance(Duration::from_secs(3));
                Err("device still resetting".to_owned())
            }
        };
        slot.ensure_with(&read, is_dead, slow_failure)
            .expect_err("slow replacement fails");

        // Cooling down until 6 s, then the second attempt takes the last budget slot.
        clock.set(Duration::from_millis(5_999));
        let err = slot
            .ensure_with(&read, is_dead, || live(1))
            .expect_err("cooling down");
        assert!(
            matches!(err, WgpuRecoveryError::CoolingDown { .. }),
            "{err}"
        );
        clock.set(Duration::from_secs(6));
        slot.ensure_with(&read, is_dead, || Err("again".to_owned()))
            .expect_err("second replacement fails");

        // The first slot was stamped at 1 s, when that attempt started, so it frees at 11 s.
        clock.set(Duration::from_secs(8));
        let err = slot
            .ensure_with(&read, is_dead, || live(1))
            .expect_err("budget exhausted");
        assert_eq!(
            err,
            WgpuRecoveryError::RecreationBudgetExhausted {
                retry_after: Duration::from_secs(3)
            }
        );
        clock.set(Duration::from_secs(11));
        let renderer = slot
            .ensure_with(&read, is_dead, || live(1))
            .expect("window slid past the first attempt");
        assert_eq!(renderer.id, 1);
    }

    /// Poll `slot` until the init worker's result is picked up, with a real-time bound.
    fn wait_for_renderer(slot: &mut Slot, calls: &Arc<AtomicU32>, fresh_id: u32) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let now = Instant::now();
            match ensure_at(slot, now, counted(calls, live(fresh_id))) {
                Ok(renderer) => return renderer.id,
                Err(WgpuRecoveryError::InitPending { .. }) => {
                    assert!(now < deadline, "init worker never finished");
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(other) => panic!("unexpected recovery error: {other}"),
            }
        }
    }

    /// Init that blocks until the returned sender fires or is dropped, then returns `result`.
    fn stalled(
        calls: &Arc<AtomicU32>,
        result: InitResult,
    ) -> (
        mpsc::Sender<()>,
        impl FnOnce() -> InitResult + Send + 'static,
    ) {
        let (release, gate) = mpsc::channel::<()>();
        let calls = Arc::clone(calls);
        let init = move || {
            calls.fetch_add(1, Ordering::AcqRel);
            let _ = gate.recv();
            result
        };
        (release, init)
    }

    #[test]
    fn a07_stalled_init_returns_bounded_error_without_a_duplicate_worker() {
        let mut slot = Slot::empty();
        slot.init_timeout = Duration::from_millis(50);
        let calls = Arc::new(AtomicU32::new(0));
        let (release, init) = stalled(&calls, live(1));

        // The call gives up after the timeout and reports the init as pending.
        let begun = Instant::now();
        let err = ensure_at(&mut slot, begun, init).expect_err("stalled init");
        let waited = begun.elapsed();
        assert_eq!(
            err,
            WgpuRecoveryError::InitPending {
                elapsed: Duration::from_millis(50)
            }
        );
        assert_eq!(err.retry_after(), Duration::ZERO);
        assert!(err.to_string().contains("still running"), "{err}");
        assert!(waited >= Duration::from_millis(50), "{waited:?}");
        assert!(waited < Duration::from_secs(5), "{waited:?}");
        assert!(slot.renderer().is_none());
        assert!(slot.is_configured());

        // Later calls return at once and start no second worker.
        for _ in 0..20 {
            let begun = Instant::now();
            let err = ensure_at(&mut slot, begun, counted(&calls, live(2)))
                .expect_err("init still pending");
            assert!(
                matches!(err, WgpuRecoveryError::InitPending { .. }),
                "{err}"
            );
            assert!(begun.elapsed() < Duration::from_secs(1));
        }
        assert_eq!(calls.load(Ordering::Acquire), 1);
        assert_eq!(slot.workers_started, 1);

        // The late result of the one worker is installed.
        release.send(()).expect("worker is waiting");
        assert_eq!(wait_for_renderer(&mut slot, &calls, 2), 1);
        assert_eq!(calls.load(Ordering::Acquire), 1);
        assert_eq!(slot.workers_started, 1);
        assert_eq!(slot.generation(), 0);
    }

    #[test]
    fn a07_late_init_result_is_discarded_after_a_generation_change() {
        let mut slot = RendererSlot::with_renderer(FakeRenderer { id: 0, dead: true });
        slot.init_timeout = Duration::from_millis(20);
        let calls = Arc::new(AtomicU32::new(0));
        let (release, init) = stalled(&calls, live(1));
        let t0 = Instant::now();
        ensure_at(&mut slot, t0, init).expect_err("stalled replacement");
        assert_eq!(slot.recovery.recreations_in_window(), 1);

        // A new surface generation while the worker is stuck starts no duplicate worker.
        slot.reset_cooldown();
        let err = ensure_at(&mut slot, t0, counted(&calls, live(2))).expect_err("still pending");
        assert!(
            matches!(err, WgpuRecoveryError::InitPending { .. }),
            "{err}"
        );
        assert_eq!(slot.workers_started, 1);

        // Its late renderer belongs to the old generation: dropped, and a fresh init runs.
        release.send(()).expect("worker is waiting");
        assert_eq!(wait_for_renderer(&mut slot, &calls, 2), 2);
        assert_eq!(calls.load(Ordering::Acquire), 2);
        assert_eq!(slot.workers_started, 2);
        assert_eq!(slot.generation(), 1);
        assert_eq!(
            slot.recovery.recreations_in_window(),
            2,
            "both replacement attempts were charged"
        );
    }

    #[test]
    fn a07_late_init_failure_cools_down_and_a_dead_worker_counts_as_failure() {
        let clock = FakeClock::new();
        let read = {
            let clock = clock.clone();
            move || clock.now()
        };
        let mut slot = Slot::empty();
        slot.init_timeout = Duration::from_millis(20);
        let calls = Arc::new(AtomicU32::new(0));
        let (release, init) = stalled(&calls, Err("driver hung".to_owned()));
        slot.ensure_with(&read, is_dead, init)
            .expect_err("stalled init");

        // The failure is observed at 7 s, so the cooldown ends at 9 s.
        clock.set(Duration::from_secs(7));
        drop(release);
        let deadline = Instant::now() + Duration::from_secs(10);
        let err = loop {
            match slot.ensure_with(&read, is_dead, counted(&calls, live(1))) {
                Err(WgpuRecoveryError::InitPending { .. }) => {
                    assert!(Instant::now() < deadline, "init worker never finished");
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(other) => break other,
                Ok(_) => panic!("a late failure must not install a renderer"),
            }
        };
        assert_eq!(
            err,
            WgpuRecoveryError::InitFailed {
                error: "driver hung".to_owned()
            }
        );
        clock.set(Duration::from_millis(8_999));
        let err = slot
            .ensure_with(&read, is_dead, counted(&calls, live(1)))
            .expect_err("cooling down");
        assert_eq!(err.retry_after(), Duration::from_millis(1));
        assert_eq!(calls.load(Ordering::Acquire), 1);

        // A worker that panics sends nothing. That is a failed init, not a hang.
        slot.init_timeout = Duration::from_secs(10);
        clock.set(Duration::from_secs(9));
        let err = slot
            .ensure_with(&read, is_dead, || -> InitResult {
                std::panic::resume_unwind(Box::new("init panicked"))
            })
            .expect_err("panicking init");
        assert!(
            matches!(&err, WgpuRecoveryError::InitFailed { error } if error.contains("exited without a result")),
            "{err}"
        );
        assert!(slot.in_flight.is_none());
    }

    #[test]
    fn a07_retire_if_dead_only_drops_dead_renderers() {
        let mut slot = RendererSlot::with_renderer(FakeRenderer { id: 0, dead: false });
        assert!(!slot.retire_if_dead(is_dead));
        assert!(slot.renderer().is_some());
        assert!(slot.retire_if_dead(|_| true));
        assert!(slot.renderer().is_none());
        assert!(slot.is_configured());
        assert!(!slot.retire_if_dead(|_| true), "nothing left to retire");

        let mut empty = RendererSlot::<FakeRenderer>::empty();
        assert!(!empty.retire_if_dead(|_| true));
        assert!(!empty.is_configured());
    }

    #[test]
    fn a07_recovery_state_budget_survives_cooldown_reset() {
        let t0 = Instant::now();
        let mut state = WgpuRecoveryState::new();
        state.begin_recreation(t0).expect("slot 1");
        state.begin_recreation(t0).expect("slot 2");
        state.record_init_failure(t0, "boom");
        state.reset_cooldown();
        assert!(state.init_gate(t0).is_ok());
        assert_eq!(state.recreations_in_window(), 2);
        assert_eq!(
            state.begin_recreation(t0 + Duration::from_secs(5)),
            Err(WgpuRecoveryError::RecreationBudgetExhausted {
                retry_after: Duration::from_secs(5)
            })
        );
        state
            .begin_recreation(t0 + WGPU_RECREATE_WINDOW)
            .expect("window expired");
        assert_eq!(state.recreations_in_window(), 1);
    }

    #[test]
    fn a07_dmabuf_rejections_expire_after_ttl() {
        let t0 = Instant::now();
        let tracker = DmabufRejectTracker::default();
        let scope = tracker.scope();
        assert!(!tracker.is_rejected_at(NV12, TILED_MOD, t0));

        assert!(tracker.record_at(NV12, TILED_MOD, scope, t0));
        assert!(tracker.is_rejected_at(NV12, TILED_MOD, t0));
        assert!(!tracker.is_rejected_at(NV12, LINEAR_MOD, t0));
        assert!(
            !tracker.is_rejected_at(u32::from_le_bytes(*b"P010"), TILED_MOD, t0),
            "rejections are keyed by (fourcc, modifier)"
        );
        assert!(tracker.is_rejected_at(
            NV12,
            TILED_MOD,
            t0 + DMABUF_REJECT_TTL - Duration::from_millis(1)
        ));

        // At the TTL the rejection is gone and the lock-free fast path is restored.
        assert!(!tracker.is_rejected_at(NV12, TILED_MOD, t0 + DMABUF_REJECT_TTL));
        assert!(!tracker.any_rejected.load(Ordering::Acquire));

        // A repeat rejection refreshes the TTL instead of duplicating the entry.
        let t1 = t0 + Duration::from_secs(100);
        assert!(tracker.record_at(NV12, TILED_MOD, scope, t1));
        assert!(tracker.record_at(NV12, TILED_MOD, scope, t1 + Duration::from_secs(30)));
        assert_eq!(tracker.lock().entries.len(), 1);
        assert!(tracker.is_rejected_at(NV12, TILED_MOD, t1 + Duration::from_secs(80)));
        assert!(!tracker.is_rejected_at(NV12, TILED_MOD, t1 + Duration::from_secs(90)));
    }

    #[test]
    fn a07_dmabuf_rejections_are_scoped_and_late_callbacks_are_ignored() {
        let t0 = Instant::now();
        let tracker = DmabufRejectTracker::default();
        let old_scope = tracker.scope();
        assert!(tracker.record_at(NV12, TILED_MOD, old_scope, t0));
        assert!(tracker.is_rejected_at(NV12, TILED_MOD, t0));

        // New surface generation or compositor reset: nothing stays banished.
        let new_scope = tracker.reset_scope();
        assert_ne!(new_scope, old_scope);
        assert_eq!(tracker.scope(), new_scope);
        assert!(!tracker.is_rejected_at(NV12, TILED_MOD, t0));

        // A late `on_read(Err)` for a frame pushed in the old scope must not blacklist the new one.
        let seq = tracker.invalidation_seq();
        assert!(!tracker.record_at(NV12, TILED_MOD, old_scope, t0));
        assert!(!tracker.is_rejected_at(NV12, TILED_MOD, t0));
        assert_eq!(tracker.invalidation_seq(), seq);

        // The new scope still records its own rejections.
        assert!(tracker.record_at(NV12, TILED_MOD, new_scope, t0));
        assert!(tracker.is_rejected_at(NV12, TILED_MOD, t0));
    }

    #[test]
    fn a07_async_reject_and_scope_reset_invalidate_cached_dmabuf_formats() {
        let t0 = Instant::now();
        let tracker = DmabufRejectTracker::default();
        let mut cache = DmabufFormatCache::default();
        let mut queries = 0u32;
        let both = vec![(NV12, LINEAR_MOD), (NV12, TILED_MOD)];
        let linear_only = vec![(NV12, LINEAR_MOD)];

        // No import target yet: nothing is cached and the next call asks again.
        assert!(
            cache
                .formats(&tracker, || {
                    queries += 1;
                    None
                })
                .is_none()
        );
        assert_eq!(
            cache.formats(&tracker, || {
                queries += 1;
                Some(both.clone())
            }),
            Some(both.as_slice())
        );
        assert_eq!(queries, 2);

        // Cached: the hot path does not query again.
        assert_eq!(
            cache.formats(&tracker, || {
                queries += 1;
                Some(linear_only.clone())
            }),
            Some(both.as_slice())
        );
        assert_eq!(queries, 2);

        // Async `on_read(Err)` drops the cache so fresh compositor capabilities are read.
        assert!(tracker.record_at(NV12, TILED_MOD, tracker.scope(), t0));
        assert_eq!(
            cache.formats(&tracker, || {
                queries += 1;
                Some(linear_only.clone())
            }),
            Some(linear_only.as_slice())
        );
        assert_eq!(queries, 3);

        // Compositor reset or surface generation advance drops it again.
        tracker.reset_scope();
        assert_eq!(
            cache.formats(&tracker, || {
                queries += 1;
                Some(both.clone())
            }),
            Some(both.as_slice())
        );
        assert_eq!(queries, 4);

        // An explicit invalidation (synchronous push failure) also forces a new query.
        cache.invalidate();
        assert_eq!(
            cache.formats(&tracker, || {
                queries += 1;
                Some(linear_only.clone())
            }),
            Some(linear_only.as_slice())
        );
        assert_eq!(queries, 5);

        // A late callback from the superseded scope leaves the cache alone.
        assert!(!tracker.record_at(NV12, TILED_MOD, 0, t0));
        assert_eq!(
            cache.formats(&tracker, || {
                queries += 1;
                Some(both.clone())
            }),
            Some(linear_only.as_slice())
        );
        assert_eq!(queries, 5);
    }
}
