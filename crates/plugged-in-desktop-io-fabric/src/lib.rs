//! Shared zero-unsafe Rune UI panel and state model for `io-fabric` peripheral routing,
//! embedded by both `plugged-in-desktop` and `somewhere-desktop`.

#![forbid(unsafe_code)]

pub use io_fabric_client::{
    ClientError, FabricClient, FakeFabricClient, UnixFabricClient, default_socket_path,
};
pub use io_fabric_protocol::{
    DaemonStatus, EndpointDescriptor, EndpointDirection, EndpointId, EndpointKind, PeerId,
    PeerLinkSnapshot, PeerLinkSpec, PeerLinkState, TrustedPeerRecord,
};

use rune::{Color, El, LiveRegion, TextStyle, col, row, text};
use rune_kit::{Button, ButtonVariant, Kit, StateColors};

/// Pure UI state snapshot for the shared I/O Routing panel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IoFabricPanelState {
    pub status: Option<DaemonStatus>,
    pub error: Option<String>,
    pub busy: bool,
    pub last_action: Option<String>,
    pub socket_label: String,
}

impl IoFabricPanelState {
    /// Deterministic multi-device desk fixture for headless `--snap` scenes and UI tests.
    #[must_use]
    pub fn sample_desk() -> Self {
        let client = FakeFabricClient::sample_desk();
        Self {
            status: client.status().ok(),
            error: None,
            busy: false,
            last_action: None,
            socket_label: "fixture://io-fabric.sock".to_owned(),
        }
    }

