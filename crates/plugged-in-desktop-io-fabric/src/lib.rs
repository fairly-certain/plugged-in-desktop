//! Shared zero-unsafe Rune UI panel and state model for `io-fabric` peripheral routing,
//! embedded by both `plugged-in-desktop` and `somewhere-desktop`.

#![forbid(unsafe_code)]

mod coexistence;
mod focus;
mod peer_card;
mod queue;

pub use coexistence::{ScreenShareAudioCoordinator, resolve_connected_audio_peer_id};
pub use focus::{FocusSync, FocusSyncTarget, resolve_focus_peer_id};
pub use io_fabric_client::{
    ClientError, FabricClient, FakeFabricClient, UnixFabricClient, default_socket_path,
};
pub use io_fabric_protocol::{
    DaemonStatus, EndpointDescriptor, EndpointDirection, EndpointId, EndpointKind,
    PeerAudioSuspension, PeerId, PeerLinkSnapshot, PeerLinkSpec, PeerLinkState, TrustedPeerRecord,
};
pub use queue::{IO_FABRIC_QUEUE_CAP, IoFabricQueue, IoFabricTask};

use peer_card::{
    body_font, endpoint_row, endpoint_row_with_action, mono_font, peer_card, pill, section_font,
    status_colors, title_font,
};
use rune::{El, LiveRegion, col, row, text};
use rune_kit::{Button, ButtonVariant, Kit};

/// Human-readable label for the default user `io-fabric` Unix socket.
///
/// Falls back to `"io-fabric.sock"` when the user socket path cannot be resolved.
#[must_use]
pub fn default_socket_label() -> String {
    default_socket_path().map_or_else(|| "io-fabric.sock".to_owned(), |p| p.display().to_string())
}

/// Pure UI state snapshot for the shared I/O Routing panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IoFabricPanelState {
    pub status: Option<DaemonStatus>,
    pub error: Option<String>,
    pub busy: bool,
    pub last_action: Option<String>,
    pub socket_label: String,
    pub preferred_out_device: Option<String>,
    pub preferred_mic_device: Option<String>,
    pub preferred_system_audio_target: Option<String>,
    pub bidirectional: bool,
    pub adaptive: bool,
    pub fec: bool,
    pub follow_mouse_focus: bool,
}

impl Default for IoFabricPanelState {
    fn default() -> Self {
        Self {
            status: None,
            error: None,
            busy: false,
            last_action: None,
            socket_label: default_socket_label(),
            preferred_out_device: None,
            preferred_mic_device: None,
            preferred_system_audio_target: None,
            bidirectional: false,
            adaptive: true,
            fec: false,
            follow_mouse_focus: false,
        }
    }
}

impl IoFabricPanelState {
    /// Deterministic multi-device desk fixture for headless `--snap` scenes and UI tests.
    #[must_use]
    pub fn sample_desk() -> Self {
        let client = FakeFabricClient::sample_desk();
        Self {
            status: client.status().ok(),
            socket_label: "fixture://io-fabric.sock".to_owned(),
            ..Self::default()
        }
    }

    /// Apply a pure local UI action without contacting the daemon.
    ///
    /// Returns `true` when `action` was handled locally, or `false` when it requires a daemon RPC.
    pub fn apply_local_ui_action(&mut self, action: &IoFabricAction) -> bool {
        match action {
            IoFabricAction::SelectLocalEndpoint { kind, label } => {
                match kind {
                    EndpointKind::AudioOut => {
                        if self.preferred_out_device.as_deref() == Some(label.as_str()) {
                            self.preferred_out_device = None;
                            self.last_action = Some(format!("Cleared preferred output: {label}"));
                        } else {
                            self.preferred_out_device = Some(label.clone());
                            self.last_action = Some(format!("Preferred output: {label}"));
                        }
                    }
                    EndpointKind::AudioIn => {
                        if self.preferred_mic_device.as_deref() == Some(label.as_str()) {
                            self.preferred_mic_device = None;
                            self.last_action = Some(format!("Cleared preferred mic: {label}"));
                        } else {
                            self.preferred_mic_device = Some(label.clone());
                            self.last_action = Some(format!("Preferred mic: {label}"));
                        }
                    }
                    _ => {}
                }
                true
            }
            IoFabricAction::ToggleBidirectional => {
                self.bidirectional = !self.bidirectional;
                self.last_action = Some(format!(
                    "Bidirectional {}",
                    if self.bidirectional { "on" } else { "off" }
                ));
                true
            }
            IoFabricAction::ToggleAdaptive => {
                self.adaptive = !self.adaptive;
                self.last_action = Some(format!(
                    "Adaptive {}",
                    if self.adaptive { "on" } else { "off" }
                ));
                true
            }
            IoFabricAction::ToggleFec => {
                self.fec = !self.fec;
                self.last_action = Some(format!("FEC {}", if self.fec { "on" } else { "off" }));
                true
            }
            IoFabricAction::ToggleFollowMouseFocus => {
                self.follow_mouse_focus = !self.follow_mouse_focus;
                self.last_action = Some(format!(
                    "Follow mouse focus {}",
                    if self.follow_mouse_focus { "on" } else { "off" }
                ));
                true
            }
            IoFabricAction::RefreshDevices
            | IoFabricAction::FocusPeer(_)
            | IoFabricAction::SetTrackGain { .. }
            | IoFabricAction::DisconnectPeer(_)
            | IoFabricAction::ConnectTrusted { .. } => false,
        }
    }

