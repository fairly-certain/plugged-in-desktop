#![deny(unsafe_code)]

//! Pure Rune `WheelEvent` normalisation into `plugged-in` wire scroll actions.
//!
//! Keeps `plugged-in-desktop` and `somewhere-desktop` on one tested translation path for:
//! - Discrete notched wheel scrolling (cancelling Rune's platform `LINE_POINTS` scaling so one
//!   physical wheel detent encodes as `120` v120 units instead of `4800` on macOS).
//! - Continuous trackpad scrolling (packing finger-contact `ScrollPhase` into the low byte and
//!   inertial `momentum_phase` into the high byte, honouring `cancelled`).
//! - Embedded-card letterbox pass-through and pre-scroll `MouseAbs` synchronisation.

use crate::geometry::local_to_stream_norm;

/// Rune `LINE_POINTS` scale on macOS and Windows (`1.0` wheel line = `40.0` view points).
pub const LINE_POINTS_DEFAULT: f32 = 40.0;
/// Rune `LINE_POINTS` scale on Linux (`1.0` wheel line = `120.0` view points).
pub const LINE_POINTS_LINUX: f32 = 120.0;
/// Protocol v120 units per discrete wheel detent (`InputKind::ScrollDiscrete`).
pub const DISCRETE_UNITS_PER_DETENT: f32 = 120.0;
/// Fixed-point Q24.8 scale for continuous trackpad deltas (`InputKind::ScrollContinuous`).
pub const CONTINUOUS_Q24_8_SCALE: f32 = 256.0;

/// Wire `ScrollPhase::None` discriminant.
pub const SCROLL_PHASE_NONE: u8 = 0;
/// Wire `ScrollPhase::MayBegin` discriminant.
pub const SCROLL_PHASE_MAY_BEGIN: u8 = 1;
/// Wire `ScrollPhase::Began` discriminant.
pub const SCROLL_PHASE_BEGAN: u8 = 2;
/// Wire `ScrollPhase::Changed` discriminant.
pub const SCROLL_PHASE_CHANGED: u8 = 3;
/// Wire `ScrollPhase::Ended` discriminant.
pub const SCROLL_PHASE_ENDED: u8 = 4;
/// Wire `ScrollPhase::Cancelled` discriminant.
pub const SCROLL_PHASE_CANCELLED: u8 = 5;

/// Gesture lifecycle phase matching Rune's `GesturePhase`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WheelGesturePhase {
    Began,
    #[default]
    Moved,
    Ended,
}

/// Platform-neutral snapshot of a Rune `WheelEvent` for pure encoding.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WheelInput {
    /// Canvas-local pointer X coordinate in logical points.
    pub x: f32,
    /// Canvas-local pointer Y coordinate in logical points.
    pub y: f32,
    /// Rune `WheelEvent` horizontal delta in view points.
    pub dx: f32,
    /// Rune `WheelEvent` vertical delta in view points.
    pub dy: f32,
    /// Raw vertical wheel notches from Rune `WheelEvent.ticks`.
    pub ticks: Option<f32>,
    /// `true` for continuous trackpad scrolling, `false` for discrete notched mouse wheels.
    pub precise: bool,
    /// Gesture phase reported by Rune.
    pub phase: WheelGesturePhase,
    /// `true` when this packet belongs to inertial post-lift momentum scrolling.
    pub momentum: bool,
    /// `true` when the platform cancelled the scroll gesture.
    pub cancelled: bool,
    /// `true` when running on a Linux viewer (`LINE_POINTS = 120.0`); `false` on macOS/Windows
    /// (`LINE_POINTS = 40.0`).
    pub is_linux_viewer: bool,
}

/// Routing policy for wheel events landing outside the fitted video rectangle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WheelRouting {
    /// When `true` (embedded card mode), wheel events on letterbox/pillarbox bars return
    /// [`WheelEncodeOutcome::Ignored`] so outer scroll panes handle them.
    /// When `false` (fullscreen/focus mode), wheel events are still forwarded.
    pub pass_through_letterbox: bool,
}

