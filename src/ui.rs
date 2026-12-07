//! Full daily-driver Rune desktop shell for `plugged-in-desktop`:
//! - Top navigation & live transport/focus status bar
//! - Full-bleed Viewer (`NativeSurface` + interactive input-over-video capture + pinned HUD
//!   overlay that never resizes video + hardware cursor overlay)
//! - Multi-Monitor Topology Canvas (proportional local+remote display layout, drag/seam
//!   selector, Sidecar Virtual Display toggle)
//! - Peers & Link Control (embedded `plugged-in-core` `EngineSnapshot`, live ABR/FEC, focus &
//!   keyframe triggers, Host Stream source selector)
//! - Progressive macOS TCC & Linux Wayland Portal Permissions Onboarding.

use plugged_in_core::{FocusOwner, KvmRole};
use plugged_in_protocol::{
    Edge, InputKind, PermissionEntry, PermissionKind, PermissionStatus, ScrollPhase,
};
use rune::{
    ColorScheme, Cx, Drag, El, GesturePhase, KeyEvent, Phase, PhysicalInput, PhysicalKeyCode,
    PointerEvent, SurfaceFit, Tx, WheelEvent, col, el, row, text,
};
use rune_kit::{Button, ButtonVariant, TextInput};

use crate::geometry::{local_to_stream_norm, norm_to_local};
use crate::keymap::keycode_to_hid;
use crate::state::{
    ConnectionStatus, HostSourceMode, SessionCommand, ShellTab, TransportBadge, ViewerState,
};
use crate::theme::{METRICS, Paint};

fn is_dark(state: &ViewerState, cx: &Cx<ViewerState>) -> bool {
    match state.appearance {
        ColorScheme::Dark => true,
        ColorScheme::Light => false,
        ColorScheme::System => cx.system_dark(),
    }
}

pub(crate) fn handle_shortcut(state: &mut ViewerState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if tx.key_repeat() {
        return false;
    }
    if ev.is_command('1') {
        state.tab = ShellTab::Viewer;
        return true;
    }
    if ev.is_command('2') {
        state.tab = ShellTab::Topology;
        return true;
    }
    if ev.is_command('3') {
        state.tab = ShellTab::Peers;
        return true;
    }
    if ev.is_command('4') {
        state.tab = ShellTab::Onboarding;
        return true;
    }
    if ev.is_command('i') {
        state.show_hud = !state.show_hud;
        return true;
    }
    if ev.is_command('t') {
        state.appearance = match state.appearance {
            ColorScheme::Dark => ColorScheme::Light,
            _ => ColorScheme::Dark,
        };
        return true;
    }
    false
}

fn badge(label: &str, fg: rune::Color, bg: rune::Color, p: Paint) -> El {
    el().fill(bg)
        .radius(4.0)
        .px(7.0)
        .py(3.0)
        .child(text(label).font(p.mono_metric()).color(fg))
}

fn top_bar(state: &ViewerState, p: Paint) -> El {
    let t = &state.telemetry;
    let transport_colors = match t.transport_badge {
        TransportBadge::DirectLan => p.success(),
        TransportBadge::TailscaleDirect => p.info(),
        TransportBadge::DerpRelay => p.warning(),
    };
    let focus_remote = matches!(state.engine_snapshot.focus, FocusOwner::Remote { .. });
    let focus_colors = if focus_remote { p.info() } else { p.success() };
    let focus_label = if focus_remote {
        "FOCUS: REMOTE"
    } else {
        "FOCUS: LOCAL"
    };

    let mut tabs = row().gap(METRICS.gap_xs).items_center();
    for &tab in ShellTab::ALL {
        let active = state.tab == tab;
        tabs = tabs.child(
            Button::new(tab.label())
                .variant(if active {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Neutral
                })
                .on_press(move |s: &mut ViewerState| {
                    s.tab = tab;
                })
                .build(p.k)
                .key(tab.key()),
        );
    }

    row()
        .key("shell-top-bar")
        .w_full()
        .items_center()
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .px(METRICS.pad_card)
        .py(8.0)
        .gap(METRICS.gap_md)
        .child(text("Plugged-In").font(p.title()).color(p.text()))
        .child(tabs)
        .child(el().grow(1.0))
        .child(badge(
            t.transport_badge.label(),
            transport_colors.fg,
            transport_colors.bg,
            p,
        ))
        .child(badge(
            &format!("RTT {:.1}ms", t.rtt_ms),
            p.text(),
            p.bg_subtle(),
            p,
        ))
        .child(badge(focus_label, focus_colors.fg, focus_colors.bg, p))
}

