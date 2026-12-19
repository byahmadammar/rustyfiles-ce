//! The shadow that keeps an icon's name readable on any wallpaper. Pure: the numbers, and the arithmetic that checks them.
//!
//! WHAT EXPLORER DOES. The names on its desktop are white with a soft dark shadow, so that they read on a white photograph as well as
//! on a black one. GPUI draws text with no shadow of its own and a blur pass per label would cost a texture per name every frame, so
//! the shadow is the same text drawn a few times in translucent black under the white one, shifted by about a pixel (the view does
//! that; see `DesktopView::label_line`). Each copy is one more run of glyphs from the text system's cache: no blur, no offscreen
//! pass, nothing that is worked out per frame (the view is drawn when something changed, not on a timer).
//!
//! WHY THESE COPIES. Explorer's shadow is one blurred copy shifted right and down, so the dark is deepest at the bottom right
//! and falls off on every side — a soft blob hugging the glyphs. GPUI has no blur, so the blob is nine copies at under a pixel
//! of shift: a strong one in place, neighbours around it, the (1, 1) corner strongest of the shifted ones. A pixel under a
//! stroke is covered by most of them, which is what the contrast figures below are computed from. A few *sharp* copies pushed a
//! full pixel or more away (the first attempt here) left the top edge of the letters bare — on a light wallpaper the white tops
//! melted into the picture — and threw a displaced ghost at the bottom right; the sub-pixel spread darkens the footprint itself.
//!
//! THEMES. The ink is the same in the light and the dark theme: the name sits on the user's picture, not on a surface of the theme.
//! A selected name sits on the selection fill (the accent at a third of its strength over the picture), and the same shadow is under
//! it.

/// One translucent black copy of the text: its shift in canvas pixels (the view multiplies by the shown scale, never less than 0.6 of
/// a logical pixel) and its opacity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layer {
    pub dx: f32,
    pub dy: f32,
    pub alpha: f32,
}

/// The copies, drawn first (lowest first if several share a spot). The blob in place, its neighbours at half a pixel, the
/// bottom-right corner strongest. This is the same nine copies the view draws (`LABEL_HALO` in `view.rs`); the two lists are
/// kept in step by hand.
pub const LAYERS: [Layer; 9] = [
    Layer {
        dx: 0.0,
        dy: 0.0,
        alpha: 0.50,
    },
    Layer {
        dx: 0.5,
        dy: 0.5,
        alpha: 0.42,
    },
    Layer {
        dx: -0.5,
        dy: 0.5,
        alpha: 0.22,
    },
    Layer {
        dx: 0.5,
        dy: -0.5,
        alpha: 0.16,
    },
    Layer {
        dx: -0.5,
        dy: -0.5,
        alpha: 0.10,
    },
    Layer {
        dx: 0.8,
        dy: 0.8,
        alpha: 0.14,
    },
    Layer {
        dx: 0.0,
        dy: 0.8,
        alpha: 0.20,
    },
    Layer {
        dx: 0.8,
        dy: 0.0,
        alpha: 0.10,
    },
    Layer {
        dx: -0.8,
        dy: 0.0,
        alpha: 0.06,
    },
];

/// The opacity of the white text on top.
pub const TEXT_ALPHA: f32 = 1.0;

/// Never shift by less than this many logical pixels (a pixel at the shown scale of a small preview would vanish).
pub const MIN_UNIT: f32 = 0.6;

/// The shift of a layer in logical pixels, for `unit` logical pixels per canvas pixel.
pub fn shifted(layer: Layer, unit: f32) -> (f32, f32) {
    let u = unit.max(MIN_UNIT);
    (layer.dx * u, layer.dy * u)
}

/// How dark the pixel under a stroke gets (0 = untouched, 1 = black): the copies sit within a pixel of the glyphs, so a pixel
/// under the white letters is reached by nearly all of them and the darkness adds up as `1 - product(1 - alpha)`. It is an
/// upper bound — a pixel at a glyph edge is missed by the copies shifted away from it — which is why the tests keep a margin
/// over the contrast floor instead of meeting it exactly.
pub fn edge_darkness() -> f32 {
    1.0 - LAYERS.iter().map(|l| 1.0 - l.alpha).product::<f32>()
}

