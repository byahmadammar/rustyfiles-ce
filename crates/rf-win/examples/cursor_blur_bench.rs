//! What one frame of the pointer motion blur costs on this machine: MAX_COPIES (100) copies of a pointer as big as a 200 % one, cut to its
//! visible shape, blended over a 600 x 300 box (a
//! fast swipe), the work the helper does in Rust each frame before UpdateLayeredWindow.
//!
//! cargo run --release -p rf-win --example cursor_blur_bench

use std::time::Instant;

use rf_win::cursor_blur::{CursorImage, MAX_BOX, MAX_COPIES, Placed, render};

fn main() {
    // a round, soft-edged pointer: some pixels opaque, some half, most of the square transparent, as a real arrow
    let (w, h) = (64usize, 64usize);
    let mut px = vec![0u32; w * h];
    for y in 0..h {
        for x in 0..w {
            let d = ((x as f32 - 20.0).powi(2) + (y as f32 - 20.0).powi(2)).sqrt();
            let a = (255.0 * (1.0 - (d - 16.0) / 6.0).clamp(0.0, 1.0)) as u32;
            let c = a * 3 / 4;
            px[y * w + x] = (a << 24) | (c << 16) | (c << 8) | c;
        }
    }
    // cut to its visible shape, as the helper does once a shape (the disc's 44 x 44 of the 64 x 64 bitmap)
    let img = CursorImage {
        w,
        h,
        hot_x: 0,
        hot_y: 0,
        px,
    }
    .cropped();
    let (w, h) = (img.w, img.h);
    let (bw, bh) = (600usize, 300usize);
    let copies: Vec<Placed> = (0..MAX_COPIES)
        .map(|k| Placed {
            x: (k * (bw - w) / (MAX_COPIES - 1)) as i32,
            y: (k * (bh - h) / (MAX_COPIES - 1)) as i32,
            alpha: (255 * (k + 1) / (MAX_COPIES + 1)) as u8,
        })
        .collect();
    // the helper's canvas rows are as long as its DIB (rounded up to 128 px)
    let stride = (bw + 127) / 128 * 128;
    assert!(stride as i32 <= MAX_BOX);
    let mut dst = vec![0u32; stride * bh];
    for _ in 0..200 {
        render(&mut dst, stride, bw, bh, &img, &copies);
    }
    let frames = 5000;
    let t = Instant::now();
    for _ in 0..frames {
        render(&mut dst, stride, bw, bh, &img, &copies);
        std::hint::black_box(&dst);
    }
    let us = t.elapsed().as_secs_f64() * 1e6 / frames as f64;
    println!(
        "{} copies of {w}x{h} over {bw}x{bh}: {us:.1} us per frame ({:.2} % of a 144 Hz frame)",
        copies.len(),
        us / (1e6 / 144.0) * 100.0
    );
}