fn floating_hud_overlay(state: &ViewerState, p: Paint) -> El {
    let t = &state.telemetry;
    let status_colors = match state.status {
        ConnectionStatus::Live => p.success(),
        ConnectionStatus::IdleSkipping => p.info(),
        ConnectionStatus::Degraded => p.warning(),
        ConnectionStatus::Waiting => p.info(),
    };
    let zc_label = if t.zero_copy {
        "ZERO-COPY GPU"
    } else {
        "GPU UPLOAD"
    };
    let zc_colors = if t.zero_copy { p.success() } else { p.warning() };

    let metrics_line = format!(
        "{}x{} @ {:.0}fps | {:.2}Mbps (ABR {}k) | dec {:.2}ms | gpu {:.2}ms | FEC {} | in {}",
        t.width,
        t.height,
        t.fps,
        t.bitrate_mbps,
        t.abr_target_kbps,
        t.decode_ms,
        t.gpu_ms,
        t.fec_recovered,
        state.input_events_sent,
    );

    row()
        .key("hud-bar")
        .inert()
        .absolute(20.0, 68.0)
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .px(12.0)
        .py(8.0)
        .gap(METRICS.gap_sm)
        .items_center()
        .child(badge(
            state.status.label(),
            status_colors.fg,
            status_colors.bg,
            p,
        ))
        .child(badge(zc_label, zc_colors.fg, zc_colors.bg, p))
        .child(
            col()
                .gap(2.0)
                .child(
                    text(format!("{} · {} · {}", t.peer_label, t.codec_label, t.gpu_label))
                        .font(p.mono_metric())
                        .color(p.text()),
                )
                .child(text(metrics_line).font(p.mono_metric()).color(p.muted())),
        )
}

fn hardware_cursor_overlay(state: &ViewerState, p: Paint) -> Option<El> {
    if !state.cursor.visible || state.status == ConnectionStatus::Waiting {
        return None;
    }
    let (lx, ly) = norm_to_local(
        state.cursor.norm_x,
        state.cursor.norm_y,
        state.viewport_size[0],
        state.viewport_size[1],
        state.telemetry.width,
        state.telemetry.height,
    );
    let accent = p.success().fg;
    let radius = 7.0;
    Some(
        el().key("hardware-cursor-overlay")
            .inert()
            .absolute((lx - radius).max(0.0), (ly - radius).max(0.0))
            .size(radius * 2.0, radius * 2.0)
            .radius(radius)
            .fill(accent)
            .border(2.0, p.bg_panel()),
    )
}

fn handle_viewer_physical_input(
    state: &mut ViewerState,
    ev: &PhysicalInput,
    tx: &mut Tx,
) -> bool {
    match ev {
        PhysicalInput::Key {
            key,
            pressed,
            mods,
            ..
        } => {
            // Intercept local Cmd+I (macOS) / Ctrl+I (non-macOS) HUD toggle on key-down only
            // so we never strobe on auto-repeat or swallow an unrelated release of `I`.
            let local_hud_mod = if cfg!(target_os = "macos") {
                mods.cmd
            } else {
                mods.ctrl
            };
            if *pressed && local_hud_mod && *key == PhysicalKeyCode::KeyI {
                if !tx.key_repeat() {
                    state.show_hud = !state.show_hud;
                }
                return true;
            }
            if let Some(hid_code) = keycode_to_hid(*key) {
                let kind = if *pressed {
                    InputKind::KeyDown
                } else {
                    InputKind::KeyUp
                };
                let val_a = i32::from(*pressed);
                state.send_input_kind(kind, u16::from(hid_code), val_a, 0);
                return true;
            }
            false
        }
        PhysicalInput::FocusLost => {
            // Safety invariant: always send an ungated redundant ReleaseAll burst on FocusLost!
            state.send_release_all_ungated();
            true
        }
        PhysicalInput::Modifiers(_) => false,
    }
}

fn viewer_view(state: &ViewerState, p: Paint, overlays: &mut Vec<El>) -> El {
    if state.show_hud && state.status != ConnectionStatus::Waiting {
        overlays.push(floating_hud_overlay(state, p));
    }

    if state.status == ConnectionStatus::Waiting {
        return col()
            .key("viewer-waiting")
            .w_full()
            .grow(1.0)
            .fill(p.bg_subtle())
            .border(1.0, p.border())
            .radius(METRICS.radius)
            .padding(METRICS.pad_outer)
            .gap(METRICS.gap_md)
            .child(
                text("Ready for remote display stream")
                    .font(p.title())
                    .color(p.text()),
            )
            .child(
                text(format!(
                    "Listening for incoming screen + control on {} (Media +1). Or share THIS machine's screen to another computer running Plugged-In below:",
                    state.listen_addr
                ))
                .font(p.mono_metric())
                .color(p.muted())
                .wrap()
                .w_full(),
            )
            .child(share_host_controls_card(state, p))
            .child(
                text("Zero-copy IOSurface (macOS) & Vulkan DMA-BUF + Nv12Renderer (Linux) armed. Press Cmd/Ctrl+1..4 to switch views, Cmd/Ctrl+I to toggle HUD.")
                    .font(p.mono_metric())
                    .color(p.muted())
                    .wrap()
                    .w_full(),
            );
    }

    let mut surface_box = el()
        .key("viewer-capture")
        .w_full()
        .grow(1.0)
        .fill(p.bg_subtle())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .focusable(true)
        .on_layout(|s: &mut ViewerState, rect: [f32; 4]| {
            s.viewport_size = [rect[2], rect[3]];
        })
        .on_physical_input(handle_viewer_physical_input)
        .on_pointer_move_local(|s: &mut ViewerState, pe: PointerEvent, _tx: &mut Tx| {
            if let Some((nx, ny, ax, ay)) = local_to_stream_norm(
                pe.x,
                pe.y,
                s.viewport_size[0],
                s.viewport_size[1],
                s.telemetry.width,
                s.telemetry.height,
            ) {
                s.cursor.visible = true;
                s.cursor.norm_x = nx;
                s.cursor.norm_y = ny;
                s.send_input_kind(InputKind::MouseAbs, 0, i32::from(ax), i32::from(ay));
            }
        })
        .on_drag(|s: &mut ViewerState, d: &mut Drag, _tx: &mut Tx| match d.phase {
            Phase::Down => s.send_input_kind(InputKind::MouseButton, 0, 1, 0),
            Phase::Up => s.send_input_kind(InputKind::MouseButton, 0, 0, 0),
            Phase::Move => {}
        })
        .on_wheel(|s: &mut ViewerState, w: WheelEvent, _tx: &mut Tx| {
            if w.precise {
                let phase = match w.phase {
                    GesturePhase::Began => ScrollPhase::Began as u16,
                    GesturePhase::Moved => ScrollPhase::Changed as u16,
                    GesturePhase::Ended => ScrollPhase::Ended as u16,
                };
                let momentum = if w.momentum {
                    ScrollPhase::Changed as u16
                } else {
                    ScrollPhase::None as u16
                };
                let packed_code = phase | (momentum << 8);
                let dx = (w.dx * 256.0).round().clamp(i32::MIN as f32, i32::MAX as f32) as i32;
                let dy = (w.dy * 256.0).round().clamp(i32::MIN as f32, i32::MAX as f32) as i32;
                s.send_input_kind(InputKind::ScrollContinuous, packed_code, dx, dy);
            } else {
                // Discrete notched wheel: protocol v120 units (120 = 1 detent).
                let dx = (w.dx * 120.0).round().clamp(i32::MIN as f32, i32::MAX as f32) as i32;
                let dy = (w.dy * 120.0).round().clamp(i32::MIN as f32, i32::MAX as f32) as i32;
                s.send_input_kind(InputKind::ScrollDiscrete, 0, dx, dy);
            }
            true
        })
        .child(
            el().key("native-video-surface")
                .w_full()
                .h_full()
                .native_surface(&state.surface, SurfaceFit::Fit),
        );

    if let Some(cursor_el) = hardware_cursor_overlay(state, p) {
        surface_box = surface_box.child(cursor_el);
    }

    surface_box
}

