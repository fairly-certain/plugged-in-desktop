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
    if d.hardware_output_latency_tenths_ms > 0 {
        write!(summary, " hw_out_ms={:.1}", d.hardware_output_latency_ms())
            .expect("writing to a String cannot fail");
    }
}

/// Hardware audio output latency below this threshold (e.g. wired speakers/DAC) never adds
/// artificial video presentation delay so interactive desktop latency stays minimal.
const LIPSYNC_THRESHOLD_MS: f64 = 25.0;
/// Nominal local display + compositor scanout latency subtracted from the audio path target.
const NOMINAL_VIDEO_SCANOUT_MS: f64 = 20.0;

/// Compute an optional viewer-side video presentation delay (in milliseconds) to align video
/// scanout with high-latency Bluetooth audio hardware (`hardware_output_latency_ms` + audio
/// reserve depth).
///
/// Returns `0` when disabled, when computer sound is not actively receiving, or when measured
/// hardware output latency is unknown or `<= 25 ms` (wired audio). Output is bounded to
/// `[0, max_delay_ms]`.
#[must_use]
pub fn compute_av_lipsync_delay_ms(
    enabled: bool,
    sound_receiving: bool,
    hw_output_latency_ms: f64,
    audio_reserve_ms: f64,
    max_delay_ms: u32,
) -> u32 {
    if !enabled
        || !sound_receiving
        || max_delay_ms == 0
        || !hw_output_latency_ms.is_finite()
        || hw_output_latency_ms <= LIPSYNC_THRESHOLD_MS
    {
        return 0;
    }
    let reserve = if audio_reserve_ms.is_finite() && audio_reserve_ms > 0.0 {
        audio_reserve_ms.min(100.0)
    } else {
        0.0
    };
    let target = (hw_output_latency_ms + reserve - NOMINAL_VIDEO_SCANOUT_MS).max(0.0);
    target.round().clamp(0.0, f64::from(max_delay_ms)) as u32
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
                hardware_output_latency_tenths_ms: 2090,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut text = String::new();
        append(&mut text, &counters);
        assert!(text.contains("packets=25 gaps=2 max_gap_ms=34.6"));
        assert!(text.contains("underruns=1 short_ms=2.5"));
        assert!(text.contains("hw_out_ms=209.0"));
        assert!(!text.contains("987654"));
    }

    #[test]
    fn av_lipsync_delay_stays_zero_when_off_or_wired_and_bounds_bluetooth() {
        assert_eq!(
            compute_av_lipsync_delay_ms(false, true, 209.0, 20.0, 250),
            0
        );
        assert_eq!(
            compute_av_lipsync_delay_ms(true, false, 209.0, 20.0, 250),
            0
        );
        assert_eq!(compute_av_lipsync_delay_ms(true, true, 12.5, 15.0, 250), 0);
        assert_eq!(
            compute_av_lipsync_delay_ms(true, true, f64::NAN, 15.0, 250),
            0
        );
        // WH-1000XM4 (209 ms HAL + 20 ms reserve - 20 ms video scanout = 209 ms).
        assert_eq!(
            compute_av_lipsync_delay_ms(true, true, 209.0, 20.0, 250),
            209
        );
        // Bounded by max_delay_ms.
        assert_eq!(
            compute_av_lipsync_delay_ms(true, true, 400.0, 40.0, 250),
            250
        );
    }
}