/// Ordered wire input action produced by [`encode_wheel_event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelWireAction {
    /// Absolute pointer sync (`0..=65535`) emitted before scrolling when the pointer moved or was
    /// not yet synced at gesture start / discrete notch.
    MouseAbs { ax: u16, ay: u16 },
    /// Continuous trackpad scroll: `packed_code = scroll_phase | (momentum_phase << 8)`,
    /// `dx` and `dy` in Q24.8 fixed-point (`1/256` view point).
    ScrollContinuous { packed_code: u16, dx: i32, dy: i32 },
    /// Discrete notched wheel scroll in v120 units (`120` = 1 detent).
    ScrollDiscrete { dx: i32, dy: i32 },
}

/// Result of normalising a Rune `WheelEvent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelEncodeOutcome {
    /// Handler should return `false` without forwarding (for example, pointer in letterbox bars
    /// when `pass_through_letterbox` is `true`).
    Ignored,
    /// Handler should forward `actions[..count]` in order and return `true`.
    ///
    /// `synced_abs` carries the resulting synced absolute coordinate (`Some((ax, ay))` if a new
    /// `MouseAbs` was emitted, otherwise `last_synced_abs` unchanged).
    Handled {
        actions: [Option<WheelWireAction>; 2],
        count: usize,
        synced_abs: Option<(u16, u16)>,
    },
}

#[inline]
fn round_f32_to_i32(value: f32) -> i32 {
    if !value.is_finite() {
        return if value.is_nan() {
            0
        } else if value.is_sign_positive() {
            i32::MAX
        } else {
            i32::MIN
        };
    }
    value.round().clamp(i32::MIN as f32, i32::MAX as f32) as i32
}

#[inline]
const fn pack_continuous_phase(phase: WheelGesturePhase, momentum: bool, cancelled: bool) -> u16 {
    let phase_byte = if cancelled {
        SCROLL_PHASE_CANCELLED
    } else {
        match phase {
            WheelGesturePhase::Began => SCROLL_PHASE_BEGAN,
            WheelGesturePhase::Moved => SCROLL_PHASE_CHANGED,
            WheelGesturePhase::Ended => SCROLL_PHASE_ENDED,
        }
    };
    if momentum {
        (phase_byte as u16) << 8
    } else {
        phase_byte as u16
    }
}