    /// Apply a background status-poll outcome and report whether visible state changed.
    ///
    /// Updates `socket_label`, `status`, `error`, and clears `busy`. Returns `false` when the
    /// snapshot is identical to the current state so hosts can skip a UI update.
    pub fn apply_poll_result(
        &mut self,
        socket_label: String,
        result: Result<DaemonStatus, String>,
    ) -> bool {
        let mut changed = false;
        if self.socket_label != socket_label {
            self.socket_label = socket_label;
            changed = true;
        }
        if self.busy {
            self.busy = false;
            changed = true;
        }
        match result {
            Ok(status) => {
                if self.status.as_ref() != Some(&status) {
                    self.status = Some(status);
                    changed = true;
                }
                if self.error.take().is_some() {
                    changed = true;
                }
            }
            Err(err) => {
                if self.status.take().is_some() {
                    changed = true;
                }
                if self.error.as_deref() != Some(err.as_str()) {
                    self.error = Some(err);
                    changed = true;
                }
            }
        }
        changed
    }

    /// Apply a background action outcome and report whether visible state changed.
    ///
    /// Updates `socket_label`, clears `busy`, and applies the status/note or error diff. When a
    /// focus action fails, callers must clear their focus latch (`FocusSync::clear`) separately.
    pub fn apply_action_result(
        &mut self,
        socket_label: String,
        _was_focus: bool,
        result: Result<(DaemonStatus, Option<String>), String>,
    ) -> bool {
        let mut changed = false;
        if self.socket_label != socket_label {
            self.socket_label = socket_label;
            changed = true;
        }
        if self.busy {
            self.busy = false;
            changed = true;
        }
        match result {
            Ok((status, note)) => {
                if self.status.as_ref() != Some(&status) {
                    self.status = Some(status);
                    changed = true;
                }
                if self.error.take().is_some() {
                    changed = true;
                }
                if self.last_action != note {
                    self.last_action = note;
                    changed = true;
                }
            }
            Err(err) => {
                // `_was_focus` is part of the contract so hosts can clear their focus latch; the
                // panel state itself only tracks the visible error diff.
                if self.error.as_deref() != Some(err.as_str()) {
                    self.error = Some(err);
                    changed = true;
                }
            }
        }
        changed
    }

    /// Apply an in-memory action against a [`FakeFabricClient`] (used in headless preview scenes).
    pub fn apply_preview_action(&mut self, action: &IoFabricAction) {
        if self.apply_local_ui_action(action) {
            return;
        }
        let Some(current) = self.status.clone() else {
            return;
        };
        let fake = FakeFabricClient::new(current);
        let outcome = execute_action(&fake, action);
        match outcome {
            Ok((next_status, note)) => {
                self.status = Some(next_status);
                self.error = None;
                self.last_action = note;
            }
            Err(err) => {
                self.error = Some(err);
            }
        }
    }
}

/// Typed user action emitted by [`io_routing_panel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IoFabricAction {
    RefreshDevices,
    FocusPeer(PeerId),
    SetTrackGain {
        peer_id: PeerId,
        gain_tenths_db: i16,
    },
    DisconnectPeer(PeerId),
    ConnectTrusted {
        label: String,
        addr: String,
        fingerprint: String,
        out_device: Option<String>,
        mic_device: Option<String>,
        system_audio_target: Option<String>,
        bidirectional: bool,
        adaptive: bool,
        fec: bool,
    },
    SelectLocalEndpoint {
        kind: EndpointKind,
        label: String,
    },
    ToggleBidirectional,
    ToggleAdaptive,
    ToggleFec,
    ToggleFollowMouseFocus,
}

