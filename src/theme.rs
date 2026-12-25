//! Semantic design tokens for `plugged-in-desktop` sourced from `rune-theme-opencode`.

use rune::{Color, TextStyle};
use rune_kit::{Kit, StateColors};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Metrics {
    pub(crate) window_w: f32,
    pub(crate) window_h: f32,
    pub(crate) pad_outer: f32,
    pub(crate) pad_card: f32,
    pub(crate) gap_xs: f32,
    pub(crate) gap_sm: f32,
    pub(crate) gap_md: f32,
    pub(crate) radius: f32,
}

pub(crate) const METRICS: Metrics = Metrics {
    window_w: 1280.0,
    window_h: 780.0,
    pad_outer: 16.0,
    pad_card: 12.0,
    gap_xs: 4.0,
    gap_sm: 8.0,
    gap_md: 16.0,
    radius: 8.0,
};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Paint {
    pub(crate) dark: bool,
    pub(crate) k: &'static Kit,
}

impl Paint {
    #[must_use]
    pub(crate) fn new(dark: bool) -> Self {
        Self {
            k: rune_theme_opencode::kit(dark),
            dark,
        }
    }

    #[must_use]
    pub(crate) fn bg_shell(self) -> Color {
        self.k.c.bg_deep
    }

    #[must_use]
    pub(crate) fn bg_panel(self) -> Color {
        self.k.c.bg_base
    }

    #[must_use]
    pub(crate) fn bg_subtle(self) -> Color {
        self.k.c.layer_01
    }

    #[must_use]
    pub(crate) fn border(self) -> Color {
        self.k.c.border_muted
    }

    #[must_use]
    pub(crate) fn text(self) -> Color {
        self.k.c.text_base
    }

    #[must_use]
    pub(crate) fn muted(self) -> Color {
        self.k.c.text_muted
    }

    // Rune mixes in linear light. Cap the luminance of light-mode status ink
    // without changing the hue or washing out the background and border.
    fn status(self, mut colors: StateColors) -> StateColors {
        let luminance = colors.fg.luminance();
        let max_lum = 0.09;
        if !self.dark && luminance > max_lum {
            colors.fg = colors.fg.mix(Color::BLACK, 1.0 - max_lum / luminance);
        }
        colors
    }

    #[must_use]
    pub(crate) fn success(self) -> StateColors {
        self.status(self.k.c.success)
    }

    #[must_use]
    pub(crate) fn warning(self) -> StateColors {
        self.status(self.k.c.warning)
    }

    #[must_use]
    pub(crate) fn danger(self) -> StateColors {
        self.status(self.k.c.danger)
    }

    #[must_use]
    pub(crate) fn info(self) -> StateColors {
        self.status(self.k.c.info)
    }

    /// Muted badge colours for inactive states (idle carrier, idle stress).
    #[must_use]
    pub(crate) fn neutral(self) -> StateColors {
        StateColors {
            bg: self.bg_subtle(),
            fg: self.muted(),
            border: self.border(),
            icon: self.muted(),
        }
    }

    #[must_use]
    pub(crate) fn title(self) -> TextStyle {
        TextStyle {
            size: 16.0,
            tracking: -0.2,
            ..self.k.ty.body_medium
        }
        .lh(22.0)
    }

    /// Body text with extra weight, for a banner's headline.
    #[must_use]
    pub(crate) fn body_strong(self) -> TextStyle {
        self.k.ty.body_medium.lh(20.0)
    }

    #[must_use]
    pub(crate) fn body(self) -> TextStyle {
        self.k.ty.body.lh(20.0)
    }

    #[must_use]
    pub(crate) fn mono_metric(self) -> TextStyle {
        self.k.ty.small_medium.lh(16.0)
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn status_text_has_contrast_on_cards_and_tinted_badges() {
        for dark in [false, true] {
            let p = Paint::new(dark);
            for colors in [p.success(), p.warning(), p.danger(), p.info()] {
                for base in [p.bg_panel(), p.bg_subtle()] {
                    let bg = base.mix(colors.bg, colors.bg.a).luminance();
                    let fg = colors.fg.luminance();
                    let ratio = (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05);
                    assert!(
                        ratio >= 4.5,
                        "dark={dark}, ink={}, contrast={ratio}",
                        colors.fg.hex()
                    );
                }
            }
        }
    }
}
