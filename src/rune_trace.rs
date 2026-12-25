//! Opt-in Rune Chrome Trace Event JSON recorder (`--rune-trace-out <path.json>`).
//!
//! Zero cost when disabled: nothing in this module is constructed or registered on the Rune
//! window unless `--rune-trace-out` is passed.

use std::fmt;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rune::{FrameGate, FrameObservation};
use rune_perf_monitor::{ChromeTraceExport, ChromeTraceRecorder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RuneTraceStats {
    pub(crate) events: usize,
    pub(crate) dropped: u64,
    pub(crate) unmatched_gpu_times: u64,
}

/// Write a captured [`ChromeTraceExport`] as Chrome Trace Event JSON (`{"traceEvents":[...]}`),
/// creating missing parent directories first.
pub(crate) fn write_chrome_trace_export(
    path: &Path,
    export: &ChromeTraceExport,
) -> Result<RuneTraceStats, String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "create parent directory '{}' for rune trace: {err}",
                parent.display()
            )
        })?;
    }
    let file = File::create(path)
        .map_err(|err| format!("create rune trace file '{}': {err}", path.display()))?;
    let mut writer = BufWriter::new(file);
    export
        .write_json(&mut writer)
        .map_err(|err| format!("write rune trace JSON to '{}': {err}", path.display()))?;
    writer
        .flush()
        .map_err(|err| format!("flush rune trace file '{}': {err}", path.display()))?;
    Ok(RuneTraceStats {
        events: export.event_count(),
        dropped: export.dropped_events(),
        unmatched_gpu_times: export.unmatched_gpu_times(),
    })
}

struct Inner {
    path: PathBuf,
    process_name: &'static str,
    gate: FrameGate,
    recorder: Mutex<Option<ChromeTraceRecorder>>,
}

/// Shared handle attaching an opt-in [`ChromeTraceRecorder`] to the live Rune window and
/// flushing it exactly once on exit.
#[derive(Clone)]
pub(crate) struct RuneTraceHandle {
    inner: Arc<Inner>,
}

impl fmt::Debug for RuneTraceHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuneTraceHandle")
            .field("path", &self.inner.path)
            .field("process_name", &self.inner.process_name)
            .finish()
    }
}

impl RuneTraceHandle {
    pub(crate) fn new(path: PathBuf, process_name: &'static str) -> Self {
        let mut recorder = ChromeTraceRecorder::with_default_capacity();
        recorder.set_recording(true);
        Self {
            inner: Arc::new(Inner {
                path,
                process_name,
                gate: FrameGate::new(true),
                recorder: Mutex::new(Some(recorder)),
            }),
        }
    }

    pub(crate) fn gate(&self) -> FrameGate {
        self.inner.gate.clone()
    }

    pub(crate) fn observe(&self, event: FrameObservation<'_>) {
        if let Ok(mut guard) = self.inner.recorder.lock()
            && let Some(recorder) = guard.as_mut()
        {
            recorder.observe(event);
        }
    }

    /// Take the recorder, stop capture, and write the trace JSON to disk.
    /// Calling this more than once is a no-op returning `None`.
    pub(crate) fn flush_once(&self) -> Option<Result<RuneTraceStats, String>> {
        self.inner.gate.set_enabled(false);
        let mut recorder = match self.inner.recorder.lock() {
            Ok(mut guard) => guard.take()?,
            Err(poisoned) => poisoned.into_inner().take()?,
        };
        recorder.set_recording(false);
        let export = recorder
            .snapshot()
            .with_process_name(self.inner.process_name)
            .with_counters(true);
        Some(write_chrome_trace_export(&self.inner.path, &export))
    }

    pub(crate) fn flush_to_stderr(&self) {
        if let Some(result) = self.flush_once() {
            match result {
                Ok(stats) => {
                    eprintln!(
                        "Wrote Rune trace ({} events, {} dropped, {} unmatched GPU) to {}",
                        stats.events,
                        stats.dropped,
                        stats.unmatched_gpu_times,
                        self.inner.path.display()
                    );
                }
                Err(err) => {
                    eprintln!("Error: {err}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "plugged-in-desktop-rune-trace-{}-{}-{id}",
                label,
                std::process::id()
            ));
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn write_chrome_trace_export_creates_parents_and_writes_valid_json() {
        let dir = TempDirGuard::new("export");
        let out_path = dir.path.join("nested").join("rune.trace.json");

        let mut recorder = ChromeTraceRecorder::new(64);
        recorder.set_recording(true);
        let export = recorder.snapshot().with_process_name("plugged-in-desktop");

        let stats = write_chrome_trace_export(&out_path, &export).expect("write rune trace");
        assert_eq!(stats.events, 0);
        assert_eq!(stats.dropped, 0);

        let raw = fs::read_to_string(&out_path).expect("read written rune trace");
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).expect("parse chrome trace JSON");
        let events = parsed
            .get("traceEvents")
            .and_then(serde_json::Value::as_array)
            .expect("traceEvents array");
        assert!(
            !events.is_empty(),
            "expected process/thread metadata events"
        );
        assert!(
            events.iter().any(|ev| {
                ev.get("name").and_then(serde_json::Value::as_str) == Some("process_name")
                    && ev
                        .get("args")
                        .and_then(|a| a.get("name"))
                        .and_then(serde_json::Value::as_str)
                        == Some("plugged-in-desktop")
            }),
            "expected process_name metadata event in {events:?}"
        );
    }

    #[test]
    fn flush_once_writes_file_only_once() {
        let dir = TempDirGuard::new("flush-once");
        let out_path = dir.path.join("trace.json");
        let handle = RuneTraceHandle::new(out_path.clone(), "plugged-in-desktop");

        assert!(handle.gate().enabled());
        let first = handle.flush_once().expect("first flush writes");
        assert!(first.is_ok(), "unexpected error: {first:?}");
        assert!(!handle.gate().enabled());
        assert!(handle.flush_once().is_none(), "second flush must be no-op");

        let raw = fs::read_to_string(&out_path).expect("trace exists");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert!(
            parsed
                .get("traceEvents")
                .and_then(serde_json::Value::as_array)
                .is_some()
        );
    }
}