/// Normalises a Rune `WheelEvent` into ordered `plugged-in` wire actions.
#[must_use]
pub fn encode_wheel_event(
    input: WheelInput,
    viewport_w: f32,
    viewport_h: f32,
    stream_w: u32,
    stream_h: u32,
    last_synced_abs: Option<(u16, u16)>,
    routing: WheelRouting,
) -> WheelEncodeOutcome {
    let mapped = local_to_stream_norm(input.x, input.y, viewport_w, viewport_h, stream_w, stream_h);
    if mapped.is_none() && routing.pass_through_letterbox {
        return WheelEncodeOutcome::Ignored;
    }

    let mut actions = [None, None];
    let mut count = 0;
    let mut synced_abs = last_synced_abs;

    if let Some((_, _, ax, ay)) = mapped
        && (input.phase == WheelGesturePhase::Began || !input.precise)
        && last_synced_abs != Some((ax, ay))
    {
        actions[count] = Some(WheelWireAction::MouseAbs { ax, ay });
        count += 1;
        synced_abs = Some((ax, ay));
    }

    let scroll_action = if input.precise {
        let packed_code = pack_continuous_phase(input.phase, input.momentum, input.cancelled);
        let dx = round_f32_to_i32(input.dx * CONTINUOUS_Q24_8_SCALE);
        let dy = round_f32_to_i32(input.dy * CONTINUOUS_Q24_8_SCALE);
        WheelWireAction::ScrollContinuous {
            packed_code,
            dx,
            dy,
        }
    } else {
        let line_points = if input.is_linux_viewer {
            LINE_POINTS_LINUX
        } else {
            LINE_POINTS_DEFAULT
        };
        let ticks_y = input
            .ticks
            .filter(|&t| t.is_finite() && (t != 0.0 || input.dy == 0.0))
            .unwrap_or(input.dy / line_points);
        let ticks_x = input.dx / line_points;
        let dx = round_f32_to_i32(ticks_x * DISCRETE_UNITS_PER_DETENT);
        let dy = round_f32_to_i32(ticks_y * DISCRETE_UNITS_PER_DETENT);
        WheelWireAction::ScrollDiscrete { dx, dy }
    };

    actions[count] = Some(scroll_action);
    count += 1;

    WheelEncodeOutcome::Handled {
        actions,
        count,
        synced_abs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEW_W: f32 = 2000.0;
    const VIEW_H: f32 = 1000.0;
    const STREAM_W: u32 = 1920;
    const STREAM_H: u32 = 1080;

    fn center_input() -> WheelInput {
        WheelInput {
            x: 1000.0,
            y: 500.0,
            ..WheelInput::default()
        }
    }

    #[test]
    fn macos_discrete_wheel_single_notch_encodes_as_120_not_4800() {
        let input = WheelInput {
            dy: 40.0,
            ticks: Some(1.0),
            precise: false,
            is_linux_viewer: false,
            ..center_input()
        };
        let outcome = encode_wheel_event(
            input,
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            Some((32768, 32768)),
            WheelRouting {
                pass_through_letterbox: true,
            },
        );
        assert_eq!(
            outcome,
            WheelEncodeOutcome::Handled {
                actions: [
                    Some(WheelWireAction::ScrollDiscrete { dx: 0, dy: 120 }),
                    None
                ],
                count: 1,
                synced_abs: Some((32768, 32768)),
            }
        );
    }

    #[test]
    fn discrete_wheel_without_ticks_divides_by_platform_line_points() {
        // macOS/Windows: LINE_POINTS = 40.0 -> 40.0 pt = 1 detent = 120 v120.
        let mac = encode_wheel_event(
            WheelInput {
                dx: -40.0,
                dy: 80.0,
                ticks: None,
                precise: false,
                is_linux_viewer: false,
                ..center_input()
            },
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            Some((32768, 32768)),
            WheelRouting::default(),
        );
        assert_eq!(
            mac,
            WheelEncodeOutcome::Handled {
                actions: [
                    Some(WheelWireAction::ScrollDiscrete { dx: -120, dy: 240 }),
                    None
                ],
                count: 1,
                synced_abs: Some((32768, 32768)),
            }
        );

        // Linux: LINE_POINTS = 120.0 -> 120.0 pt = 1 detent = 120 v120.
        let linux = encode_wheel_event(
            WheelInput {
                dx: 60.0,
                dy: -120.0,
                ticks: None,
                precise: false,
                is_linux_viewer: true,
                ..center_input()
            },
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            Some((32768, 32768)),
            WheelRouting::default(),
        );
        assert_eq!(
            linux,
            WheelEncodeOutcome::Handled {
                actions: [
                    Some(WheelWireAction::ScrollDiscrete { dx: 60, dy: -120 }),
                    None
                ],
                count: 1,
                synced_abs: Some((32768, 32768)),
            }
        );
    }

    #[test]
    fn discrete_wheel_zero_ticks_with_nonzero_dy_falls_back_to_line_points() {
        let outcome = encode_wheel_event(
            WheelInput {
                dy: 40.0,
                ticks: Some(0.0),
                precise: false,
                is_linux_viewer: false,
                ..center_input()
            },
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            Some((32768, 32768)),
            WheelRouting::default(),
        );
        assert_eq!(
            outcome,
            WheelEncodeOutcome::Handled {
                actions: [
                    Some(WheelWireAction::ScrollDiscrete { dx: 0, dy: 120 }),
                    None
                ],
                count: 1,
                synced_abs: Some((32768, 32768)),
            }
        );
    }

    #[test]
    fn discrete_wheel_prefers_fractional_ticks_and_honours_zero_dy() {
        let frac = encode_wheel_event(
            WheelInput {
                dy: 20.0,
                ticks: Some(0.5),
                precise: false,
                is_linux_viewer: false,
                ..center_input()
            },
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            Some((32768, 32768)),
            WheelRouting::default(),
        );
        assert_eq!(
            frac,
            WheelEncodeOutcome::Handled {
                actions: [
                    Some(WheelWireAction::ScrollDiscrete { dx: 0, dy: 60 }),
                    None
                ],
                count: 1,
                synced_abs: Some((32768, 32768)),
            }
        );

        // Horizontal-only wheel with ticks == Some(0.0) and dy == 0.0 stays dy == 0.
        let horiz = encode_wheel_event(
            WheelInput {
                dx: 40.0,
                dy: 0.0,
                ticks: Some(0.0),
                precise: false,
                is_linux_viewer: false,
                ..center_input()
            },
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            Some((32768, 32768)),
            WheelRouting::default(),
        );
        assert_eq!(
            horiz,
            WheelEncodeOutcome::Handled {
                actions: [
                    Some(WheelWireAction::ScrollDiscrete { dx: 120, dy: 0 }),
                    None
                ],
                count: 1,
                synced_abs: Some((32768, 32768)),
            }
        );
    }

    #[test]
    fn continuous_scroll_packs_finger_and_momentum_phases_separately() {
        let cases = [
            (WheelGesturePhase::Began, false, false, 0x0002_u16),
            (WheelGesturePhase::Moved, false, false, 0x0003_u16),
            (WheelGesturePhase::Ended, false, false, 0x0004_u16),
            (WheelGesturePhase::Began, false, true, 0x0005_u16),
            (WheelGesturePhase::Moved, false, true, 0x0005_u16),
            (WheelGesturePhase::Ended, false, true, 0x0005_u16),
            (WheelGesturePhase::Began, true, false, 0x0200_u16),
            (WheelGesturePhase::Moved, true, false, 0x0300_u16),
            (WheelGesturePhase::Ended, true, false, 0x0400_u16),
            (WheelGesturePhase::Ended, true, true, 0x0500_u16),
        ];

        for (phase, momentum, cancelled, expected_code) in cases {
            let outcome = encode_wheel_event(
                WheelInput {
                    dx: 1.5,
                    dy: -2.25,
                    precise: true,
                    phase,
                    momentum,
                    cancelled,
                    ..center_input()
                },
                VIEW_W,
                VIEW_H,
                STREAM_W,
                STREAM_H,
                Some((32768, 32768)),
                WheelRouting::default(),
            );
            assert_eq!(
                outcome,
                WheelEncodeOutcome::Handled {
                    actions: [
                        Some(WheelWireAction::ScrollContinuous {
                            packed_code: expected_code,
                            dx: 384,
                            dy: -576,
                        }),
                        None
                    ],
                    count: 1,
                    synced_abs: Some((32768, 32768)),
                },
                "phase={phase:?} momentum={momentum} cancelled={cancelled}"
            );
        }
    }

    #[test]
    fn letterbox_routing_ignores_in_embedded_mode_and_forwards_in_fullscreen() {
        // Wide 2000x1000 viewport showing 16:9 has left/right pillarbox bars of ~111.11 pt.
        let bar_input = WheelInput {
            x: 20.0,
            y: 500.0,
            dy: 40.0,
            ticks: Some(1.0),
            precise: false,
            ..WheelInput::default()
        };

        let embedded = encode_wheel_event(
            bar_input,
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            None,
            WheelRouting {
                pass_through_letterbox: true,
            },
        );
        assert_eq!(embedded, WheelEncodeOutcome::Ignored);

        let fullscreen = encode_wheel_event(
            bar_input,
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            Some((1234, 5678)),
            WheelRouting {
                pass_through_letterbox: false,
            },
        );
        assert_eq!(
            fullscreen,
            WheelEncodeOutcome::Handled {
                actions: [
                    Some(WheelWireAction::ScrollDiscrete { dx: 0, dy: 120 }),
                    None
                ],
                count: 1,
                synced_abs: Some((1234, 5678)),
            }
        );
    }

    #[test]
    fn mouse_abs_sync_prepends_on_began_or_discrete_when_position_differs() {
        // Continuous Began with no prior sync emits MouseAbs then ScrollContinuous.
        let began = encode_wheel_event(
            WheelInput {
                dy: -10.0,
                precise: true,
                phase: WheelGesturePhase::Began,
                ..center_input()
            },
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            None,
            WheelRouting::default(),
        );
        assert_eq!(
            began,
            WheelEncodeOutcome::Handled {
                actions: [
                    Some(WheelWireAction::MouseAbs {
                        ax: 32768,
                        ay: 32768
                    }),
                    Some(WheelWireAction::ScrollContinuous {
                        packed_code: 0x0002,
                        dx: 0,
                        dy: -2560,
                    }),
                ],
                count: 2,
                synced_abs: Some((32768, 32768)),
            }
        );

        // Continuous Moved at a different position does NOT emit MouseAbs.
        let moved = encode_wheel_event(
            WheelInput {
                x: 1100.0,
                y: 500.0,
                dy: -5.0,
                precise: true,
                phase: WheelGesturePhase::Moved,
                ..WheelInput::default()
            },
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            Some((32768, 32768)),
            WheelRouting::default(),
        );
        assert_eq!(
            moved,
            WheelEncodeOutcome::Handled {
                actions: [
                    Some(WheelWireAction::ScrollContinuous {
                        packed_code: 0x0003,
                        dx: 0,
                        dy: -1280,
                    }),
                    None,
                ],
                count: 1,
                synced_abs: Some((32768, 32768)),
            }
        );

        // Discrete wheel at a different position DOES prepend MouseAbs even with phase == Moved.
        let discrete = encode_wheel_event(
            WheelInput {
                dy: 40.0,
                ticks: Some(1.0),
                precise: false,
                phase: WheelGesturePhase::Moved,
                ..center_input()
            },
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            Some((1000, 1000)),
            WheelRouting::default(),
        );
        assert_eq!(
            discrete,
            WheelEncodeOutcome::Handled {
                actions: [
                    Some(WheelWireAction::MouseAbs {
                        ax: 32768,
                        ay: 32768
                    }),
                    Some(WheelWireAction::ScrollDiscrete { dx: 0, dy: 120 }),
                ],
                count: 2,
                synced_abs: Some((32768, 32768)),
            }
        );
    }

    #[test]
    fn non_finite_and_extreme_deltas_saturate_safely() {
        let nan_out = encode_wheel_event(
            WheelInput {
                dx: f32::NAN,
                dy: f32::NAN,
                ticks: Some(f32::NAN),
                precise: false,
                ..center_input()
            },
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            Some((32768, 32768)),
            WheelRouting::default(),
        );
        assert_eq!(
            nan_out,
            WheelEncodeOutcome::Handled {
                actions: [Some(WheelWireAction::ScrollDiscrete { dx: 0, dy: 0 }), None],
                count: 1,
                synced_abs: Some((32768, 32768)),
            }
        );

        let inf_out = encode_wheel_event(
            WheelInput {
                dx: f32::INFINITY,
                dy: f32::NEG_INFINITY,
                precise: true,
                phase: WheelGesturePhase::Moved,
                ..center_input()
            },
            VIEW_W,
            VIEW_H,
            STREAM_W,
            STREAM_H,
            Some((32768, 32768)),
            WheelRouting::default(),
        );
        assert_eq!(
            inf_out,
            WheelEncodeOutcome::Handled {
                actions: [
                    Some(WheelWireAction::ScrollContinuous {
                        packed_code: 0x0003,
                        dx: i32::MAX,
                        dy: i32::MIN,
                    }),
                    None,
                ],
                count: 1,
                synced_abs: Some((32768, 32768)),
            }
        );
    }
}