/// Execute an [`IoFabricAction`] against any [`FabricClient`] and return the refreshed [`DaemonStatus`].
pub fn execute_action(
    client: &dyn FabricClient,
    action: &IoFabricAction,
) -> Result<(DaemonStatus, Option<String>), String> {
    match action {
        IoFabricAction::RefreshDevices => {
            let status = client.refresh_devices().map_err(|e| e.to_string())?;
            Ok((status, Some("Devices refreshed".to_owned())))
        }
        IoFabricAction::FocusPeer(peer_id) => {
            let msg = client
                .focus_peer(peer_id.clone())
                .map_err(|e| e.to_string())?;
            let status = client.status().map_err(|e| e.to_string())?;
            Ok((status, Some(msg)))
        }
        IoFabricAction::SetTrackGain {
            peer_id,
            gain_tenths_db,
        } => {
            let msg = client
                .set_track_gain(peer_id.clone(), *gain_tenths_db)
                .map_err(|e| e.to_string())?;
            let status = client.status().map_err(|e| e.to_string())?;
            Ok((status, Some(msg)))
        }
        IoFabricAction::DisconnectPeer(peer_id) => {
            let msg = client
                .disconnect_peer(peer_id.clone())
                .map_err(|e| e.to_string())?;
            let status = client.status().map_err(|e| e.to_string())?;
            Ok((status, Some(msg)))
        }
        IoFabricAction::ConnectTrusted {
            label,
            addr,
            fingerprint,
            out_device,
            mic_device,
            system_audio_target,
            bidirectional,
            adaptive,
            fec,
        } => {
            let peer_id = PeerId::new(label.clone()).map_err(|e| e.to_string())?;
            let spec = PeerLinkSpec {
                peer_id,
                addr: addr.clone(),
                pin: Some(fingerprint.clone()),
                capture_system_audio: *bidirectional || cfg!(target_os = "linux"),
                system_audio_target: system_audio_target.clone(),
                send_mic: *bidirectional || cfg!(target_os = "macos"),
                mic_device: mic_device.clone(),
                play_remote_audio: *bidirectional || cfg!(target_os = "macos"),
                out_device: out_device.clone(),
                virtual_mic: *bidirectional || cfg!(target_os = "linux"),
                virtual_headphones: false,
                reported_latency_ms: 0,
                gain_tenths_db: 0,
                dtx: true,
                codec: None,
                fec: *fec,
                adaptive: *adaptive,
            };
            let msg = client.connect_peer(spec).map_err(|e| e.to_string())?;
            let status = client.status().map_err(|e| e.to_string())?;
            Ok((status, Some(msg)))
        }
        IoFabricAction::SelectLocalEndpoint { .. }
        | IoFabricAction::ToggleBidirectional
        | IoFabricAction::ToggleAdaptive
        | IoFabricAction::ToggleFec
        | IoFabricAction::ToggleFollowMouseFocus => {
            let status = client.status().map_err(|e| e.to_string())?;
            Ok((status, None))
        }
    }
}

/// Format an arbitrary [`EndpointKind`] into a crisp, human-readable label.
#[must_use]
pub fn endpoint_kind_label(kind: &EndpointKind) -> String {
    match kind {
        EndpointKind::AudioOut => "Output".to_owned(),
        EndpointKind::AudioIn => "Mic".to_owned(),
        EndpointKind::Camera => "Camera".to_owned(),
        EndpointKind::HidPointer => "Pointer".to_owned(),
        EndpointKind::HidKeyboard => "Keyboard".to_owned(),
        EndpointKind::HidTouchpad => "Touchpad".to_owned(),
        EndpointKind::Clipboard => "Clipboard".to_owned(),
        EndpointKind::VirtualFs => "Virtual FS".to_owned(),
        EndpointKind::Midi2 => "MIDI 2.0".to_owned(),
        EndpointKind::BiometricAuth => "Biometric".to_owned(),
        EndpointKind::BluetoothActuator => "Bluetooth".to_owned(),
        EndpointKind::UsbGadgetBridge => "USB-C Bridge".to_owned(),
        EndpointKind::SemanticTap => "Semantic Tap".to_owned(),
        EndpointKind::Custom(name) => name.clone(),
    }
}

/// Format a single endpoint's technical summary without assuming fixed device counts or roles.
#[must_use]
pub fn format_endpoint_summary(ep: &EndpointDescriptor) -> String {
    let dir = match ep.direction {
        EndpointDirection::Source => "src",
        EndpointDirection::Sink => "sink",
        EndpointDirection::Duplex => "duplex",
    };
    let mut parts = vec![format!("{} ({dir})", endpoint_kind_label(&ep.kind))];
    if let Some(fmt) = ep.audio_format {
        parts.push(format!("{} Hz · {} ch", fmt.sample_rate_hz, fmt.channels));
    }
    if ep.supports_virtual_injection {
        parts.push("virtual".to_owned());
    }
    if ep.is_default {
        parts.push("default".to_owned());
    }
    if !ep.tags.is_empty() {
        parts.push(ep.tags.join(", "));
    }
    parts.join(" · ")
}

fn toggle_button<S, F>(
    label: &'static str,
    active: bool,
    key: &'static str,
    action: IoFabricAction,
    k: &'static Kit,
    on_action: F,
) -> El
where
    S: 'static,
    F: Fn(&mut S, IoFabricAction) + Clone + 'static,
{
    Button::new(label)
        .variant(if active {
            ButtonVariant::Contrast
        } else {
            ButtonVariant::Neutral
        })
        .on_press(move |s: &mut S| on_action(s, action.clone()))
        .build(k)
        .key(key)
}