fn linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Relative luminance (WCAG) of an sRGB colour, each channel 0..1.
pub fn luminance(rgb: (f32, f32, f32)) -> f32 {
    0.2126 * linear(rgb.0) + 0.7152 * linear(rgb.1) + 0.0722 * linear(rgb.2)
}

/// WCAG contrast ratio of two luminances.
pub fn contrast(a: f32, b: f32) -> f32 {
    let (hi, lo) = if a > b { (a, b) } else { (b, a) };
    (hi + 0.05) / (lo + 0.05)
}

/// The contrast of the white text against the picture right beside a stroke, where the picture is the colour `bg`: the shadow
/// darkens it by [`edge_darkness`].
///
/// THIS IS A MODEL, NOT A PICTURE. It scales LINEAR light by `1 - darkness`; the renderer blends translucent black over the
/// sRGB-ENCODED values, which darkens a mid tone far more in linear terms (a factor of `(1 - d)^2.4`, see [`contrast_encoded_blend`]),
/// so this figure is the cautious one. What it does not model: the antialiased edge of a glyph (partial coverage), the 0.6 floor of the
/// shift at small scales. The look on a real wallpaper is a live check, not something these numbers decide.
pub fn contrast_beside_strokes(bg: (f32, f32, f32)) -> f32 {
    let under = luminance(bg) * (1.0 - edge_darkness());
    contrast(luminance((TEXT_ALPHA, TEXT_ALPHA, TEXT_ALPHA)), under)
}

/// The same contrast with the shadow blended the way the renderer does it: translucent black over the sRGB-encoded channels.
pub fn contrast_encoded_blend(bg: (f32, f32, f32)) -> f32 {
    let keep = 1.0 - edge_darkness();
    contrast(
        luminance((TEXT_ALPHA, TEXT_ALPHA, TEXT_ALPHA)),
        luminance((bg.0 * keep, bg.1 * keep, bg.2 * keep)),
    )
}

