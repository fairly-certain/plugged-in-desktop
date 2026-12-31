//! Background Unix-socket worker for `io-fabric-client` inside `plugged-in-desktop`.
//!
//! Keeps all blocking socket RPCs off the Rune UI thread and pushes snapshots via
//! `AppHandle::update_if` only when daemon state actually changes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use plugged_in_desktop_io_fabric::{
    FabricClient, IoFabricAction, IoFabricQueue, IoFabricTask, UnixFabricClient,
    default_socket_label, execute_action,
};
use rune::AppHandle;

use crate::state::ViewerState;

const POLL_INTERVAL: Duration = Duration::from_millis(1500);
const UNAVAILABLE_SOCKET_MSG: &str = "Unable to resolve user socket path (HOME unset).";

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

fn drain_available_actions(
    queue: &mut IoFabricQueue,
    rx: &mpsc::Receiver<WorkerMsg>,
    stop: &AtomicBool,
) {
    while !queue.is_full() {
        match rx.try_recv() {
            Ok(WorkerMsg::Action(action)) => {
                let _ = queue.enqueue_action(action);
            }
            Ok(WorkerMsg::Stop) => {
                stop.store(true, Ordering::Release);
                break;
            }
            Err(_) => break,
        }
    }
}

fn next_task(
    queue: &mut IoFabricQueue,
    rx: &mpsc::Receiver<WorkerMsg>,
    stop: &AtomicBool,
) -> Option<IoFabricTask> {
    drain_available_actions(queue, rx, stop);
    queue.take_next()
}

/// Spawn one dedicated background thread polling `io-fabric.sock` and executing UI actions.
pub(crate) fn spawn(handle: AppHandle<ViewerState>) -> IoFabricWorkerHandle {
    let socket_label = default_socket_label();
    let (tx, rx) = mpsc::channel::<WorkerMsg>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let label_bg = socket_label.clone();

    #[expect(
        clippy::disallowed_methods,
        reason = "home(io_fabric_worker::spawn): `plugged-in-io-fabric` poll loop with an Arc<AtomicBool> stop latch"
    )]
    let _ = std::thread::Builder::new()
        .name("plugged-in-io-fabric".into())
        .spawn(move || {
            let client = UnixFabricClient::default_user()
                .map(|c| c.with_timeout(Duration::from_millis(1200)));
            let mut initialized = false;
            let mut queue = IoFabricQueue::new();

            while !stop_bg.load(Ordering::Acquire) {
                if !initialized {
                    initialized = true;
                    let _ = queue.enqueue_poll();
                } else if queue.is_empty() {
                    match rx.recv_timeout(POLL_INTERVAL) {
                        Ok(WorkerMsg::Action(action)) => {
                            let _ = queue.enqueue_action(action);
                            drain_available_actions(&mut queue, &rx, &stop_bg);
                        }
                        Ok(WorkerMsg::Stop) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let _ = queue.enqueue_poll();
                        }
                    }
                }
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }

                let Some(client) = &client else {
                    let label = label_bg.clone();
                    handle.update_if(move |s, _| {
                        s.io_fabric
                            .apply_poll_result(label, Err(UNAVAILABLE_SOCKET_MSG.to_owned()))
                    });
                    let _ = next_task(&mut queue, &rx, &stop_bg);
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                };

                let Some(task) = next_task(&mut queue, &rx, &stop_bg) else {
                    continue;
                };
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                match task {
                    IoFabricTask::Poll => {
                        let label = label_bg.clone();
                        let result = client.status().map_err(|e| e.to_string());
                        handle.update_if(move |s, _| s.io_fabric.apply_poll_result(label, result));
                    }
                    IoFabricTask::Action(action) => {
                        let was_focus = matches!(action, IoFabricAction::FocusPeer(_));
                        let result = execute_action(client, &action);
                        let failed_focus = was_focus && result.is_err();
                        let label = label_bg.clone();
                        handle.update_if(move |s, _| {
                            let changed = s.io_fabric.apply_action_result(label, was_focus, result);
                            if failed_focus {
                                s.io_fabric_last_synced_focus.clear();
                            }
                            changed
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

#[cfg(test)]
mod tests {
    use super::*;
    use plugged_in_desktop_io_fabric::PeerId;

    fn peer(name: &str) -> PeerId {
        PeerId::new(name).expect("valid peer id")
    }

    #[test]
    fn focus_b_arriving_during_refresh_replaces_queued_focus_a() {
        let (tx, rx) = mpsc::channel();
        let stop = AtomicBool::new(false);
        let mut queue = IoFabricQueue::new();

        tx.send(WorkerMsg::Action(IoFabricAction::RefreshDevices))
            .expect("send refresh");
        tx.send(WorkerMsg::Action(IoFabricAction::FocusPeer(peer("a"))))
            .expect("send focus a");
        assert_eq!(
            next_task(&mut queue, &rx, &stop),
            Some(IoFabricTask::Action(IoFabricAction::RefreshDevices))
        );

        // Refresh is executing while FocusPeer(A) is still queued; FocusPeer(B) arrives before A
        // dispatches, so it must coalesce with A and replace it.
        tx.send(WorkerMsg::Action(IoFabricAction::FocusPeer(peer("b"))))
            .expect("send focus b");
        assert_eq!(
            next_task(&mut queue, &rx, &stop),
            Some(IoFabricTask::Action(IoFabricAction::FocusPeer(peer("b"))))
        );
        assert_eq!(next_task(&mut queue, &rx, &stop), None);
    }
}