fn topology_view(state: &ViewerState, p: Paint) -> El {
    let topo = &state.topology;
    let (lw, lh) = topo.local_topology.bounding_size();
    let (rw, rh) = topo.remote_topology.bounding_size();

    let (local_x, local_y, remote_x, remote_y) = match topo.seam_edge {
        Edge::Right => (140.0, 90.0, 390.0 + topo.remote_offset_px[0], 96.0 + topo.remote_offset_px[1]),
        Edge::Left => (390.0, 90.0, 140.0 + topo.remote_offset_px[0], 96.0 + topo.remote_offset_px[1]),
        Edge::Top => (260.0, 190.0, 260.0 + topo.remote_offset_px[0], 30.0 + topo.remote_offset_px[1]),
        Edge::Bottom => (260.0, 30.0, 260.0 + topo.remote_offset_px[0], 190.0 + topo.remote_offset_px[1]),
    };

    let mut seam_controls = row().gap(METRICS.gap_xs).items_center();
    for (edge, label, key) in [
        (Edge::Left, "Left Seam", "seam-left"),
        (Edge::Right, "Right Seam", "seam-right"),
        (Edge::Top, "Top Seam", "seam-top"),
        (Edge::Bottom, "Bottom Seam", "seam-bottom"),
    ] {
        seam_controls = seam_controls.child(
            Button::new(label)
                .variant(if topo.seam_edge == edge {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Neutral
                })
                .on_press(move |s: &mut ViewerState| {
                    s.topology.seam_edge = edge;
                    s.topology.remote_offset_px = [0.0, 0.0];
                })
                .build(p.k)
                .key(key),
        );
    }

    let vd_active = topo.virtual_display_active;
    let vd_button = Button::new(if vd_active {
        "Detach Virtual Display (Sidecar)"
    } else {
        "Enable Virtual Display (Sidecar)"
    })
    .variant(if vd_active {
        ButtonVariant::Contrast
    } else {
        ButtonVariant::Neutral
    })
    .disabled(!topo.virtual_display_supported)
    .on_press(move |s: &mut ViewerState| {
        let next = !s.topology.virtual_display_active;
        s.topology.virtual_display_active = next;
        if let Some(sess) = &s.session {
            sess.send(SessionCommand::SetVirtualDisplay(next));
        }
    })
    .build(p.k)
    .key("toggle-virtual-display");

    let local_tile = col()
        .key("topology-local-display")
        .absolute(local_x, local_y)
        .size(240.0, 142.0)
        .fill(p.bg_panel())
        .border(2.0, p.info().fg)
        .radius(METRICS.radius)
        .padding(12.0)
        .gap(4.0)
        .child(text("LOCAL SEAT").font(p.mono_metric()).color(p.info().fg))
        .child(text(&topo.local_name).font(p.title()).color(p.text()).wrap().w_full())
        .child(text(format!("{lw}x{lh} logical")).font(p.mono_metric()).color(p.muted()));

    let remote_tile = col()
        .key("topology-remote-display")
        .absolute(remote_x, remote_y)
        .size(270.0, 142.0)
        .fill(p.bg_panel())
        .border(2.0, p.success().fg)
        .radius(METRICS.radius)
        .padding(12.0)
        .gap(4.0)
        .on_drag(|s: &mut ViewerState, d: &mut Drag, _tx: &mut Tx| match d.phase {
            Phase::Move => {
                s.topology.remote_offset_px[0] = d.dx.clamp(-120.0, 120.0);
                s.topology.remote_offset_px[1] = d.dy.clamp(-80.0, 80.0);
            }
            Phase::Up => {
                if !d.cancelled() {
                    let h_pass = d.dx.abs() >= 48.0;
                    let v_pass = d.dy.abs() >= 40.0;
                    if h_pass && (!v_pass || d.dx.abs() >= d.dy.abs()) {
                        s.topology.seam_edge = if d.dx >= 0.0 { Edge::Right } else { Edge::Left };
                    } else if v_pass {
                        s.topology.seam_edge = if d.dy >= 0.0 { Edge::Bottom } else { Edge::Top };
                    }
                }
                s.topology.remote_offset_px = [0.0, 0.0];
            }
            Phase::Down => {}
        })
        .child(
            text(if vd_active {
                "REMOTE + VIRTUAL DISPLAY"
            } else {
                "REMOTE DISPLAY (DRAG)"
            })
            .font(p.mono_metric())
            .color(p.success().fg),
        )
        .child(text(&topo.remote_name).font(p.title()).color(p.text()).wrap().w_full())
        .child(
            text(format!("{rw}x{rh} · seam {:?}", topo.seam_edge))
                .font(p.mono_metric())
                .color(p.muted()),
        );

    col()
        .key("topology-view")
        .w_full()
        .grow(1.0)
        .gap(METRICS.gap_md)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_md)
                .fill(p.bg_panel())
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .padding(METRICS.pad_card)
                .child(seam_controls)
                .child(el().grow(1.0))
                .child(vd_button),
        )
        .child(
            el().key("topology-canvas")
                .w_full()
                .grow(1.0)
                .fill(p.bg_subtle())
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .child(local_tile)
                .child(remote_tile),
        )
}