/// The colour of the selection fill over the picture `bg`: `accent` at `alpha` (the view's `sel_bg`).
pub fn selected_over(bg: (f32, f32, f32), accent: (f32, f32, f32), alpha: f32) -> (f32, f32, f32) {
    let mix = |b: f32, a: f32| b * (1.0 - alpha) + a * alpha;
    (
        mix(bg.0, accent.0),
        mix(bg.1, accent.1),
        mix(bg.2, accent.2),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE: (f32, f32, f32) = (1.0, 1.0, 1.0);
    const MID: (f32, f32, f32) = (0.5, 0.5, 0.5);
    const BLACK: (f32, f32, f32) = (0.0, 0.0, 0.0);

    #[test]
    fn the_blob_under_the_text_is_dark_enough_and_stays_close_to_the_glyphs() {
        // the copies sit within a pixel of the text, like Explorer's blurred drop: under a stroke nearly every copy lands, so
        // the pixel there darkens by about 1 - product(1 - alpha); nothing is pushed a full pixel or more away, which is what
        // threw a displaced ghost copy past the bottom-right edge and left the top edge bare
        let under: f32 = 1.0 - LAYERS.iter().map(|l| 1.0 - l.alpha).product::<f32>();
        assert!(under >= 0.55, "{under}");
        assert!(
            LAYERS
                .iter()
                .all(|l| l.dx.abs() <= 0.8 && l.dy.abs() <= 0.8),
            "sub-pixel shifts only: no displaced ghost"
        );
        let down_right: f32 = 1.0
            - LAYERS
                .iter()
                .filter(|l| l.dx >= 0.0 && l.dy >= 0.0)
                .map(|l| 1.0 - l.alpha)
                .product::<f32>();
        let up_left: f32 = 1.0
            - LAYERS
                .iter()
                .filter(|l| l.dx < 0.0 && l.dy < 0.0)
                .map(|l| 1.0 - l.alpha)
                .product::<f32>();
        assert!(
            down_right > up_left,
            "deepest to the bottom right, like Explorer's drop: {down_right} vs {up_left}"
        );
    }

    #[test]
    fn the_name_reads_on_white_on_a_mid_tone_and_on_black() {
        // 3:1 is the WCAG floor for large text; the names are small, and Explorer's own shadow gives about that on white
        assert!(
            contrast_beside_strokes(WHITE) >= 3.5,
            "{}",
            contrast_beside_strokes(WHITE)
        );
        assert!(
            contrast_beside_strokes(MID) >= 7.0,
            "{}",
            contrast_beside_strokes(MID)
        );
        assert!(
            contrast_beside_strokes(BLACK) >= 15.0,
            "{}",
            contrast_beside_strokes(BLACK)
        );
        // and the shadow is no worse for any grey in between
        for g in 0..=20 {
            let v = g as f32 / 20.0;
            assert!(contrast_beside_strokes((v, v, v)) >= 3.5, "grey {v}");
        }
        // a saturated light picture (yellow, cyan) is the hard case after white
        for bg in [(1.0, 1.0, 0.0), (0.0, 1.0, 1.0), (1.0, 0.9, 0.2)] {
            assert!(contrast_beside_strokes(bg) >= 3.5, "{bg:?}");
        }
    }

    #[test]
    fn the_linear_model_is_the_cautious_one() {
        // blending over encoded values never gives a lower contrast than the figure the other tests hold to
        for g in 0..=20 {
            let v = g as f32 / 20.0;
            assert!(
                contrast_encoded_blend((v, v, v)) >= contrast_beside_strokes((v, v, v)) - 1e-4,
                "grey {v}"
            );
        }
        assert!(contrast_encoded_blend(WHITE) >= 3.5);
    }

    #[test]
    fn the_sharp_copies_pushed_a_pixel_away_left_the_top_edge_bare() {
        // the previous attempt: three copies a full pixel or more right/down and none in place. Under a stroke they stack to
        // the same darkness, so the contrast model cannot tell them apart — but they darken nothing at the glyphs' top and
        // left edges, and on a light wallpaper the white tops melted into the picture there.
        let sharp = [
            (1.0f32, 1.0f32, 0.62f32),
            (0.0, 1.0, 0.30),
            (2.0, 2.0, 0.20),
        ];
        assert!(
            sharp.iter().all(|l| l.0 >= 1.0 || l.1 >= 1.0),
            "nothing in place: the footprint itself stayed bare"
        );
        assert!(
            LAYERS.iter().any(|l| l.dx == 0.0 && l.dy == 0.0),
            "the blob now covers the footprint, top edge included"
        );
    }

    #[test]
    fn the_ink_does_not_depend_on_the_theme_and_the_selection_fill_keeps_it_readable() {
        // light-theme and dark-theme accents of Windows (a deep blue, a light blue) over a white and a mid-grey picture
        for accent in [(0.0, 0.47, 0.83), (0.38, 0.80, 1.0), (0.85, 0.2, 0.2)] {
            for bg in [WHITE, MID, BLACK] {
                let fill = selected_over(bg, accent, 0.34);
                assert!(
                    contrast_beside_strokes(fill) >= 3.5,
                    "accent {accent:?} over {bg:?}"
                );
            }
        }
    }

    #[test]
    fn the_shift_is_a_pixel_at_the_shown_scale_and_never_vanishes() {
        assert_eq!(
            shifted(LAYERS[0], 1.0),
            (0.0, 0.0),
            "the centre copy stays in place at any scale"
        );
        assert_eq!(shifted(LAYERS[1], 1.0), (0.5, 0.5));
        assert_eq!(
            shifted(LAYERS[1], 1.0 / 1.5),
            (0.33333334, 0.33333334),
            "a 150 % display: a physical pixel is 2/3 of a logical one"
        );
        assert_eq!(
            shifted(LAYERS[5], 0.1),
            (0.48000002, 0.48000002),
            "a tiny preview still shifts by the floor"
        );
        assert!(LAYERS.iter().all(|l| l.alpha > 0.0 && l.alpha < 1.0));
        assert_eq!(TEXT_ALPHA, 1.0);
    }
}