    /// Apply an in-memory action against a [`FakeFabricClient`] (used in headless preview scenes).
    pub fn apply_preview_action(&mut self, action: &IoFabricAction) {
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
    },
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
        } => {
            let peer_id = PeerId::new(label.clone()).map_err(|e| e.to_string())?;
            let spec = PeerLinkSpec {
                peer_id,
                addr: addr.clone(),
                pin: Some(fingerprint.clone()),
                capture_system_audio: cfg!(target_os = "linux"),
                system_audio_target: None,
                send_mic: cfg!(target_os = "macos"),
                mic_device: None,
                play_remote_audio: cfg!(target_os = "macos"),
                out_device: None,
                virtual_mic: cfg!(target_os = "linux"),
                gain_tenths_db: 0,
            };
            let msg = client.connect_peer(spec).map_err(|e| e.to_string())?;
            let status = client.status().map_err(|e| e.to_string())?;
            Ok((status, Some(msg)))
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

fn status_colors(dark: bool, mut colors: StateColors) -> StateColors {
    let luminance = colors.fg.luminance();
    let max_lum = 0.09;
    if !dark && luminance > max_lum {
        colors.fg = colors.fg.mix(Color::BLACK, 1.0 - max_lum / luminance);
    }
    colors
}

fn neutral_colors(k: &'static Kit) -> StateColors {
    StateColors {
        bg: k.c.layer_01,
        fg: k.c.text_muted,
        border: k.c.border_muted,
        icon: k.c.text_muted,
    }
}

fn title_font(k: &'static Kit) -> TextStyle {
    TextStyle {
        size: 16.0,
        tracking: -0.2,
        ..k.ty.body_medium
    }
    .lh(22.0)
}

fn section_font(k: &'static Kit) -> TextStyle {
    k.ty.body_medium.lh(20.0)
}

fn body_font(k: &'static Kit) -> TextStyle {
    k.ty.body.lh(20.0)
}

fn mono_font(k: &'static Kit) -> TextStyle {
    k.ty.small_medium.lh(16.0)
}

fn pill(label: impl Into<String>, fg: Color, bg: Color, k: &'static Kit) -> El {
    row()
        .fill(bg)
        .radius(4.0)
        .px(6.0)
        .py(2.0)
        .items_center()
        .child(text(label.into()).font(mono_font(k)).color(fg))
}

fn endpoint_row(ep: &EndpointDescriptor, dark: bool, k: &'static Kit) -> El {
    let mut header = row()
        .w_full()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap(6.0)
        .child(
            text(ep.label.clone())
                .font(section_font(k))
                .color(k.c.text_base),
        );
    let mut badges = row().gap(4.0).items_center().flex_wrap();
    let neutral = status_colors(dark, neutral_colors(k));
    badges = badges.child(pill(
        endpoint_kind_label(&ep.kind),
        neutral.fg,
        neutral.bg,
        k,
    ));
    if ep.supports_virtual_injection {
        let info = status_colors(dark, k.c.info);
        badges = badges.child(pill("Virtual", info.fg, info.bg, k));
    }
    if ep.is_default {
        let ok = status_colors(dark, k.c.success);
        badges = badges.child(pill("Default", ok.fg, ok.bg, k));
    }
    header = header.child(badges);

    col()
        .w_full()
        .fill(k.c.layer_01)
        .radius(6.0)
        .px(8.0)
        .py(6.0)
        .gap(2.0)
        .child(header)
        .child(
            text(format_endpoint_summary(ep))
                .font(mono_font(k))
                .color(k.c.text_muted)
                .wrap()
                .w_full(),
        )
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
            local_col = local_col.child(endpoint_row(ep, dark, k));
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

fn peer_card<S, F>(
    peer: &PeerLinkSnapshot,
    status: &DaemonStatus,
    dark: bool,
    k: &'static Kit,
    on_action: F,
) -> El
where
    S: 'static,
    F: Fn(&mut S, IoFabricAction) + Clone + 'static,
{
    let mono_font = mono_font(k);
    let (state_text, state_colors) = match &peer.state {
        PeerLinkState::Connected => ("Connected".to_owned(), status_colors(dark, k.c.success)),
        PeerLinkState::Connecting => ("Connecting".to_owned(), status_colors(dark, k.c.info)),
        PeerLinkState::Reconnecting { attempt, .. } => (
            format!("Reconnecting #{attempt}"),
            status_colors(dark, k.c.warning),
        ),
        PeerLinkState::Disconnected => (
            "Disconnected".to_owned(),
            status_colors(dark, neutral_colors(k)),
        ),
    };

    let mut badges = row().gap(4.0).items_center().flex_wrap().child(pill(
        state_text,
        state_colors.fg,
        state_colors.bg,
        k,
    ));

    if status.focused_peer == peer.peer_id {
        let info = status_colors(dark, k.c.info);
        badges = badges.child(pill("Focused", info.fg, info.bg, k));
    }
    if status.pinned_rules.values().any(|p| p == &peer.peer_id) {
        let warn = status_colors(dark, k.c.warning);
        badges = badges.child(pill("Call pinned", warn.fg, warn.bg, k));
    }

    let rtt = peer
        .rtt_ms
        .map_or_else(|| "—".to_owned(), |ms| format!("{ms} ms"));
    let gain_db = f32::from(peer.gain_tenths_db) / 10.0;
    let metrics_line = format!(
        "{} · RTT {rtt} · tx {} / rx {} · underruns a:{}/m:{} · gain {gain_db:+.1} dB",
        peer.remote_addr,
        peer.tx_packets,
        peer.rx_packets,
        peer.audio_underruns,
        peer.mic_underruns,
    );

    let pid_duck = peer.peer_id.clone();
    let on_duck = on_action.clone();
    let pid_unity = peer.peer_id.clone();
    let on_unity = on_action.clone();
    let pid_focus = peer.peer_id.clone();
    let on_focus = on_action.clone();
    let pid_disc = peer.peer_id.clone();
    let on_disc = on_action;

    let controls = row()
        .w_full()
        .gap(6.0)
        .flex_wrap()
        .child(
            Button::new("Duck -6 dB")
                .variant(ButtonVariant::Neutral)
                .on_press(move |s: &mut S| {
                    on_duck(
                        s,
                        IoFabricAction::SetTrackGain {
                            peer_id: pid_duck.clone(),
                            gain_tenths_db: -60,
                        },
                    );
                })
                .build(k)
                .key(format!("io-fabric-duck-{}", peer.peer_id)),
        )
        .child(
            Button::new("0 dB")
                .variant(ButtonVariant::Neutral)
                .on_press(move |s: &mut S| {
                    on_unity(
                        s,
                        IoFabricAction::SetTrackGain {
                            peer_id: pid_unity.clone(),
                            gain_tenths_db: 0,
                        },
                    );
                })
                .build(k)
                .key(format!("io-fabric-unity-{}", peer.peer_id)),
        )
        .child(
            Button::new("Focus")
                .variant(ButtonVariant::Neutral)
                .on_press(move |s: &mut S| {
                    on_focus(s, IoFabricAction::FocusPeer(pid_focus.clone()))
                })
                .build(k)
                .key(format!("io-fabric-focus-{}", peer.peer_id)),
        )
        .child(
            Button::new("Disconnect")
                .variant(ButtonVariant::Neutral)
                .on_press(move |s: &mut S| {
                    on_disc(s, IoFabricAction::DisconnectPeer(pid_disc.clone()));
                })
                .build(k)
                .key(format!("io-fabric-disconnect-{}", peer.peer_id)),
        );

    let mut box_col = col()
        .key(format!("io-fabric-peer-{}", peer.peer_id))
        .w_full()
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .radius(6.0)
        .padding(10.0)
        .gap(6.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(6.0)
                .child(
                    text(peer.peer_id.as_str().to_owned())
                        .font(section_font(k))
                        .color(k.c.text_base),
                )
                .child(badges),
        )
        .child(
            text(metrics_line)
                .font(mono_font)
                .color(k.c.text_muted)
                .wrap()
                .w_full(),
        )
        .child(controls);

    if let Some(manifest) = &peer.remote_manifest {
        for ep in &manifest.endpoints {
            box_col = box_col.child(endpoint_row(ep, dark, k));
        }
    }
    box_col
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_desk_and_custom_endpoint_labels_render_cleanly() {
        let mut state = IoFabricPanelState::sample_desk();
        assert!(state.status.is_some());
        let el = io_routing_panel::<IoFabricPanelState, _>(&state, true, |s, act| {
            s.apply_preview_action(&act);
        });
        let _ = el;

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
            peer_id: mac.clone(),
            gain_tenths_db: -60,
        });
        let status = state.status.as_ref().expect("status present");
        assert_eq!(status.peers[0].gain_tenths_db, -60);
    }
}
