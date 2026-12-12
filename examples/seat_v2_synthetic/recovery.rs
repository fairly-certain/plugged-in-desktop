//! The synthetic host and viewer share the media monotonic clock. These comparisons
//! would require clock synchronisation across machines.

#[derive(Debug)]
pub(super) struct Rebind {
    pub notice_us: u64,
    pub reported_ms: f64,
}

impl Rebind {
    pub fn parse(notice: &str, notice_us: u64) -> Option<Self> {
        let (seq, duration) = notice
            .strip_prefix("network rebind #")?
            .split_once(" (wake_and_network_change, 4 coalesced) in ")?;
        seq.parse::<u64>().ok()?;
        let reported_ms = duration.strip_suffix(" ms")?.parse::<f64>().ok()?;
        (reported_ms.is_finite() && reported_ms >= 0.0).then_some(Self {
            notice_us,
            reported_ms,
        })
    }
}

#[derive(Debug)]
pub(super) struct Request {
    pub after_id: u64,
    pub after_us: u64,
}

impl Request {
    pub fn accepts(
        &self,
        id: u64,
        keyframe: bool,
        capture_us: u64,
        decode_us: u64,
        now_us: u64,
    ) -> bool {
        keyframe
            && id > self.after_id
            && capture_us > self.after_us
            && capture_us <= decode_us
            && decode_us <= now_us
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffered_keyframe_with_a_new_id_is_still_stale() {
        let request = Request {
            after_id: 8,
            after_us: 100,
        };
        for capture in [0, 90, 100] {
            assert!(!request.accepts(11, true, capture, 120, 130));
        }
        assert!(!request.accepts(8, true, 110, 120, 130));
        assert!(!request.accepts(11, false, 110, 120, 130));
        assert!(!request.accepts(11, true, 110, 109, 130));
        assert!(!request.accepts(11, true, 110, 140, 130));
        assert!(request.accepts(11, true, 101, 120, 130));
    }

    #[test]
    fn only_a_successful_combined_notice_has_a_duration() {
        let notice = "network rebind #1 (wake_and_network_change, 4 coalesced) in 0.3 ms";
        let event = Rebind::parse(notice, 200).expect("successful rebind");
        assert_eq!(event.notice_us, 200);
        assert_eq!(event.reported_ms, 0.3);
        for bad in [
            format!("{notice}; failed: endpoint"),
            notice.replace("4 coalesced", "3 coalesced"),
            notice.replace("wake_and_network_change", "network_change"),
            notice.replace("0.3", "NaN"),
            notice.replace("0.3", "-1"),
        ] {
            assert!(Rebind::parse(&bad, 200).is_none());
        }
    }
}