fn share_host_controls_card(state: &ViewerState, p: Paint) -> El {
    let mut source_row = row().gap(METRICS.gap_xs).items_center();
    for mode in [
        HostSourceMode::Display,
        HostSourceMode::Virtual,
        HostSourceMode::Synthetic,
    ] {
        source_row = source_row.child(
            Button::new(mode.label())
                .variant(if state.host_source == mode {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Neutral
                })
                .on_press(move |s: &mut ViewerState| {
                    s.host_source = mode;
                    if s.host_streaming {
                        s.start_sharing_from_input();
                    }
                })
                .build(p.k)
                .key(match mode {
                    HostSourceMode::Display => "source-display",
                    HostSourceMode::Virtual => "source-virtual",
                    HostSourceMode::Synthetic => "source-synthetic",
                }),
        );
    }

    let connect_row = row()
        .w_full()
        .gap(METRICS.gap_sm)
        .items_center()
        .child(
            TextInput::new(&state.peer_addr_input)
                .label("Peer Viewer Address")
                .placeholder("e.g. 192.168.0.65:24940")
                .width(Some(280.0))
                .on_edit(|s: &mut ViewerState| &mut s.peer_addr_input)
                .build(p.k)
                .key("host-peer-addr-input"),
        )
        .child(
            Button::new(if state.host_streaming {
                "Restart Sharing"
            } else {
                "Start Sharing"
            })
            .variant(ButtonVariant::Contrast)
            .on_press(|s: &mut ViewerState| {
                s.start_sharing_from_input();
            })
            .build(p.k)
            .key("host-start-sharing"),
        )
        .child(
            Button::new("Stop Sharing")
                .variant(ButtonVariant::Neutral)
                .disabled(!state.host_streaming)
                .on_press(|s: &mut ViewerState| {
                    s.stop_sharing();
                })
                .build(p.k)
                .key("host-stop-sharing"),
        );

    let status_line = if let Some(ref status) = state.host_status {
        status.clone()
    } else if let Some(ref target) = state.host_target {
        if state.host_streaming {
            format!(
                "Sharing {} -> {target}",
                state.host_source.label()
            )
        } else {
            format!("Host sharing stopped ({target})")
        }
    } else {
        "Enter the other computer's LAN or Tailscale IP:24940 and click Start Sharing (works Mac <-> Linux in either direction).".into()
    };

    let mut card = col()
        .key("host-share-card")
        .w_full()
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .child(
            text("Share This Screen & Allow Remote Control")
                .font(p.title())
                .color(p.text()),
        );

    if cfg!(target_os = "macos")
        && state.host_source != HostSourceMode::Synthetic
        && state.permissions.is_missing(PermissionKind::ScreenRecording)
    {
        let warn = p.warning();
        card = card.child(
            row()
                .key("host-screen-recording-banner")
                .w_full()
                .items_center()
                .fill(warn.bg)
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .padding(METRICS.gap_sm)
                .gap(METRICS.gap_sm)
                .child(
                    text(format!(
                        "Screen Recording permission needed for {} to share your display. Enable it in System Settings, then relaunch.",
                        state.permissions.responsible_app
                    ))
                    .font(p.mono_metric())
                    .color(warn.fg)
                    .wrap()
                    .grow(1.0),
                )
                .child(
                    Button::new("Grant & Open Settings")
                        .variant(ButtonVariant::Contrast)
                        .on_press(|s: &mut ViewerState| {
                            s.request_permission(PermissionKind::ScreenRecording);
                        })
                        .build(p.k)
                        .key("host-grant-screen-recording"),
                )
                .child(
                    Button::new("Relaunch App")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState| {
                            s.relaunch_app();
                        })
                        .build(p.k)
                        .key("host-relaunch-app"),
                ),
        );
    }

    card.child(source_row)
        .child(connect_row)
        .child(
            text(status_line)
                .font(p.mono_metric())
                .color(p.muted())
                .wrap()
                .w_full(),
        )
}