/// Render the shared non-dogmatic **I/O Routing** Rune card for any host app state `S`.
pub fn io_routing_panel<S, F>(state: &IoFabricPanelState, dark: bool, on_action: F) -> El
where
    S: 'static,
    F: Fn(&mut S, IoFabricAction) + Clone + 'static,
{
    let k = rune_theme_opencode::kit(dark);
    let title_font = title_font(k);
    let section_font = section_font(k);
    let body_font = body_font(k);
    let mono_font = mono_font(k);

    let (daemon_label, daemon_colors) = if state.status.is_some() {
        ("Daemon live", status_colors(dark, k.c.success))
    } else if state.busy {
        ("Checking daemon", status_colors(dark, k.c.info))
    } else {
        ("Daemon offline", status_colors(dark, k.c.warning))
    };

    let on_refresh = on_action.clone();
    let header = row()
        .w_full()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap(8.0)
        .child(
            row()
                .items_center()
                .gap(8.0)
                .flex_wrap()
                .child(
                    text("I/O Routing")
                        .font(title_font)
                        .color(k.c.text_base)
                        .role("heading")
                        .level(2),
                )
                .child(pill(daemon_label, daemon_colors.fg, daemon_colors.bg, k)),
        )
        .child(
            Button::new("Refresh devices")
                .variant(ButtonVariant::Neutral)
                .disabled(state.busy)
                .on_press(move |s: &mut S| on_refresh(s, IoFabricAction::RefreshDevices))
                .build(k)
                .key("io-fabric-refresh"),
        );

    let mut card = col()
        .key("io-fabric-routing-card")
        .w_full()
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_muted)
        .radius(8.0)
        .padding(12.0)
        .gap(10.0)
        .child(header);

    if let Some(note) = &state.last_action {
        card = card.child(
            text(note.clone())
                .font(mono_font)
                .color(k.c.text_muted)
                .role("status")
                .live_region(LiveRegion::Polite)
                .wrap()
                .w_full(),
        );
    }

    if let Some(err) = &state.error {
        let warn = status_colors(dark, k.c.warning);
        card = card.child(
            col()
                .w_full()
                .fill(warn.bg)
                .radius(6.0)
                .padding(8.0)
                .gap(4.0)
                .child(
                    text(err.clone())
                        .font(body_font)
                        .color(warn.fg)
                        .role("status")
                        .live_region(LiveRegion::Polite)
                        .wrap()
                        .w_full(),
                )
                .child(
                    text(format!(
                        "Start the single-owner daemon with `io-fabric daemon` (socket: {}).",
                        if state.socket_label.is_empty() {
                            "io-fabric.sock"
                        } else {
                            &state.socket_label
                        }
                    ))
                    .font(mono_font)
                    .color(k.c.text_muted)
                    .wrap()
                    .w_full(),
                ),
        );
    }

    let Some(status) = &state.status else {
        if state.error.is_none() {
            card = card.child(
                text("No local io-fabric daemon detected yet. Start `io-fabric daemon` to share microphones, headphones, cameras, and arbitrary endpoints across your machines.")
                    .font(body_font)
                    .color(k.c.text_muted)
                    .wrap()
                    .w_full(),
            );
        }
        return card;
    };

    if !status.active_call_clients.is_empty() {
        let warn = status_colors(dark, k.c.warning);
        card = card.child(
            col()
                .key("io-fabric-active-call-banner")
                .w_full()
                .fill(warn.bg)
                .radius(6.0)
                .padding(8.0)
                .child(
                    text(format!(
                        "Active call pinned: {}",
                        status.active_call_clients.join(", ")
                    ))
                    .font(body_font)
                    .color(warn.fg)
                    .role("status")
                    .live_region(LiveRegion::Polite)
                    .wrap()
                    .w_full(),
                ),
        );
    }

    let fp_short = &status.local_fingerprint[..status.local_fingerprint.len().min(16)];
    card = card.child(
        text(format!(
            "Local {} ({:?}) · QUIC {} · ML-DSA-65 {}… · Focus: {}",
            status.local_manifest.peer_id,
            status.local_manifest.os,
            status.listen_addr,
            fp_short,
            status.focused_peer
        ))
        .font(mono_font)
        .color(k.c.text_muted)
        .wrap()
        .w_full(),
    );

    let toggles = row()
        .key("io-fabric-link-toggles")
        .w_full()
        .gap(6.0)
        .flex_wrap()
        .child(toggle_button(
            "Follow mouse focus",
            state.follow_mouse_focus,
            "io-fabric-toggle-follow-focus",
            IoFabricAction::ToggleFollowMouseFocus,
            k,
            on_action.clone(),
        ))
        .child(toggle_button(
            "Bidirectional",
            state.bidirectional,
            "io-fabric-toggle-bidirectional",
            IoFabricAction::ToggleBidirectional,
            k,
            on_action.clone(),
        ))
        .child(toggle_button(
            "Adaptive",
            state.adaptive,
            "io-fabric-toggle-adaptive",
            IoFabricAction::ToggleAdaptive,
            k,
            on_action.clone(),
        ))
        .child(toggle_button(
            "FEC",
            state.fec,
            "io-fabric-toggle-fec",
            IoFabricAction::ToggleFec,
            k,
            on_action.clone(),
        ));
    card = card.child(toggles);

    // Local devices list (arbitrary count & kinds).
    let mut local_col = col().w_full().gap(6.0).child(
        text(format!(
            "This machine ({} endpoint{})",
            status.local_manifest.endpoints.len(),
            if status.local_manifest.endpoints.len() == 1 {
                ""
            } else {
                "s"
            }
        ))
        .font(section_font)
        .color(k.c.text_base),
    );
    if status.local_manifest.endpoints.is_empty() {
        local_col = local_col.child(
            text("No local I/O endpoints discovered.")
                .font(body_font)
                .color(k.c.text_muted),
        );
    } else {
        for ep in &status.local_manifest.endpoints {
            let picker = match &ep.kind {
                EndpointKind::AudioOut | EndpointKind::AudioIn => {
                    let selected = match &ep.kind {
                        EndpointKind::AudioOut => {
                            state.preferred_out_device.as_deref() == Some(ep.label.as_str())
                        }
                        EndpointKind::AudioIn => {
                            state.preferred_mic_device.as_deref() == Some(ep.label.as_str())
                        }
                        _ => false,
                    };
                    let on_select = on_action.clone();
                    let kind = ep.kind.clone();
                    let label = ep.label.clone();
                    let key = format!("io-fabric-select-{}", ep.id);
                    Some(
                        Button::new(if selected { "Preferred" } else { "Use" })
                            .variant(if selected {
                                ButtonVariant::Contrast
                            } else {
                                ButtonVariant::Neutral
                            })
                            .on_press(move |s: &mut S| {
                                on_select(
                                    s,
                                    IoFabricAction::SelectLocalEndpoint {
                                        kind: kind.clone(),
                                        label: label.clone(),
                                    },
                                );
                            })
                            .build(k)
                            .key(key),
                    )
                }
                _ => None,
            };
            local_col = local_col.child(if picker.is_some() {
                endpoint_row_with_action(ep, dark, k, picker)
            } else {
                endpoint_row(ep, dark, k)
            });
        }
    }
    card = card.child(local_col);

    // Live connected/supervised peers.
    let mut peers_col = col().w_full().gap(8.0).child(
        text(format!("Connected peers ({})", status.peers.len()))
            .font(section_font)
            .color(k.c.text_base),
    );

    if status.peers.is_empty() {
        peers_col = peers_col.child(
            text("No active peer audio/I/O links yet.")
                .font(body_font)
                .color(k.c.text_muted),
        );
    } else {
        for peer in &status.peers {
            peers_col = peers_col.child(peer_card(peer, status, dark, k, on_action.clone()));
        }
    }
    card = card.child(peers_col);

    // Trusted peers not currently connected (one-click reconnect).
    let offline_trusted: Vec<&TrustedPeerRecord> = status
        .trusted_peers
        .iter()
        .filter(|tp| {
            !status
                .peers
                .iter()
                .any(|p| p.fingerprint.as_deref() == Some(tp.fingerprint.as_str()))
        })
        .collect();
    if !offline_trusted.is_empty() {
        let mut trusted_col = col().w_full().gap(6.0).child(
            text(format!("Trusted peers ({})", offline_trusted.len()))
                .font(section_font)
                .color(k.c.text_base),
        );
        for tp in offline_trusted {
            let mut r = row()
                .w_full()
                .fill(k.c.layer_01)
                .radius(6.0)
                .px(8.0)
                .py(6.0)
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(8.0)
                .child(
                    text(format!(
                        "{} · {} · {}…",
                        tp.label,
                        tp.default_addr.as_deref().unwrap_or("address not set"),
                        &tp.fingerprint[..tp.fingerprint.len().min(12)]
                    ))
                    .font(mono_font)
                    .color(k.c.text_base)
                    .wrap(),
                );
            if let Some(addr) = &tp.default_addr {
                let on_conn = on_action.clone();
                let label = tp.label.clone();
                let addr_c = addr.clone();
                let fp = tp.fingerprint.clone();
                let out_device = state.preferred_out_device.clone();
                let mic_device = state.preferred_mic_device.clone();
                let system_audio_target = state.preferred_system_audio_target.clone();
                let bidirectional = state.bidirectional;
                let adaptive = state.adaptive;
                let fec = state.fec;
                let key = format!("io-fabric-connect-{}", tp.label);
                r = r.child(
                    Button::new("Connect")
                        .variant(ButtonVariant::Contrast)
                        .on_press(move |s: &mut S| {
                            on_conn(
                                s,
                                IoFabricAction::ConnectTrusted {
                                    label: label.clone(),
                                    addr: addr_c.clone(),
                                    fingerprint: fp.clone(),
                                    out_device: out_device.clone(),
                                    mic_device: mic_device.clone(),
                                    system_audio_target: system_audio_target.clone(),
                                    bidirectional,
                                    adaptive,
                                    fec,
                                },
                            );
                        })
                        .build(k)
                        .key(key),
                );
            }
            trusted_col = trusted_col.child(r);
        }
        card = card.child(trusted_col);
    }

    card
}

