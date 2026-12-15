#![deny(unsafe_code)]

//! Single-cursor rendering policy and host physical-mouse takeover tracker shared by
//! `plugged-in-desktop` and `somewhere-desktop`.
//!
//! Guarantees that interactive viewing inside the fitted video rectangle never renders two cursors
//! at once (no macOS arrow on top of a `PICR` overlay or baked video cursor), while showing real
//! host cursor shapes via the native OS cursor and switching cleanly to the remote overlay when a
//! physical host mouse moves while the viewer pointer is idle.

/// Default idle window (microseconds) after a local viewer pointer move before a remote host
/// cursor shift triggers host-mouse takeover (`150 ms`).
pub const DEFAULT_TAKEOVER_IDLE_US: u64 = 150_000;

/// Default minimum Euclidean movement in normalised `[0.0, 1.0]` stream coordinates required for
/// a host cursor sample to trigger host-mouse takeover (`2%` of stream span).
pub const DEFAULT_TAKEOVER_DISTANCE: f32 = 0.02;

/// Native canvas cursor shape vocabulary, mapping 1:1 to `rune::Cursor` in viewer crates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CanvasCursorKind {
    #[default]
    Default,
    Text,
    Pointer,
    Grab,
    Grabbing,
    Crosshair,
    ResizeEw,
    ResizeNs,
    ResizeNwse,
    ResizeNesw,
    NotAllowed,
    Wait,
    Copy,
    Alias,
    ContextMenu,
    Hidden,
}

/// Maps a `plugged_in_protocol::CursorShape` wire discriminant (`0..=15`) to [`CanvasCursorKind`].
///
/// Matches `plugged_in_protocol::CursorShape` exactly:
/// `0 = Hidden`, `1 = Arrow`, `2 = IBeam`, `3 = PointingHand`, `4 = OpenHand`, `5 = ClosedHand`,
/// `6 = Crosshair`, `7 = ResizeLeftRight`, `8 = ResizeUpDown`, `9 = ResizeDiagonalNwSe`,
/// `10 = ResizeDiagonalNeSw`, `11 = NotAllowed`, `12 = Wait`, `13 = Copy`, `14 = ContextMenu`,
/// `15 = Alias`. Any unknown or custom code falls back to [`CanvasCursorKind::Default`].
#[must_use]
pub const fn shape_code_to_canvas_cursor(shape_code: u8) -> CanvasCursorKind {
    match shape_code {
        0 => CanvasCursorKind::Hidden,
        1 => CanvasCursorKind::Default,
        2 => CanvasCursorKind::Text,
        3 => CanvasCursorKind::Pointer,
        4 => CanvasCursorKind::Grab,
        5 => CanvasCursorKind::Grabbing,
        6 => CanvasCursorKind::Crosshair,
        7 => CanvasCursorKind::ResizeEw,
        8 => CanvasCursorKind::ResizeNs,
        9 => CanvasCursorKind::ResizeNwse,
        10 => CanvasCursorKind::ResizeNesw,
        11 => CanvasCursorKind::NotAllowed,
        12 => CanvasCursorKind::Wait,
        13 => CanvasCursorKind::Copy,
        14 => CanvasCursorKind::ContextMenu,
        15 => CanvasCursorKind::Alias,
        _ => CanvasCursorKind::Default,
    }
}

/// Complete viewer state needed to decide both the native canvas cursor and whether the remote
/// `PICR` overlay should be mounted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewerCursorInputs {
    /// `true` when interactive input can be forwarded (`false` for `ViewOnly`, `Control Paused`,
    /// connecting, reconnecting, or before the first video frame).
    pub can_send_input: bool,
    /// `true` when Tier 3 FPS pointer lock (`PointerMode::locked()`) is active.
    pub pointer_locked: bool,
    /// `true` when the local viewer pointer is currently inside `FitRect`.
    pub pointer_in_video_rect: bool,
    /// `true` for `CursorOwner::PicrOverlay`; `false` for `CursorOwner::EmbeddedInVideo`.
    pub picr_renders_overlay: bool,
    /// Latest host `PICR` visibility flag.
    pub host_visible: bool,
    /// Latest host `PICR` `CursorShape` wire discriminant (`0` = `Hidden`).
    pub host_shape_code: u8,
    /// `true` when a physical host mouse moved while the viewer pointer was idle.
    pub host_cursor_takeover: bool,
}