fn kvm_mouse_sharing_card(state: &ViewerState, p: Paint) -> El {
    let snap = &state.engine_snapshot;
    let waiting_ax = state.waiting_for_permission == Some(PermissionKind::Accessibility);
    let missing_ax = state.permissions.is_missing(PermissionKind::Accessibility);
    let kvm_on = state.kvm_enabled || snap.running;
    let focus_remote = matches!(snap.focus, FocusOwner::Remote { .. });

    let (status_label, status_colors) = if waiting_ax {
        ("WAITING FOR PERMISSION", p.warning())
    } else if snap.running && snap.peer_connected && focus_remote {
        ("REMOTE FOCUS", p.info())
    } else if snap.running && snap.peer_connected {
        ("KVM LINKED", p.success())
    } else if kvm_on {
        ("KVM ACTIVE", p.warning())
    } else {
        ("KVM OFF", p.info())
    };

    let mut role_row = row().gap(METRICS.gap_xs).items_center();
    for role in [KvmRole::Sender, KvmRole::Receiver] {
        role_row = role_row.child(
            Button::new(role.label())
                .variant(if state.kvm_role == role {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Neutral
                })
                .on_press(move |s: &mut ViewerState| {
                    s.set_kvm_role(role);
                })
                .build(p.k)
                .key(match role {
                    KvmRole::Sender => "kvm-role-sender",
                    KvmRole::Receiver => "kvm-role-receiver",
                }),
        );
    }

    let mut edge_row = row().gap(METRICS.gap_xs).items_center();
    for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
        edge_row = edge_row.child(
            Button::new(format!("{edge:?}"))
                .variant(if state.kvm_edge == edge {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Neutral
                })
                .on_press(move |s: &mut ViewerState| {
                    s.kvm_edge = edge;
                    s.topology.seam_edge = edge;
                    if s.kvm_enabled {
                        s.start_kvm_from_input();
                    }
                })
                .build(p.k)
                .key(match edge {
                    Edge::Left => "kvm-edge-left",
                    Edge::Right => "kvm-edge-right",
                    Edge::Top => "kvm-edge-top",
                    Edge::Bottom => "kvm-edge-bottom",
                }),
        );
    }

    let addr_placeholder = match state.kvm_role {
        KvmRole::Sender => "Peer IP:24910 (e.g. 192.168.0.65:24910)",
        KvmRole::Receiver => "Bind IP:24910 (e.g. 0.0.0.0:24910)",
    };

    let controls_row = row()
        .w_full()
        .gap(METRICS.gap_sm)
        .items_center()
        .child(
            TextInput::new(&state.kvm_addr_input)
                .label("KVM Endpoint")
                .placeholder(addr_placeholder)
                .width(Some(280.0))
                .on_edit(|s: &mut ViewerState| &mut s.kvm_addr_input)
                .build(p.k)
                .key("kvm-addr-input"),
        )
        .child(
            Button::new(if kvm_on {
                "Disable Mouse Sharing"
            } else {
                "Enable Mouse Sharing"
            })
            .variant(if kvm_on {
                ButtonVariant::Contrast
            } else {
                ButtonVariant::Neutral
            })
            .on_press(|s: &mut ViewerState| {
                s.toggle_kvm();
            })
            .build(p.k)
            .key("kvm-toggle-btn"),
        )
        .child(
            Button::new(if focus_remote {
                "Return Focus to Local"
            } else {
                "Route Focus to Remote"
            })
            .variant(ButtonVariant::Neutral)
            .disabled(!kvm_on)
            .on_press(move |s: &mut ViewerState| {
                let target = if matches!(s.engine_snapshot.focus, FocusOwner::Remote { .. }) {
                    FocusOwner::Local
                } else {
                    FocusOwner::Remote {
                        edge_normalized: 0.5,
                    }
                };
                if let Some(sess) = &s.session {
                    sess.send(SessionCommand::RequestFocus(target));
                } else {
                    let mut next = (*s.engine_snapshot).clone();
                    next.focus = target;
                    s.engine_snapshot = std::sync::Arc::new(next);
                }
            })
            .build(p.k)
            .key("peers-toggle-focus"),
        );

    let mut card = col()
        .key("kvm-sharing-card")
        .w_full()
        .fill(p.bg_panel())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_sm)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(METRICS.gap_sm)
                .child(
                    text("Mouse & Keyboard Sharing (KVM — No Video)")
                        .font(p.title())
                        .color(p.text())
                        .grow(1.0),
                )
                .child(badge(status_label, status_colors.fg, status_colors.bg, p)),
        );

    if missing_ax || waiting_ax {
        let warn = p.warning();
        let ax_title = state
            .permissions
            .display_title(PermissionKind::Accessibility);
        let detail = if waiting_ax {
            format!(
                "Waiting for {} in System Settings -> Privacy & Security -> {ax_title}. Toggle it ON and Mouse Sharing will start automatically (no relaunch needed).",
                state.permissions.responsible_app
            )
        } else {
            state
                .permissions
                .entry(PermissionKind::Accessibility)
                .map_or_else(
                    || PermissionKind::Accessibility.reason().to_owned(),
                    |e| e.detail.clone(),
                )
        };
        card = card.child(
            row()
                .key("kvm-accessibility-banner")
                .w_full()
                .items_center()
                .fill(warn.bg)
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .padding(METRICS.gap_sm)
                .gap(METRICS.gap_sm)
                .child(
                    text(detail)
                        .font(p.mono_metric())
                        .color(warn.fg)
                        .wrap()
                        .grow(1.0),
                )
                .child(
                    Button::new("Grant & Open Settings")
                        .variant(ButtonVariant::Contrast)
                        .on_press(|s: &mut ViewerState| {
                            s.request_permission(PermissionKind::Accessibility);
                        })
                        .build(p.k)
                        .key("kvm-grant-accessibility"),
                )
                .child(
                    Button::new("Reveal in Finder")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState| {
                            s.reveal_app_in_finder();
                        })
                        .build(p.k)
                        .key("kvm-reveal-finder"),
                ),
        );
    }

    card.child(
        row()
            .w_full()
            .items_center()
            .gap(METRICS.gap_md)
            .child(role_row)
            .child(el().grow(1.0))
            .child(edge_row),
    )
    .child(controls_row)
    .child(
        text(format!(
            "Engine: forwarded={} | injected={} | wakeup+send P50={}µs P99={}µs · Hotkeys: Ctrl+Opt+Shift+S (remote) · Ctrl+Opt+Shift+Esc (local)",
            snap.events_forwarded,
            snap.events_injected,
            snap.wakeup_send_p50_us,
            snap.wakeup_send_p99_us,
        ))
        .font(p.mono_metric())
        .color(p.muted())
        .wrap()
        .w_full(),
    )
}