#[cfg(test)]
mod tests {
    use super::*;
    use io_fabric_protocol::{DaemonRequest, DaemonResponse};
    use std::sync::{Arc, Mutex};

    struct RecordingClient {
        inner: FakeFabricClient,
        requests: Arc<Mutex<Vec<DaemonRequest>>>,
    }

    impl RecordingClient {
        fn new(status: DaemonStatus) -> Self {
            Self {
                inner: FakeFabricClient::new(status),
                requests: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn recorded(&self) -> Vec<DaemonRequest> {
            self.requests
                .lock()
                .expect("recording mutex poisoned")
                .clone()
        }
    }

    impl FabricClient for RecordingClient {
        fn call(&self, req: &DaemonRequest) -> Result<DaemonResponse, ClientError> {
            self.requests
                .lock()
                .expect("recording mutex poisoned")
                .push(req.clone());
            self.inner.call(req)
        }
    }

    #[test]
    fn sample_desk_and_custom_endpoint_labels_render_cleanly() {
        let mut state = IoFabricPanelState::sample_desk();
        assert!(state.status.is_some());
        assert!(state.adaptive);
        assert!(!state.bidirectional);
        assert!(!state.fec);
        assert!(!state.follow_mouse_focus);

        let _ = io_routing_panel::<IoFabricPanelState, _>(&state, true, |s, act| {
            s.apply_preview_action(&act);
        });
        let _ = io_routing_panel::<IoFabricPanelState, _>(&state, false, |s, act| {
            s.apply_preview_action(&act);
        });

        let custom = EndpointDescriptor {
            id: EndpointId::new("foot-pedal-1").expect("valid id"),
            label: "USB Foot Pedal".to_owned(),
            kind: EndpointKind::Custom("foot-pedal".to_owned()),
            direction: EndpointDirection::Source,
            supports_virtual_injection: false,
            audio_format: None,
            bluetooth_mac: None,
            tags: vec!["ptt".to_owned()],
            is_default: false,
        };
        let summary = format_endpoint_summary(&custom);
        assert!(summary.contains("foot-pedal"));
        assert!(summary.contains("ptt"));

        let mac = PeerId::new("mac").expect("valid peer");
        state.apply_preview_action(&IoFabricAction::SetTrackGain {
            peer_id: mac,
            gain_tenths_db: -60,
        });
        let status = state.status.as_ref().expect("status present");
        assert_eq!(status.peers[0].gain_tenths_db, -60);
    }

    #[test]
    fn apply_local_ui_action_handles_preferences_toggles_and_rpc_actions() {
        let mut state = IoFabricPanelState::default();
        assert!(state.adaptive);

        // Select and clear preferred output.
        assert!(
            state.apply_local_ui_action(&IoFabricAction::SelectLocalEndpoint {
                kind: EndpointKind::AudioOut,
                label: "Desk Speakers".to_owned(),
            })
        );
        assert_eq!(state.preferred_out_device.as_deref(), Some("Desk Speakers"));
        assert!(
            state.apply_local_ui_action(&IoFabricAction::SelectLocalEndpoint {
                kind: EndpointKind::AudioOut,
                label: "Desk Speakers".to_owned(),
            })
        );
        assert_eq!(state.preferred_out_device, None);

        // Select and clear preferred mic.
        assert!(
            state.apply_local_ui_action(&IoFabricAction::SelectLocalEndpoint {
                kind: EndpointKind::AudioIn,
                label: "Studio Mic".to_owned(),
            })
        );
        assert_eq!(state.preferred_mic_device.as_deref(), Some("Studio Mic"));
        assert!(
            state.apply_local_ui_action(&IoFabricAction::SelectLocalEndpoint {
                kind: EndpointKind::AudioIn,
                label: "Studio Mic".to_owned(),
            })
        );
        assert_eq!(state.preferred_mic_device, None);

        // Non-audio endpoint kind is a no-op but returns true.
        let before = state.clone();
        assert!(
            state.apply_local_ui_action(&IoFabricAction::SelectLocalEndpoint {
                kind: EndpointKind::Camera,
                label: "FaceTime HD".to_owned(),
            })
        );
        assert_eq!(state.preferred_out_device, before.preferred_out_device);
        assert_eq!(state.preferred_mic_device, before.preferred_mic_device);
        assert_eq!(
            state.preferred_system_audio_target,
            before.preferred_system_audio_target
        );

        // Toggle flags.
        assert!(state.apply_local_ui_action(&IoFabricAction::ToggleBidirectional));
        assert!(state.bidirectional);
        assert!(state.apply_local_ui_action(&IoFabricAction::ToggleAdaptive));
        assert!(!state.adaptive);
        assert!(state.apply_local_ui_action(&IoFabricAction::ToggleFec));
        assert!(state.fec);
        assert!(state.apply_local_ui_action(&IoFabricAction::ToggleFollowMouseFocus));
        assert!(state.follow_mouse_focus);

        // Daemon RPC actions return false.
        let mac = PeerId::new("mac").expect("valid peer");
        assert!(!state.apply_local_ui_action(&IoFabricAction::RefreshDevices));
        assert!(!state.apply_local_ui_action(&IoFabricAction::FocusPeer(mac.clone())));
        assert!(!state.apply_local_ui_action(&IoFabricAction::SetTrackGain {
            peer_id: mac.clone(),
            gain_tenths_db: -30,
        }));
        assert!(!state.apply_local_ui_action(&IoFabricAction::DisconnectPeer(mac)));
        assert!(
            !state.apply_local_ui_action(&IoFabricAction::ConnectTrusted {
                label: "mac".to_owned(),
                addr: "192.168.0.12:45454".to_owned(),
                fingerprint: "1".repeat(64),
                out_device: None,
                mic_device: None,
                system_audio_target: None,
                bidirectional: false,
                adaptive: true,
                fec: false,
            })
        );
    }

    #[test]
    fn execute_action_connect_trusted_forwards_spec_fields() {
        let initial = FakeFabricClient::sample_desk()
            .status()
            .expect("sample desk status");
        let client = RecordingClient::new(initial);

        let action = IoFabricAction::ConnectTrusted {
            label: "mac".to_owned(),
            addr: "192.168.0.12:45454".to_owned(),
            fingerprint: "a".repeat(64),
            out_device: Some("WH-1000XM4".to_owned()),
            mic_device: Some("MacBook Pro Microphone".to_owned()),
            system_audio_target: Some("app.spotify".to_owned()),
            bidirectional: true,
            adaptive: false,
            fec: true,
        };
        let (status, note) = execute_action(&client, &action).expect("connect trusted ok");
        assert!(note.is_some());
        assert_eq!(status.peers.len(), 1);
        assert!(status.peers[0].fec_enabled);

        let recorded = client.recorded();
        let spec = recorded
            .iter()
            .find_map(|req| match req {
                DaemonRequest::ConnectPeer { spec } => Some(spec),
                _ => None,
            })
            .expect("ConnectPeer request recorded");
        assert_eq!(spec.peer_id.as_str(), "mac");
        assert_eq!(spec.addr, "192.168.0.12:45454");
        assert_eq!(spec.pin.as_deref(), Some("a".repeat(64).as_str()));
        assert_eq!(spec.out_device.as_deref(), Some("WH-1000XM4"));
        assert_eq!(spec.mic_device.as_deref(), Some("MacBook Pro Microphone"));
        assert_eq!(spec.system_audio_target.as_deref(), Some("app.spotify"));
        assert!(spec.capture_system_audio);
        assert!(spec.send_mic);
        assert!(spec.play_remote_audio);
        assert!(spec.virtual_mic);
        assert_eq!(spec.gain_tenths_db, 0);
        assert!(spec.dtx);
        assert_eq!(spec.codec, None);
        assert!(spec.fec);
        assert!(!spec.adaptive);
    }

    #[test]
    fn render_active_call_banner_telemetry_and_preferred_pickers_in_both_themes() {
        let mut state = IoFabricPanelState::sample_desk();
        let status = state.status.as_mut().expect("sample status present");
        status.active_call_clients = vec!["Zoom".to_owned(), "Google Meet".to_owned()];
        status.peers[0].active_profile = "Wi-Fi FEC".to_owned();
        status.peers[0].fec_enabled = true;
        status.peers[0].reordered_recovered = 7;
        status.peers[0].fec_recovered = 5;
        status.peers[0].plc_concealed = 2;
        status.peers[0].dtx_suppressed_frames = 3210;
        status.local_manifest.endpoints.push(EndpointDescriptor {
            id: EndpointId::new("usb-cam-0").expect("valid id"),
            label: "Desk Camera".to_owned(),
            kind: EndpointKind::Camera,
            direction: EndpointDirection::Source,
            supports_virtual_injection: false,
            audio_format: None,
            bluetooth_mac: None,
            tags: vec!["1080p".to_owned()],
            is_default: false,
        });

        state.preferred_out_device = Some("Ryzen HD Audio Analog Stereo".to_owned());
        state.preferred_mic_device = Some("IO Fabric Microphone".to_owned());
        state.bidirectional = true;
        state.fec = true;
        state.follow_mouse_focus = true;

        for dark in [true, false] {
            let _ = io_routing_panel::<IoFabricPanelState, _>(&state, dark, |s, act| {
                s.apply_preview_action(&act);
            });
        }
    }

    #[test]
    fn default_socket_label_uses_default_panel_state() {
        let state = IoFabricPanelState::default();
        assert_eq!(state.socket_label, default_socket_label());
        assert!(!state.socket_label.is_empty());
    }

    #[test]
    fn apply_poll_result_reports_only_visible_changes() {
        let mut state = IoFabricPanelState::default();
        let status = FakeFabricClient::sample_desk()
            .status()
            .expect("sample desk status");

        // First successful poll updates label/status/error/busy.
        state.busy = true;
        state.error = Some("old".to_owned());
        assert!(state.apply_poll_result("sock-a".to_owned(), Ok(status.clone())));
        assert_eq!(state.socket_label, "sock-a");
        assert_eq!(state.status.as_ref(), Some(&status));
        assert_eq!(state.error, None);
        assert!(!state.busy);

        // Identical successful poll is a no-op.
        assert!(!state.apply_poll_result("sock-a".to_owned(), Ok(status.clone())));

        // Error with different label still reports change and clears status.
        assert!(state.apply_poll_result("sock-b".to_owned(), Err("offline".to_owned())));
        assert_eq!(state.socket_label, "sock-b");
        assert_eq!(state.status, None);
        assert_eq!(state.error.as_deref(), Some("offline"));

        // Repeated identical error is a no-op.
        assert!(!state.apply_poll_result("sock-b".to_owned(), Err("offline".to_owned())));

        // Identical error still clears busy and updates the socket label, reporting the change.
        state.busy = true;
        assert!(state.apply_poll_result("sock-c".to_owned(), Err("offline".to_owned())));
        assert_eq!(state.socket_label, "sock-c");
        assert_eq!(state.error.as_deref(), Some("offline"));
        assert!(!state.busy);
        assert!(!state.apply_poll_result("sock-c".to_owned(), Err("offline".to_owned())));

        // Different error text reports change.
        assert!(state.apply_poll_result("sock-b".to_owned(), Err("timeout".to_owned())));
        assert_eq!(state.error.as_deref(), Some("timeout"));

        // Recovery poll clears the error and restores status.
        state.busy = true;
        assert!(state.apply_poll_result("sock-b".to_owned(), Ok(status)));
        assert_eq!(state.error, None);
        assert!(state.status.is_some());
        assert!(!state.busy);
    }

    #[test]
    fn apply_action_result_reports_only_visible_changes_and_clears_busy() {
        let mut state = IoFabricPanelState::default();
        let status = FakeFabricClient::sample_desk()
            .status()
            .expect("sample desk status");

        // Busy action clears busy and applies status/note/error.
        state.busy = true;
        state.error = Some("stale".to_owned());
        assert!(state.apply_action_result(
            "sock-a".to_owned(),
            false,
            Ok((status.clone(), Some("Devices refreshed".to_owned()))),
        ));
        assert_eq!(state.socket_label, "sock-a");
        assert_eq!(state.status.as_ref(), Some(&status));
        assert_eq!(state.error, None);
        assert_eq!(state.last_action.as_deref(), Some("Devices refreshed"));
        assert!(!state.busy);

        // Identical successful action result is a no-op.
        assert!(!state.apply_action_result(
            "sock-a".to_owned(),
            false,
            Ok((status.clone(), Some("Devices refreshed".to_owned()))),
        ));

        // Changed note alone reports change.
        assert!(state.apply_action_result(
            "sock-a".to_owned(),
            false,
            Ok((status.clone(), Some("Preferred output: Desk".to_owned()))),
        ));
        assert_eq!(state.last_action.as_deref(), Some("Preferred output: Desk"));

        // Failed focus action reports error diff; repeated identical failure is a no-op.
        state.busy = true;
        assert!(state.apply_action_result(
            "sock-b".to_owned(),
            true,
            Err("focus failed".to_owned())
        ));
        assert_eq!(state.socket_label, "sock-b");
        assert_eq!(state.error.as_deref(), Some("focus failed"));
        assert!(!state.busy);
        assert!(!state.apply_action_result(
            "sock-b".to_owned(),
            true,
            Err("focus failed".to_owned()),
        ));

        // Recovery clears the error.
        assert!(state.apply_action_result(
            "sock-b".to_owned(),
            false,
            Ok((status, Some("Recovered".to_owned()))),
        ));
        assert_eq!(state.error, None);
        assert_eq!(state.last_action.as_deref(), Some("Recovered"));
    }
}