/// Resolved single-cursor rendering output for the viewer canvas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewerCursorDecision {
    /// Native OS cursor to apply via `El::cursor(...)` on the video canvas.
    pub canvas_cursor: CanvasCursorKind,
    /// Whether the viewer should mount its remote `PICR` cursor overlay glyph.
    pub mount_remote_overlay: bool,
}

/// Resolves the single-cursor decision table for a screen-sharing viewer canvas.
#[must_use]
pub const fn resolve_viewer_cursor(inputs: ViewerCursorInputs) -> ViewerCursorDecision {
    if inputs.pointer_locked {
        return ViewerCursorDecision {
            canvas_cursor: CanvasCursorKind::Hidden,
            mount_remote_overlay: false,
        };
    }

    let remote_visible = inputs.host_visible && inputs.host_shape_code != 0;

    if !inputs.can_send_input {
        return ViewerCursorDecision {
            canvas_cursor: CanvasCursorKind::Default,
            mount_remote_overlay: inputs.picr_renders_overlay && remote_visible,
        };
    }

    if !inputs.pointer_in_video_rect {
        return ViewerCursorDecision {
            canvas_cursor: CanvasCursorKind::Default,
            mount_remote_overlay: inputs.picr_renders_overlay
                && remote_visible
                && inputs.host_cursor_takeover,
        };
    }

    if !inputs.picr_renders_overlay {
        return ViewerCursorDecision {
            canvas_cursor: CanvasCursorKind::Hidden,
            mount_remote_overlay: false,
        };
    }

    if inputs.host_cursor_takeover && remote_visible {
        return ViewerCursorDecision {
            canvas_cursor: CanvasCursorKind::Hidden,
            mount_remote_overlay: true,
        };
    }

    ViewerCursorDecision {
        canvas_cursor: if !remote_visible {
            CanvasCursorKind::Hidden
        } else {
            shape_code_to_canvas_cursor(inputs.host_shape_code)
        },
        mount_remote_overlay: false,
    }
}

/// Pure tracker detecting when a physical mouse attached to the remote host moves the cursor
/// while the local viewer pointer is idle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HostTakeoverDetector {
    last_local_norm: Option<(f32, f32)>,
    last_local_move_us: u64,
    takeover: bool,
    idle_us: u64,
    distance_threshold: f32,
}