fn peers_view(state: &ViewerState, p: Paint) -> El {
    let t = &state.telemetry;

    col()
        .key("peers-view")
        .w_full()
        .grow(1.0)
        .gap(METRICS.gap_md)
        .child(kvm_mouse_sharing_card(state, p))
        .child(share_host_controls_card(state, p))
        .child(
            col()
                .w_full()
                .fill(p.bg_panel())
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .padding(METRICS.pad_card)
                .gap(METRICS.gap_sm)
                .child(
                    text("Active Video Link & Input-Over-Video Controls")
                        .font(p.title())
                        .color(p.text()),
                )
                .child(
                    text(format!(
                        "Peer: {} | Transport: {} | RTT: {:.2}ms | ABR target: {} kbps (FEC group {}) | Input-over-video sent: {}",
                        t.peer_label,
                        t.transport_label,
                        t.rtt_ms,
                        t.abr_target_kbps,
                        t.fec_group_size,
                        state.input_events_sent
                    ))
                    .font(p.mono_metric())
                    .color(p.muted())
                    .wrap()
                    .w_full(),
                )
                .child(
                    row()
                        .gap(METRICS.gap_sm)
                        .child(
                            Button::new(if state.input_forwarding {
                                "Input-Over-Video: ON"
                            } else {
                                "Input-Over-Video: OFF"
                            })
                            .variant(ButtonVariant::Neutral)
                            .on_press(|s: &mut ViewerState| {
                                let next = !s.input_forwarding;
                                s.set_input_forwarding(next);
                            })
                            .build(p.k)
                            .key("peers-toggle-input"),
                        )
                        .child(
                            Button::new("Force Recovery IDR")
                                .variant(ButtonVariant::Neutral)
                                .on_press(|s: &mut ViewerState| {
                                    s.telemetry.needs_keyframe = true;
                                    if let Some(sess) = &s.session {
                                        sess.send(SessionCommand::ForceKeyframe);
                                    }
                                })
                                .build(p.k)
                                .key("peers-force-idr"),
                        ),
                ),
        )
}

fn permission_entry_row(entry: &PermissionEntry, p: Paint) -> El {
    let kind = entry.kind;
    let (pill_label, colors) = match entry.status {
        PermissionStatus::Granted => ("GRANTED", p.success()),
        PermissionStatus::Missing => ("ACTION NEEDED", p.warning()),
        PermissionStatus::NotApplicable => ("N/A", p.info()),
    };

    let mut badges = row().gap(METRICS.gap_xs).items_center();
    if entry.requires_relaunch && entry.status.is_missing() {
        let info = p.info();
        badges = badges.child(badge("RELAUNCH AFTER GRANT", info.fg, info.bg, p));
    }
    badges = badges.child(badge(pill_label, colors.fg, colors.bg, p));

    let mut actions = row().gap(METRICS.gap_xs).items_center();
    if entry.status.is_missing() {
        let grant_label = if entry.auto_registers_in_settings {
            "Grant & Open Settings"
        } else {
            "Open Settings"
        };
        actions = actions.child(
            Button::new(grant_label)
                .variant(ButtonVariant::Contrast)
                .on_press(move |s: &mut ViewerState| {
                    s.request_permission(kind);
                })
                .build(p.k)
                .key(format!("perm-grant-{}", kind.key())),
        );
    }

    row()
        .key(format!("perm-row-{}", kind.key()))
        .w_full()
        .items_center()
        .fill(p.bg_subtle())
        .border(1.0, p.border())
        .radius(METRICS.radius)
        .padding(METRICS.pad_card)
        .gap(METRICS.gap_md)
        .child(
            col()
                .grow(1.0)
                .gap(4.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(METRICS.gap_sm)
                        .child(text(entry.title()).font(p.title()).color(p.text()))
                        .child(badges),
                )
                .child(
                    text(kind.reason())
                        .font(p.body())
                        .color(p.text())
                        .wrap()
                        .w_full(),
                )
                .child(
                    text(&entry.detail)
                        .font(p.mono_metric())
                        .color(p.muted())
                        .wrap()
                        .w_full(),
                ),
        )
        .child(actions)
}

