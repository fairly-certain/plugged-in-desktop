//! Shared, allowlisted receiver counters for the desktop diagnostic summaries.
//! Deliberately omit absolute clock readings and never retain the live handle.
use plugged_in_media::audio::AudioPlaybackTelemetry;

/// Append only live playback totals. Arrival gaps are measured before decoding.
/// Underrun frames exclude startup, re-priming silence and deliberate mute.
pub fn append(summary: &mut String, counters: &AudioPlaybackTelemetry) {
    use std::fmt::Write as _;
    let d = &counters.device;
    let q = &counters.playout;
    write!(
        summary,
        "\nAudio arrival: packets={} gaps={} max_gap_ms={:.1} full_drops={} stale_drops={} stale_flushes={}\n\
         Audio playout: late={} missing={} skipped={} concealed_blocks={} underruns={} short_ms={:.1} rejected_writes={} restarts={}",
        counters.packets_received,
        counters.arrival_gaps,
        counters.max_arrival_gap_us as f64 / 1000.,
        counters.channel_dropped_full,
        counters.channel_dropped_stale,
        counters.stale_flushes,
        q.late, q.missing, q.skipped, d.concealed_blocks, d.underruns,
        d.underrun_frames as f64 / 48., d.rejected_writes, d.device_restarts,
    ).expect("writing to a String cannot fail");
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugged_in_media::audio::DeviceClockStats;

    #[test]
    fn arrival_gaps_and_partial_pulls_are_separate_and_clocks_stay_private() {
        let counters = AudioPlaybackTelemetry {
            packets_received: 25,
            arrival_gaps: 2,
            max_arrival_gap_us: 34_600,
            last_packet_us: 987_654_321,
            device: DeviceClockStats {
                last_pull_us: 987_654_322,
                last_underrun_us: 987_654_323,
                underruns: 1,
                underrun_frames: 120,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut text = String::new();
        append(&mut text, &counters);
        assert!(text.contains("packets=25 gaps=2 max_gap_ms=34.6"));
        assert!(text.contains("underruns=1 short_ms=2.5"));
        assert!(!text.contains("987654"));
    }
}