impl Default for HostTakeoverDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl HostTakeoverDetector {
    /// Creates a detector with [`DEFAULT_TAKEOVER_IDLE_US`] (`150 ms`) and
    /// [`DEFAULT_TAKEOVER_DISTANCE`] (`0.02`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_local_norm: None,
            last_local_move_us: 0,
            takeover: false,
            idle_us: DEFAULT_TAKEOVER_IDLE_US,
            distance_threshold: DEFAULT_TAKEOVER_DISTANCE,
        }
    }

    /// Creates a detector with custom idle hold (microseconds) and normalised Euclidean distance
    /// threshold. Non-finite or negative distance thresholds fall back to
    /// [`DEFAULT_TAKEOVER_DISTANCE`].
    #[must_use]
    pub fn with_thresholds(idle_us: u64, distance_threshold: f32) -> Self {
        let distance_threshold = if distance_threshold.is_finite() && distance_threshold >= 0.0 {
            distance_threshold
        } else {
            DEFAULT_TAKEOVER_DISTANCE
        };
        Self {
            last_local_norm: None,
            last_local_move_us: 0,
            takeover: false,
            idle_us,
            distance_threshold,
        }
    }

    /// Returns `true` while physical host-mouse takeover is active.
    #[must_use]
    pub const fn is_takeover(&self) -> bool {
        self.takeover
    }

    /// Returns the last normalised local pointer coordinate recorded via [`Self::on_local_move`].
    #[must_use]
    pub const fn last_local_norm(&self) -> Option<(f32, f32)> {
        self.last_local_norm
    }

    /// Returns the timestamp (`us`) of the last local pointer move.
    #[must_use]
    pub const fn last_local_move_us(&self) -> u64 {
        self.last_local_move_us
    }

    /// Records a local viewer pointer move inside the video stream.
    ///
    /// Clears host takeover and returns `true` iff `takeover` transitioned from `true` to `false`.
    pub fn on_local_move(&mut self, nx: f32, ny: f32, now_us: u64) -> bool {
        if !nx.is_finite() || !ny.is_finite() {
            return false;
        }
        self.last_local_norm = Some((nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0)));
        self.last_local_move_us = now_us;
        let changed = self.takeover;
        self.takeover = false;
        changed
    }

    /// Processes an incoming host `PICR` cursor sample.
    ///
    /// Activates host takeover when the cursor is visible, the local pointer has been idle for at
    /// least `idle_us`, and the host cursor moved farther than `distance_threshold` from the last
    /// local pointer position. Returns `true` iff `takeover` transitioned from `false` to `true`.
    pub fn on_host_sample(&mut self, nx: f32, ny: f32, visible: bool, now_us: u64) -> bool {
        if !visible || self.takeover || !nx.is_finite() || !ny.is_finite() {
            return false;
        }
        let Some((lx, ly)) = self.last_local_norm else {
            return false;
        };
        if now_us < self.last_local_move_us || now_us - self.last_local_move_us < self.idle_us {
            return false;
        }
        let hx = nx.clamp(0.0, 1.0);
        let hy = ny.clamp(0.0, 1.0);
        if (hx - lx).hypot(hy - ly) > self.distance_threshold {
            self.takeover = true;
            return true;
        }
        false
    }

    /// Clears tracked pointer position and takeover state while preserving configured thresholds.
    pub fn reset(&mut self) {
        self.last_local_norm = None;
        self.last_local_move_us = 0;
        self.takeover = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_code_mapping_matches_protocol_cursor_shape_discriminants() {
        let expected = [
            (0, CanvasCursorKind::Hidden),
            (1, CanvasCursorKind::Default),
            (2, CanvasCursorKind::Text),
            (3, CanvasCursorKind::Pointer),
            (4, CanvasCursorKind::Grab),
            (5, CanvasCursorKind::Grabbing),
            (6, CanvasCursorKind::Crosshair),
            (7, CanvasCursorKind::ResizeEw),
            (8, CanvasCursorKind::ResizeNs),
            (9, CanvasCursorKind::ResizeNwse),
            (10, CanvasCursorKind::ResizeNesw),
            (11, CanvasCursorKind::NotAllowed),
            (12, CanvasCursorKind::Wait),
            (13, CanvasCursorKind::Copy),
            (14, CanvasCursorKind::ContextMenu),
            (15, CanvasCursorKind::Alias),
        ];
        for (code, kind) in expected {
            assert_eq!(shape_code_to_canvas_cursor(code), kind, "code={code}");
        }
        assert_eq!(shape_code_to_canvas_cursor(16), CanvasCursorKind::Default);
        assert_eq!(shape_code_to_canvas_cursor(255), CanvasCursorKind::Default);
    }

    #[test]
    fn pointer_locked_always_hides_local_cursor_and_unmounts_overlay() {
        for can_send_input in [false, true] {
            for pointer_in_video_rect in [false, true] {
                for picr_renders_overlay in [false, true] {
                    for host_visible in [false, true] {
                        for host_cursor_takeover in [false, true] {
                            let decision = resolve_viewer_cursor(ViewerCursorInputs {
                                can_send_input,
                                pointer_locked: true,
                                pointer_in_video_rect,
                                picr_renders_overlay,
                                host_visible,
                                host_shape_code: 2,
                                host_cursor_takeover,
                            });
                            assert_eq!(
                                decision,
                                ViewerCursorDecision {
                                    canvas_cursor: CanvasCursorKind::Hidden,
                                    mount_remote_overlay: false,
                                }
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn view_only_and_paused_keep_default_local_cursor_and_show_picr_overlay_when_visible() {
        // PicrOverlay + visible + non-zero shape -> Default + mount overlay.
        assert_eq!(
            resolve_viewer_cursor(ViewerCursorInputs {
                can_send_input: false,
                pointer_locked: false,
                pointer_in_video_rect: true,
                picr_renders_overlay: true,
                host_visible: true,
                host_shape_code: 3,
                host_cursor_takeover: false,
            }),
            ViewerCursorDecision {
                canvas_cursor: CanvasCursorKind::Default,
                mount_remote_overlay: true,
            }
        );

        // Outside video rect in ViewOnly still mounts visible PicrOverlay.
        assert_eq!(
            resolve_viewer_cursor(ViewerCursorInputs {
                can_send_input: false,
                pointer_locked: false,
                pointer_in_video_rect: false,
                picr_renders_overlay: true,
                host_visible: true,
                host_shape_code: 1,
                host_cursor_takeover: false,
            }),
            ViewerCursorDecision {
                canvas_cursor: CanvasCursorKind::Default,
                mount_remote_overlay: true,
            }
        );

        // EmbeddedInVideo or hidden host cursor -> Default + no overlay.
        for (picr, visible, shape) in [(false, true, 1), (true, false, 1), (true, true, 0)] {
            assert_eq!(
                resolve_viewer_cursor(ViewerCursorInputs {
                    can_send_input: false,
                    pointer_locked: false,
                    pointer_in_video_rect: true,
                    picr_renders_overlay: picr,
                    host_visible: visible,
                    host_shape_code: shape,
                    host_cursor_takeover: true,
                }),
                ViewerCursorDecision {
                    canvas_cursor: CanvasCursorKind::Default,
                    mount_remote_overlay: false,
                }
            );
        }
    }

    #[test]
    fn outside_video_rect_keeps_default_cursor_and_only_mounts_overlay_on_host_takeover() {
        // Normal hover over letterbox bar -> Default cursor, no overlay.
        assert_eq!(
            resolve_viewer_cursor(ViewerCursorInputs {
                can_send_input: true,
                pointer_locked: false,
                pointer_in_video_rect: false,
                picr_renders_overlay: true,
                host_visible: true,
                host_shape_code: 2,
                host_cursor_takeover: false,
            }),
            ViewerCursorDecision {
                canvas_cursor: CanvasCursorKind::Default,
                mount_remote_overlay: false,
            }
        );

        // Physical host mouse takeover while viewer pointer rests on letterbox bar -> show overlay.
        assert_eq!(
            resolve_viewer_cursor(ViewerCursorInputs {
                can_send_input: true,
                pointer_locked: false,
                pointer_in_video_rect: false,
                picr_renders_overlay: true,
                host_visible: true,
                host_shape_code: 2,
                host_cursor_takeover: true,
            }),
            ViewerCursorDecision {
                canvas_cursor: CanvasCursorKind::Default,
                mount_remote_overlay: true,
            }
        );

        // EmbeddedInVideo or hidden shape never mounts overlay on letterbox bars.
        for (picr, visible, shape) in [(false, true, 2), (true, false, 2), (true, true, 0)] {
            assert_eq!(
                resolve_viewer_cursor(ViewerCursorInputs {
                    can_send_input: true,
                    pointer_locked: false,
                    pointer_in_video_rect: false,
                    picr_renders_overlay: picr,
                    host_visible: visible,
                    host_shape_code: shape,
                    host_cursor_takeover: true,
                }),
                ViewerCursorDecision {
                    canvas_cursor: CanvasCursorKind::Default,
                    mount_remote_overlay: false,
                }
            );
        }
    }

    #[test]
    fn interactive_inside_video_rect_enforces_single_cursor_across_all_modes() {
        // EmbeddedInVideo: hide local cursor and never mount overlay (only baked video cursor).
        for takeover in [false, true] {
            for visible in [false, true] {
                assert_eq!(
                    resolve_viewer_cursor(ViewerCursorInputs {
                        can_send_input: true,
                        pointer_locked: false,
                        pointer_in_video_rect: true,
                        picr_renders_overlay: false,
                        host_visible: visible,
                        host_shape_code: 2,
                        host_cursor_takeover: takeover,
                    }),
                    ViewerCursorDecision {
                        canvas_cursor: CanvasCursorKind::Hidden,
                        mount_remote_overlay: false,
                    }
                );
            }
        }

        // PicrOverlay local control: native OS cursor adopts host shape, overlay unmounted.
        assert_eq!(
            resolve_viewer_cursor(ViewerCursorInputs {
                can_send_input: true,
                pointer_locked: false,
                pointer_in_video_rect: true,
                picr_renders_overlay: true,
                host_visible: true,
                host_shape_code: 2, // IBeam
                host_cursor_takeover: false,
            }),
            ViewerCursorDecision {
                canvas_cursor: CanvasCursorKind::Text,
                mount_remote_overlay: false,
            }
        );

        // PicrOverlay local control with hidden host cursor -> 0 cursors.
        for (visible, shape) in [(false, 1), (true, 0)] {
            assert_eq!(
                resolve_viewer_cursor(ViewerCursorInputs {
                    can_send_input: true,
                    pointer_locked: false,
                    pointer_in_video_rect: true,
                    picr_renders_overlay: true,
                    host_visible: visible,
                    host_shape_code: shape,
                    host_cursor_takeover: false,
                }),
                ViewerCursorDecision {
                    canvas_cursor: CanvasCursorKind::Hidden,
                    mount_remote_overlay: false,
                }
            );
        }

        // PicrOverlay host takeover while visible -> hide local cursor, mount remote overlay.
        assert_eq!(
            resolve_viewer_cursor(ViewerCursorInputs {
                can_send_input: true,
                pointer_locked: false,
                pointer_in_video_rect: true,
                picr_renders_overlay: true,
                host_visible: true,
                host_shape_code: 3, // PointingHand
                host_cursor_takeover: true,
            }),
            ViewerCursorDecision {
                canvas_cursor: CanvasCursorKind::Hidden,
                mount_remote_overlay: true,
            }
        );

        // PicrOverlay host takeover when host hides cursor -> 0 cursors (neither local nor overlay).
        for (visible, shape) in [(false, 3), (true, 0)] {
            assert_eq!(
                resolve_viewer_cursor(ViewerCursorInputs {
                    can_send_input: true,
                    pointer_locked: false,
                    pointer_in_video_rect: true,
                    picr_renders_overlay: true,
                    host_visible: visible,
                    host_shape_code: shape,
                    host_cursor_takeover: true,
                }),
                ViewerCursorDecision {
                    canvas_cursor: CanvasCursorKind::Hidden,
                    mount_remote_overlay: false,
                }
            );
        }
    }

    #[test]
    fn exhaustive_interactive_inside_fit_rect_never_renders_double_cursor() {
        for pointer_locked in [false, true] {
            for picr_renders_overlay in [false, true] {
                for host_visible in [false, true] {
                    for host_cursor_takeover in [false, true] {
                        for host_shape_code in 0..=20 {
                            let d = resolve_viewer_cursor(ViewerCursorInputs {
                                can_send_input: true,
                                pointer_locked,
                                pointer_in_video_rect: true,
                                picr_renders_overlay,
                                host_visible,
                                host_shape_code,
                                host_cursor_takeover,
                            });
                            let local_visible = d.canvas_cursor != CanvasCursorKind::Hidden;
                            assert!(
                                !(local_visible && d.mount_remote_overlay),
                                "double cursor detected: locked={pointer_locked} picr={picr_renders_overlay} visible={host_visible} takeover={host_cursor_takeover} shape={host_shape_code} -> {d:?}"
                            );
                            if !picr_renders_overlay {
                                assert!(!local_visible && !d.mount_remote_overlay);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn host_takeover_detector_tracks_idle_window_distance_and_local_reclaim() {
        let mut detector = HostTakeoverDetector::new();
        assert!(!detector.is_takeover());
        assert_eq!(detector.last_local_norm(), None);

        // Before any local move, host samples do not claim takeover.
        assert!(!detector.on_host_sample(0.8, 0.8, true, 500_000));
        assert!(!detector.is_takeover());

        // Local pointer moves to centre at t = 1_000_000 us.
        assert!(!detector.on_local_move(0.5, 0.5, 1_000_000));
        assert_eq!(detector.last_local_norm(), Some((0.5, 0.5)));
        assert_eq!(detector.last_local_move_us(), 1_000_000);

        // Host sample inside the 150 ms hold window does not trigger takeover even for a large jump.
        assert!(!detector.on_host_sample(0.9, 0.9, true, 1_149_999));
        assert!(!detector.is_takeover());

        // Past the 150 ms hold, tiny jitter <= 0.02 does not trigger takeover.
        assert!(!detector.on_host_sample(0.51, 0.51, true, 1_200_000));
        assert!(!detector.is_takeover());
        // Exact threshold boundary (dx = 0.02, dy = 0.0) does not trigger (strict `>`).
        assert!(!detector.on_host_sample(0.52, 0.5, true, 1_200_000));
        assert!(!detector.is_takeover());

        // Invisible host sample past hold with large distance does not trigger takeover.
        assert!(!detector.on_host_sample(0.9, 0.9, false, 1_200_000));
        assert!(!detector.is_takeover());

        // Visible host sample past hold with distance > 0.02 triggers takeover (returns true once).
        assert!(detector.on_host_sample(0.53, 0.5, true, 1_150_000));
        assert!(detector.is_takeover());

        // Subsequent host samples while already in takeover report no change.
        assert!(!detector.on_host_sample(0.7, 0.7, true, 1_300_000));
        assert!(detector.is_takeover());

        // Local pointer move reclaims control and reports change once.
        assert!(detector.on_local_move(0.6, 0.6, 1_400_000));
        assert!(!detector.is_takeover());
        assert!(!detector.on_local_move(0.61, 0.6, 1_410_000));
        assert!(!detector.is_takeover());

        // Reset clears tracked position and takeover while keeping thresholds.
        assert!(detector.on_host_sample(0.1, 0.1, true, 1_600_000));
        assert!(detector.is_takeover());
        detector.reset();
        assert!(!detector.is_takeover());
        assert_eq!(detector.last_local_norm(), None);
        assert_eq!(detector.last_local_move_us(), 0);
    }

    #[test]
    fn host_takeover_detector_custom_thresholds_and_non_finite_inputs() {
        let mut detector = HostTakeoverDetector::with_thresholds(50_000, 0.05);
        assert!(!detector.on_local_move(f32::NAN, 0.5, 100_000));
        assert_eq!(detector.last_local_norm(), None);

        assert!(!detector.on_local_move(0.2, 0.2, 100_000));
        // Out-of-order clock timestamp never falsely triggers takeover.
        assert!(!detector.on_host_sample(0.9, 0.9, true, 50_000));
        // Non-finite host sample is ignored.
        assert!(!detector.on_host_sample(f32::INFINITY, 0.9, true, 200_000));
        // Distance 0.04 <= 0.05 does not trigger.
        assert!(!detector.on_host_sample(0.24, 0.2, true, 150_000));
        // Distance > 0.05 at exact 50 ms idle triggers.
        assert!(detector.on_host_sample(0.26, 0.2, true, 150_000));

        // Reset preserves custom thresholds.
        detector.reset();
        assert!(!detector.on_local_move(0.2, 0.2, 200_000));
        assert!(detector.on_host_sample(0.26, 0.2, true, 250_000));

        // Negative or NaN thresholds fall back to DEFAULT_TAKEOVER_DISTANCE.
        let mut fallback = HostTakeoverDetector::with_thresholds(0, -1.0);
        assert!(!fallback.on_local_move(0.5, 0.5, 10));
        assert!(!fallback.on_host_sample(0.51, 0.5, true, 10));
        assert!(fallback.on_host_sample(0.53, 0.5, true, 10));
    }
}