fn onboarding_view(state: &ViewerState, p: Paint) -> El {
    let report = &state.permissions;
    let missing_count = report
        .entries
        .iter()
        .filter(|e| e.status.is_missing())
        .count();
    let summary_line = if missing_count == 0 {
        format!(
            "All declared OS permissions are ready for {}.",
            report.responsible_app
        )
    } else {
        format!(
            "Responsible app: {} · {} permission(s) need attention. Device Control / Accessibility takes effect immediately; Screen Recording and Full Disk Access take effect after relaunch.",
            report.responsible_app, missing_count
        )
    };
    let bundle_line = report.app_bundle_path.as_deref().map_or_else(
        || "Running from CLI / developer build (grant permissions to your parent terminal or install Plugged-In.app).".to_owned(),
        |path| format!("App bundle: {path}"),
    );

    let mut view_col = col()
        .key("onboarding-view")
        .w_full()
        .grow(1.0)
        .gap(METRICS.gap_sm)
        .child(
            col()
                .w_full()
                .fill(p.bg_panel())
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .padding(METRICS.pad_card)
                .gap(METRICS.gap_sm)
                .child(
                    text(format!("Unified OS Permissions · {}", report.os_label))
                        .font(p.title())
                        .color(p.text()),
                )
                .child(
                    text(summary_line)
                        .font(p.body())
                        .color(p.text())
                        .wrap()
                        .w_full(),
                )
                .child(
                    text(bundle_line)
                        .font(p.mono_metric())
                        .color(p.muted())
                        .wrap()
                        .w_full(),
                )
                .child(
                    row()
                        .gap(METRICS.gap_sm)
                        .child(
                            Button::new("Refresh Status")
                                .variant(ButtonVariant::Contrast)
                                .on_press(|s: &mut ViewerState| {
                                    s.refresh_permissions();
                                })
                                .build(p.k)
                                .key("onboarding-refresh"),
                        )
                        .child(
                            Button::new("Reveal App in Finder")
                                .variant(ButtonVariant::Neutral)
                                .on_press(|s: &mut ViewerState| {
                                    s.reveal_app_in_finder();
                                })
                                .build(p.k)
                                .key("onboarding-reveal-finder"),
                        )
                        .child(
                            Button::new("Relaunch App")
                                .variant(ButtonVariant::Neutral)
                                .on_press(|s: &mut ViewerState| {
                                    s.relaunch_app();
                                })
                                .build(p.k)
                                .key("onboarding-relaunch"),
                        ),
                ),
        );

    for entry in &report.entries {
        view_col = view_col.child(permission_entry_row(entry, p));
    }

    view_col
}

