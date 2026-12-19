//! A soft shadow layer for an icon bitmap, drawn under the icon so a white or light grey icon still shows on light glass. Pure: a
//! bitmap in, a bitmap out.
//!
//! The layer is as big as the icon, black, and its alpha is the icon's alpha moved down and blurred, times [`STRENGTH`]. The pictures
//! are straight alpha (as `resample` makes them), and black is the same straight or premultiplied, so the layer fits either.

use crate::thumbs::Bgra;

/// The shadow's darkest alpha, as a share of full.
pub const STRENGTH: f32 = 0.35;

/// How far the shadow falls and how far it is blurred, in px, for an icon `h` px tall: a 16 px tray icon 1 and 1, a 48 to 64 px
/// dock icon 2 and 2.
fn reach(h: u32) -> usize {
    (((h + 16) / 32) as usize).max(1)
}

/// A box blur of radius `r` along one line (outside the line is transparent).
fn blur_line(src: &[f32], dst: &mut [f32], r: usize) {
    let n = src.len();
    let k = (2 * r + 1) as f32;
    for (i, d) in dst.iter_mut().enumerate() {
        *d = src[i.saturating_sub(r)..(i + r + 1).min(n)]
            .iter()
            .sum::<f32>()
            / k;
    }
}

/// The shadow of `src`: the same size, black, with the icon's alpha moved down and blurred (two box passes along each axis).
pub fn shadow(src: &Bgra) -> Bgra {
    let (w, h) = (src.width as usize, src.height as usize);
    let mut out = Bgra {
        width: src.width,
        height: src.height,
        data: vec![0; w * h * 4],
    };
    if w == 0 || h == 0 || src.data.len() < w * h * 4 {
        return out;
    }
    let r = reach(src.height);
    let mut a = vec![0f32; w * h];
    for y in r..h {
        for x in 0..w {
            a[y * w + x] = src.data[((y - r) * w + x) * 4 + 3] as f32;
        }
    }
    let mut tmp = vec![0f32; w.max(h)];
    let mut line = vec![0f32; w.max(h)];
    for _ in 0..2 {
        for row in a.chunks_exact_mut(w) {
            blur_line(row, &mut tmp[..w], r);
            row.copy_from_slice(&tmp[..w]);
        }
        for x in 0..w {
            for y in 0..h {
                line[y] = a[y * w + x];
            }
            blur_line(&line[..h], &mut tmp[..h], r);
            for y in 0..h {
                a[y * w + x] = tmp[y];
            }
        }
    }
    for (px, v) in out.data.chunks_exact_mut(4).zip(&a) {
        px[3] = (v * STRENGTH).round() as u8;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(size: u32, from: u32, to: u32, alpha: u8) -> Bgra {
        let mut b = Bgra {
            width: size,
            height: size,
            data: vec![0; (size * size * 4) as usize],
        };
        for y in from..to {
            for x in from..to {
                let i = ((y * size + x) * 4) as usize;
                b.data[i..i + 4].copy_from_slice(&[255, 255, 255, alpha]);
            }
        }
        b
    }

    fn alpha(b: &Bgra, x: u32, y: u32) -> u8 {
        b.data[((y * b.width + x) * 4 + 3) as usize]
    }

    #[test]
    fn nothing_in_nothing_out() {
        for size in [16, 48, 64] {
            let s = shadow(&square(size, 0, 0, 0));
            assert_eq!((s.width, s.height), (size, size));
            assert!(s.data.iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn the_shadow_falls_below_the_icon_and_not_above_it() {
        for size in [16u32, 64] {
            let (from, to) = (size * 3 / 8, size * 5 / 8);
            let s = shadow(&square(size, from, to, 255));
            let mid = size / 2;
            assert!(
                alpha(&s, mid, to) > 0,
                "just below the bottom edge ({size} px)"
            );
            assert!(alpha(&s, mid, to + 1) > 0);
            // the shift and the blur together reach `2 * reach - reach` above the top edge: the rows above that are clear
            let clear = from.saturating_sub(reach(size) as u32 + 1);
            for y in 0..clear {
                assert!((0..size).all(|x| alpha(&s, x, y) == 0), "row {y} of {size}");
            }
            assert!(
                alpha(&s, mid, mid) > alpha(&s, mid, from.saturating_sub(1)),
                "denser under the icon than at its top edge"
            );
        }
    }

    #[test]
    fn the_shadow_is_black_and_never_darker_than_its_strength() {
        let s = shadow(&square(64, 8, 56, 255));
        assert!(s.data.chunks_exact(4).all(|p| p[..3] == [0, 0, 0]));
        let top = s.data.chunks_exact(4).map(|p| p[3]).max().unwrap();
        assert!(top > 0 && top as f32 <= STRENGTH * 255.0 + 1.0, "{top}");
        // a half see-through icon casts half the shadow
        let half = shadow(&square(64, 8, 56, 128))
            .data
            .chunks_exact(4)
            .map(|p| p[3])
            .max()
            .unwrap();
        assert!(half < top);
    }

    #[test]
    fn reach_grows_with_the_icon() {
        assert_eq!(
            [
                reach(16),
                reach(24),
                reach(32),
                reach(48),
                reach(64),
                reach(137)
            ],
            [1, 1, 1, 2, 2, 4]
        );
    }

    #[test]
    fn a_bitmap_shorter_than_it_says_gives_an_empty_shadow() {
        let s = shadow(&Bgra {
            width: 8,
            height: 8,
            data: vec![255; 10],
        });
        assert!(s.data.iter().all(|&b| b == 0));
    }
}
