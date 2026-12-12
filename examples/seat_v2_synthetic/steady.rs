//! Only for the in-process synthetic pair sharing the media monotonic clock.

pub const BIN_US: u64 = 250_000;
const BINS: usize = 20;
pub const WINDOW_US: u64 = BIN_US * BINS as u64;
pub const SETTLE_US: u64 = 500_000;
const MAX_FRAMES: usize = 4096;
const MAX_PINGS: usize = 128;

pub struct Window {
    start: u64,
    last_id: u64,
    last_capture: u64,
    last_decode: u64,
    last_ping: u64,
    pub latency: Vec<u64>,
    pub intervals: Vec<u64>,
    pub rtt: Vec<u64>,
    pub fps: [u64; BINS],
    pub rejected_frames: u64,
    pub rejected_pings: u64,
    pub overflow: bool,
}

impl Window {
    pub fn new(recovery_id: u64, now: u64) -> Self {
        Self {
            start: now + SETTLE_US,
            last_id: recovery_id,
            last_capture: 0,
            last_decode: 0,
            last_ping: 0,
            latency: Vec::with_capacity(MAX_FRAMES),
            intervals: Vec::with_capacity(MAX_FRAMES),
            rtt: Vec::with_capacity(MAX_PINGS),
            fps: [0; BINS],
            rejected_frames: 0,
            rejected_pings: 0,
            overflow: false,
        }
    }

    pub fn finished(&self, now: u64) -> bool {
        now >= self.start + WINDOW_US
    }

    pub fn frame(&mut self, id: u64, capture: u64, decode: u64, now: u64) {
        if now < self.start || self.finished(now) {
            return;
        }
        if id <= self.last_id
            || capture < self.start
            || capture <= self.last_capture
            || decode < capture
            || decode <= self.last_decode
            || decode > now
        {
            self.rejected_frames += 1;
            return;
        }
        if self.latency.len() == MAX_FRAMES {
            self.overflow = true;
            return;
        }
        self.latency.push(decode - capture);
        if self.last_decode != 0 {
            self.intervals.push(decode - self.last_decode);
        }
        self.fps[((decode - self.start) / BIN_US) as usize] += 1_000_000 / BIN_US;
        self.last_id = id;
        self.last_capture = capture;
        self.last_decode = decode;
    }

    pub fn ping(&mut self, sent: u64, received: u64) {
        if received < self.start || self.finished(received) {
            return;
        }
        if sent < self.start || sent <= self.last_ping || received < sent {
            self.rejected_pings += 1;
            return;
        }
        if self.rtt.len() == MAX_PINGS {
            self.overflow = true;
            return;
        }
        self.rtt.push(received - sent);
        self.last_ping = sent;
    }
}

// Nearest rank. Sort only after viewer shutdown.
pub fn percentiles(samples: &mut [u64]) -> [Option<u64>; 5] {
    samples.sort_unstable();
    [5, 50, 95, 99, 100].map(|p| {
        let rank = (samples.len() * p).div_ceil(100);
        rank.checked_sub(1).map(|i| samples[i])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_includes_empty_bins_and_small_samples() {
        assert_eq!(percentiles(&mut []), [None; 5]);
        assert_eq!(percentiles(&mut [8]), [Some(8); 5]);
        let mut values: Vec<_> = (1..=100).rev().collect();
        assert_eq!(percentiles(&mut values), [5, 50, 95, 99, 100].map(Some));
        let mut w = Window::new(1, 0);
        let t = w.start;
        w.frame(2, t, t + 10, t + 20);
        w.frame(3, t + 1, t + BIN_US, t + BIN_US);
        assert_eq!(w.intervals, [BIN_US - 10]);
        assert_eq!(percentiles(&mut w.fps), [0, 0, 4, 4, 4].map(Some));
    }

    #[test]
    fn stale_and_invalid_samples_do_not_move_watermarks() {
        let mut w = Window::new(10, 0);
        let t = w.start;
        w.frame(11, t - 2, t - 1, t - 1);
        w.frame(11, t - 1, t, t);
        w.frame(10, t, t, t);
        w.frame(11, t, t + 5, t + 6);
        w.frame(11, t + 1, t + 6, t + 6);
        w.frame(12, t, t + 7, t + 8);
        w.frame(12, t + 2, t + 4, t + 8);
        w.frame(12, t + 9, t + 8, t + 10);
        w.frame(12, t + 9, t + 11, t + 10);
        w.frame(12, t + 9, t + 10, t + 10);
        w.frame(13, t + 11, t + 12, t + WINDOW_US);
        assert_eq!(w.rejected_frames, 7);
        assert_eq!(w.latency, [5, 1]);
        assert_eq!(w.intervals, [5]);
        w.ping(t - 1, t + 1);
        w.ping(t + 3, t + 2);
        w.ping(t, t + 3);
        w.ping(t, t + 4);
        w.ping(t + 1, t + WINDOW_US);
        assert_eq!(w.rtt, [3]);
        assert_eq!(w.rejected_pings, 3);
    }

    #[test]
    fn sample_limits_flag_truncation() {
        let mut w = Window::new(1, 0);
        for i in 0..=MAX_FRAMES as u64 {
            let t = w.start + i;
            w.frame(i + 2, t, t, t);
            w.ping(t, t);
        }
        assert!(w.overflow);
        assert_eq!(w.latency.len(), MAX_FRAMES);
        assert_eq!(w.rtt.len(), MAX_PINGS);
    }
}