pub(crate) fn view(state: &ViewerState, cx: &mut Cx<ViewerState>) -> El {
    let p = Paint::new(is_dark(state, cx));
    let mut overlays = Vec::new();

    let body = match state.tab {
        ShellTab::Viewer => viewer_view(state, p, &mut overlays),
        ShellTab::Topology => topology_view(state, p),
        ShellTab::Peers => peers_view(state, p),
        ShellTab::Onboarding => onboarding_view(state, p),
    };

    let mut root = col()
        .key("plugged-in-viewer-root")
        .w_full()
        .h_full()
        .fill(p.bg_shell())
        .padding(METRICS.pad_outer)
        .gap(METRICS.gap_sm)
        .on_key_preview(handle_shortcut)
        .child(top_bar(state, p))
        .child(body);

    if let Some(ref notice) = state.notice {
        root = root.child(
            row()
                .key("shell-notice-bar")
                .w_full()
                .items_center()
                .fill(p.bg_panel())
                .border(1.0, p.border())
                .radius(METRICS.radius)
                .px(METRICS.pad_card)
                .py(6.0)
                .gap(METRICS.gap_sm)
                .child(
                    text(notice.as_str())
                        .font(p.mono_metric())
                        .color(p.text())
                        .grow(1.0),
                )
                .child(
                    Button::new("Dismiss")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut ViewerState| {
                            s.notice = None;
                        })
                        .build(p.k)
                        .key("dismiss-notice"),
                ),
        );
    }

    rune_kit::root(root, overlays)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    type SceneCase = (&'static str, fn() -> ViewerState, &'static str);

    #[test]
    fn viewer_scenes_render_cleanly_in_rune_runtime() {
        let scenes: [SceneCase; 7] = [
            ("viewer-live", ViewerState::scene_viewer_live, "native-video-surface"),
            ("viewer-idle", ViewerState::scene_viewer_idle, "hud-bar"),
            ("viewer-degraded", ViewerState::scene_viewer_degraded, "hud-bar"),
            ("topology", ViewerState::scene_topology, "topology-canvas"),
            ("peers", ViewerState::scene_peers, "peers-view"),
            ("onboarding", ViewerState::scene_onboarding, "onboarding-view"),
            ("connect", ViewerState::scene_connect, "viewer-waiting"),
        ];

        for (name, build, expected_key) in scenes {
            for dark in [true, false] {
                let mut rt = Runtime::new(build(), view, (1280.0, 780.0), Env::new(dark, 2.0));
                let _ = rt.frame(0.0);
                assert!(
                    rt.find("shell-top-bar").is_some(),
                    "scene {name} (dark={dark}): missing shell-top-bar"
                );
                assert!(
                    rt.find(expected_key).is_some(),
                    "scene {name} (dark={dark}): missing {expected_key}"
                );
            }
        }
    }

    #[test]
    fn viewer_hud_toggle_and_topology_seam_controls_work() {
        let mut rt = Runtime::new(
            ViewerState::scene_viewer_live(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.find("hud-bar").is_some());
        assert!(rt.find("hardware-cursor-overlay").is_some());

        let click = |rt: &mut Runtime<ViewerState>, key: &str| {
            let (x, y) = rt.find(key).expect("expected element key");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            let _ = rt.frame(0.0);
        };

        click(&mut rt, "tab-topology");
        assert_eq!(rt.state.tab, ShellTab::Topology);

        click(&mut rt, "seam-left");
        assert_eq!(rt.state.topology.seam_edge, Edge::Left);

        let before = rt.state.topology.virtual_display_active;
        click(&mut rt, "toggle-virtual-display");
        assert_ne!(rt.state.topology.virtual_display_active, before);
    }

    #[test]
    fn start_and_stop_sharing_controls_validate_peer_addr() {
        let mut rt = Runtime::new(
            ViewerState::scene_connect(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.find("host-share-card").is_some());
        assert!(!rt.state.host_streaming);

        let click = |rt: &mut Runtime<ViewerState>, key: &str| {
            let (x, y) = rt.find(key).expect("expected element key");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            let _ = rt.frame(0.0);
        };

        // Default pre-filled address is valid -> Start Sharing activates streaming.
        click(&mut rt, "host-start-sharing");
        assert!(rt.state.host_streaming);
        assert_eq!(rt.state.host_target.as_deref(), Some("192.168.0.65:24940"));

        click(&mut rt, "host-stop-sharing");
        assert!(!rt.state.host_streaming);

        // Invalid address rejects cleanly with notice.
        rt.state.peer_addr_input = rune::TextEdit::new("not-an-ip");
        let _ = rt.frame(0.0);
        click(&mut rt, "host-start-sharing");
        assert!(!rt.state.host_streaming);
        assert!(
            rt.state
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("Invalid peer address"))
        );
    }

    #[test]
    fn kvm_sharing_toggle_validates_addr_and_switches_roles() {
        let mut rt = Runtime::new(
            ViewerState::scene_peers(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        assert!(rt.find("kvm-sharing-card").is_some());

        let click = |rt: &mut Runtime<ViewerState>, key: &str| {
            let (x, y) = rt.find(key).expect("expected element key");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            let _ = rt.frame(0.0);
        };

        // Switch role to Receiver -> default address updates to 0.0.0.0:24910.
        click(&mut rt, "kvm-role-receiver");
        assert_eq!(rt.state.kvm_role, KvmRole::Receiver);
        assert_eq!(rt.state.kvm_addr_input.text, "0.0.0.0:24910");

        // Enable/disable toggle cleanly updates state.
        click(&mut rt, "kvm-toggle-btn");
        assert!(!rt.state.kvm_enabled);
        click(&mut rt, "kvm-toggle-btn");
        assert!(rt.state.kvm_enabled);
        assert!(rt.state.engine_snapshot.running);
    }

    #[test]
    fn onboarding_renders_all_unified_permission_rows_and_inline_kvm_banner() {
        let mut rt = Runtime::new(
            ViewerState::scene_onboarding(),
            view,
            (1280.0, 780.0),
            Env::new(true, 2.0),
        );
        let _ = rt.frame(0.0);
        for kind in PermissionKind::ALL {
            assert!(
                rt.find(&format!("perm-row-{}", kind.key())).is_some(),
                "missing permission row for {:?}",
                kind
            );
        }
        assert!(rt.find("onboarding-reveal-finder").is_some());
        assert!(rt.find("onboarding-relaunch").is_some());
        assert!(rt.find("perm-grant-screen-recording").is_some());

        // Clicking Grant in fixture mode flips ScreenRecording to Granted.
        let (x, y) = rt
            .find("perm-grant-screen-recording")
            .expect("grant button");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        let _ = rt.frame(0.0);
        assert!(
            rt.state
                .permissions
                .is_granted(PermissionKind::ScreenRecording)
        );

        // Missing Accessibility surfaces inline banner inside KVM card.
        let mut peers = ViewerState::scene_peers();
        peers.permissions = crate::state::fixture_permission_report(
            PermissionStatus::Missing,
            PermissionStatus::Granted,
            PermissionStatus::Missing,
        );
        let mut rt_peers = Runtime::new(peers, view, (1280.0, 780.0), Env::new(true, 2.0));
        let _ = rt_peers.frame(0.0);
        assert!(rt_peers.find("kvm-accessibility-banner").is_some());
        assert!(rt_peers.find("kvm-grant-accessibility").is_some());
    }
}
