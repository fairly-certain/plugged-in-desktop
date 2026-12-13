//! Numeric projection of an exact seat's flight recorder for the visible viewer benchmark.
use std::io::{BufRead, Read};
use std::time::Duration;

use plugged_in_protocol::{SeatRequest, SeatResponse};
use plugged_in_seat_client::{SeatClient, UnixSeatClient};
use serde_json::{Value, json};

pub(crate) fn export() -> Result<(), &'static str> {
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .take(257)
        .read_line(&mut line)
        .map_err(|_| "session_read")?;
    let id = line.trim();
    if id.is_empty() || line.len() > 256 || id.chars().any(char::is_control) {
        return Err("invalid_session");
    }
    let client = UnixSeatClient::default_user()
        .ok_or("no_seat")?
        .with_timeout(Duration::from_secs(5));
    let response = client
        .request(&SeatRequest::ExportTelemetry {
            session_id: Some(id.to_owned()),
        })
        .map_err(|_| "seat_export")?;
    let SeatResponse::Telemetry {
        session_id: Some(session),
        bundle_json,
    } = response
    else {
        return Err("no_telemetry");
    };
    if session != id {
        return Err("wrong_session");
    }
    let frames = project(&bundle_json)?;
    serde_json::to_writer(std::io::stdout().lock(), &frames).map_err(|_| "write_failed")
}

fn project(raw: &str) -> Result<Vec<Value>, &'static str> {
    let bundle: Value = serde_json::from_str(raw).map_err(|_| "invalid_bundle")?;
    let events = bundle["flight_recorder"]
        .as_array()
        .ok_or("missing_flight")?;
    let mut frames = Vec::new();
    for row in events {
        let event = &row["event"];
        if event["type"] != "frame_host" {
            continue;
        }
        let mut stages = json!({});
        for key in [
            "source_pts_to_dequeue",
            "dequeue_to_enc_in",
            "encode",
            "channel_queue",
            "quic_slice_tx",
        ] {
            if let Some(us) = row["stages_us"][key].as_u64() {
                stages[key] = json!(us);
            }
        }
        let frame_id = event["frame_id"].as_u64().ok_or("missing_frame")?;
        let source_pts_us = event["source_pts_us"].as_u64().ok_or("missing_pts")?;
        frames.push(json!({
            "event": {"type": "frame_host", "frame_id": frame_id, "source_pts_us": source_pts_us},
            "stages_us": stages,
        }));
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_frames_are_numeric_and_exclude_input_and_tags() {
        let raw = r#"{"flight_recorder":[{"event":{"type":"input_trace","key_code":42}},
        {"event":{"type":"frame_host","frame_id":3,"source_pts_us":4,"session":"secret"},
        "stages_us":{"encode":9,"secret":22},"tags":{"peer":"secret"}}]}"#;
        assert_eq!(
            project(raw).expect("frames"),
            vec![
                json!({"event":{"type":"frame_host","frame_id":3,"source_pts_us":4},"stages_us":{"encode":9}})
            ]
        );
        assert!(project(r#"{"flight_recorder":[{"event":{"type":"frame_host"}}]}"#).is_err());
    }
}
