//! Peer card view and shared styling helpers for the `io-fabric` Rune panel.

use crate::{IoFabricAction, endpoint_kind_label, format_endpoint_summary};
use io_fabric_protocol::{DaemonStatus, EndpointDescriptor, PeerLinkSnapshot, PeerLinkState};
use rune::{Color, El, TextStyle, col, row, text};
use rune_kit::{Button, ButtonVariant, Kit, StateColors};

pub(crate) fn status_colors(dark: bool, mut colors: StateColors) -> StateColors {
    let luminance = colors.fg.luminance();
    let max_lum = 0.09;
    if !dark && luminance > max_lum {
        colors.fg = colors.fg.mix(Color::BLACK, 1.0 - max_lum / luminance);
    }
    colors
}

pub(crate) fn neutral_colors(k: &'static Kit) -> StateColors {
    StateColors {
        bg: k.c.layer_01,
        fg: k.c.text_muted,
        border: k.c.border_muted,
        icon: k.c.text_muted,
    }
}

pub(crate) fn title_font(k: &'static Kit) -> TextStyle {
    TextStyle {
        size: 16.0,
        tracking: -0.2,
        ..k.ty.body_medium
    }
    .lh(22.0)
}

pub(crate) fn section_font(k: &'static Kit) -> TextStyle {
    k.ty.body_medium.lh(20.0)
}

pub(crate) fn body_font(k: &'static Kit) -> TextStyle {
    k.ty.body.lh(20.0)
}

pub(crate) fn mono_font(k: &'static Kit) -> TextStyle {
    k.ty.small_medium.lh(16.0)
}

pub(crate) fn pill(label: impl Into<String>, fg: Color, bg: Color, k: &'static Kit) -> El {
    row()
        .fill(bg)
        .radius(4.0)
        .px(6.0)
        .py(2.0)
        .items_center()
        .child(text(label.into()).font(mono_font(k)).color(fg))
}

pub(crate) fn endpoint_row(ep: &EndpointDescriptor, dark: bool, k: &'static Kit) -> El {
    endpoint_row_with_action(ep, dark, k, None)
}

pub(crate) fn endpoint_row_with_action(
    ep: &EndpointDescriptor,
    dark: bool,
    k: &'static Kit,
    action: Option<El>,
) -> El {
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
    if let Some(button) = action {
        badges = badges.child(button);
    }

    let header = row()
        .w_full()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap(6.0)
        .child(
            text(ep.label.clone())
                .font(section_font(k))
                .color(k.c.text_base),
        )
        .child(badges);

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

pub(crate) fn peer_card<S, F>(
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
    let neutral = status_colors(dark, neutral_colors(k));
    let info = status_colors(dark, k.c.info);
    let (state_text, state_colors) = match &peer.state {
        PeerLinkState::Connected => ("Connected".to_owned(), status_colors(dark, k.c.success)),
        PeerLinkState::Connecting => ("Connecting".to_owned(), info),
        PeerLinkState::Reconnecting { attempt, .. } => (
            format!("Reconnecting #{attempt}"),
            status_colors(dark, k.c.warning),
        ),
        PeerLinkState::Disconnected => ("Disconnected".to_owned(), neutral),
    };

    let mut badges = row().gap(4.0).items_center().flex_wrap().child(pill(
        state_text,
        state_colors.fg,
        state_colors.bg,
        k,
    ));

    if status.focused_peer == peer.peer_id {
        badges = badges.child(pill("Focused", info.fg, info.bg, k));
    }
    if status.pinned_rules.values().any(|p| p == &peer.peer_id) {
        let warn = status_colors(dark, k.c.warning);
        badges = badges.child(pill("Call pinned", warn.fg, warn.bg, k));
    }
    if let Some(suspension) = status
        .suspended_audio
        .iter()
        .find(|s| s.peer_id == peer.peer_id)
    {
        let warn = status_colors(dark, k.c.warning);
        let label = if suspension.holder.contains("screen-share") {
            "Audio paused · screen share".to_owned()
        } else {
            format!("Audio paused · {}", suspension.holder)
        };
        badges = badges.child(
            pill(label, warn.fg, warn.bg, k)
                .key(format!("io-fabric-peer-suspended-{}", peer.peer_id)),
        );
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

    let mut telemetry = row()
        .key(format!("io-fabric-peer-telemetry-{}", peer.peer_id))
        .w_full()
        .gap(4.0)
        .items_center()
        .flex_wrap();
    if !peer.active_profile.is_empty() {
        let profile_colors = if peer.fec_enabled { info } else { neutral };
        telemetry = telemetry.child(
            pill(
                peer.active_profile.clone(),
                profile_colors.fg,
                profile_colors.bg,
                k,
            )
            .key(format!("io-fabric-peer-profile-{}", peer.peer_id)),
        );
    }
    if peer.fec_enabled {
        telemetry = telemetry.child(
            pill("FEC on", info.fg, info.bg, k).key(format!("io-fabric-peer-fec-{}", peer.peer_id)),
        );
    }
    telemetry = telemetry
        .child(pill(
            format!("reord {}", peer.reordered_recovered),
            neutral.fg,
            neutral.bg,
            k,
        ))
        .child(pill(
            format!("FEC {}", peer.fec_recovered),
            neutral.fg,
            neutral.bg,
            k,
        ))
        .child(pill(
            format!("PLC {}", peer.plc_concealed),
            neutral.fg,
            neutral.bg,
            k,
        ))
        .child(pill(
            format!("DTX {}", peer.dtx_suppressed_frames),
            neutral.fg,
            neutral.bg,
            k,
        ));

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
        .child(telemetry)
        .child(controls);

    if let Some(manifest) = &peer.remote_manifest {
        for ep in &manifest.endpoints {
            box_col = box_col.child(endpoint_row(ep, dark, k));
        }
    }
    box_col
}
