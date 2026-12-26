//! Background Unix-socket worker for `io-fabric-client` inside `plugged-in-desktop`.
//!
//! Keeps all blocking socket RPCs off the Rune UI thread and pushes snapshots via
//! `AppHandle::update_if` only when daemon state actually changes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use plugged_in_desktop_io_fabric::{
    FabricClient, IoFabricAction, UnixFabricClient, default_socket_path, execute_action,
};
use rune::AppHandle;

use crate::state::ViewerState;

const POLL_INTERVAL: Duration = Duration::from_millis(1500);

enum WorkerMsg {
    Action(IoFabricAction),
    Stop,
}

/// Cloneable handle owned by `ViewerState` to dispatch actions and stop the worker cleanly.
#[derive(Clone, Debug)]
pub(crate) struct IoFabricWorkerHandle {
    tx: mpsc::Sender<WorkerMsg>,
    stop: Arc<AtomicBool>,
    socket_label: String,
}

impl IoFabricWorkerHandle {
    pub(crate) fn send(&self, action: IoFabricAction) {
        let _ = self.tx.send(WorkerMsg::Action(action));
    }

    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.tx.send(WorkerMsg::Stop);
    }

    pub(crate) fn socket_label(&self) -> &str {
        &self.socket_label
    }
}

/// Spawn one dedicated background thread polling `io-fabric.sock` and executing UI actions.
pub(crate) fn spawn(handle: AppHandle<ViewerState>) -> IoFabricWorkerHandle {
    let socket_label = default_socket_path()
        .map_or_else(|| "io-fabric.sock".to_owned(), |p| p.display().to_string());
    let (tx, rx) = mpsc::channel::<WorkerMsg>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let label_bg = socket_label.clone();

    let _ = std::thread::Builder::new()
        .name("plugged-in-io-fabric".into())
        .spawn(move || {
            let client = UnixFabricClient::default_user()
                .map(|c| c.with_timeout(Duration::from_millis(1200)));
            let mut initialized = false;
            let mut deferred = std::collections::VecDeque::new();

            while !stop_bg.load(Ordering::Acquire) {
                let pending = if let Some(next) = deferred.pop_front() {
                    Some(next)
                } else if initialized {
                    match rx.recv_timeout(POLL_INTERVAL) {
                        Ok(WorkerMsg::Action(action)) => Some(action),
                        Ok(WorkerMsg::Stop) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                    }
                } else {
                    initialized = true;
                    None
                };
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }

                let Some(client) = &client else {
                    let label = label_bg.clone();
                    handle.update_if(move |s, _| {
                        let msg = "Unable to resolve user socket path (HOME unset).".to_owned();
                        if s.io_fabric.error.as_deref() == Some(msg.as_str()) {
                            return false;
                        }
                        s.io_fabric.socket_label = label;
                        s.io_fabric.status = None;
                        s.io_fabric.error = Some(msg);
                        s.io_fabric.busy = false;
                        true
                    });
                    continue;
                };

                if let Some(mut action) = pending {
                    // Coalesce consecutive queued FocusPeer actions to the latest target (bounded
                    // and stopping at the first non-focus action so ordering with ConnectTrusted /
                    // DisconnectPeer / Shutdown is strictly preserved).
                    if matches!(action, IoFabricAction::FocusPeer(_)) {
                        for _ in 0..64 {
                            match rx.try_recv() {
                                Ok(WorkerMsg::Action(newer))
                                    if matches!(newer, IoFabricAction::FocusPeer(_)) =>
                                {
                                    action = newer;
                                }
                                Ok(WorkerMsg::Action(other)) => {
                                    deferred.push_back(other);
                                    break;
                                }
                                Ok(WorkerMsg::Stop) => {
                                    stop_bg.store(true, Ordering::Release);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                    }
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let was_focus = matches!(action, IoFabricAction::FocusPeer(_));
                    let result = execute_action(client, &action);
                    let label = label_bg.clone();
                    handle.update_if(move |s, _| {
                        let mut changed = false;
                        if s.io_fabric.socket_label != label {
                            s.io_fabric.socket_label = label;
                            changed = true;
                        }
                        if s.io_fabric.busy {
                            s.io_fabric.busy = false;
                            changed = true;
                        }
                        match result {
                            Ok((status, note)) => {
                                if s.io_fabric.status.as_ref() != Some(&status) {
                                    s.io_fabric.status = Some(status);
                                    changed = true;
                                }
                                if s.io_fabric.error.take().is_some() {
                                    changed = true;
                                }
                                if s.io_fabric.last_action != note {
                                    s.io_fabric.last_action = note;
                                    changed = true;
                                }
                            }
                            Err(err) => {
                                if was_focus {
                                    s.io_fabric_last_synced_focus = None;
                                }
                                if s.io_fabric.error.as_deref() != Some(err.as_str()) {
                                    s.io_fabric.error = Some(err);
                                    changed = true;
                                }
                            }
                        }
                        changed
                    });
                    continue;
                }

                // Periodic poll: update UI only if status or error actually changed.
                match client.status() {
                    Ok(status) => {
                        let label = label_bg.clone();
                        handle.update_if(move |s, _| {
                            if s.io_fabric.status.as_ref() == Some(&status)
                                && s.io_fabric.error.is_none()
                            {
                                return false;
                            }
                            s.io_fabric.socket_label = label;
                            s.io_fabric.status = Some(status);
                            s.io_fabric.error = None;
                            s.io_fabric.busy = false;
                            true
                        });
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        let label = label_bg.clone();
                        handle.update_if(move |s, _| {
                            if s.io_fabric.status.is_none()
                                && s.io_fabric.error.as_deref() == Some(msg.as_str())
                            {
                                return false;
                            }
                            s.io_fabric.socket_label = label;
                            s.io_fabric.status = None;
                            s.io_fabric.error = Some(msg);
                            s.io_fabric.busy = false;
                            true
                        });
                    }
                }
            }
        });

    IoFabricWorkerHandle {
        tx,
        stop,
        socket_label,
    }
}
