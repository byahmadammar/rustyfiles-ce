//! The encoder against two independent decoders: what they read back must be the picture, close enough that
//! SSIMULACRA2 calls it good.

use std::io::Cursor;

use ssimulacra2::{ColorPrimaries, Rgb, TransferCharacteristic, compute_frame_ssimulacra2};

/// A picture with a bit of everything: smooth colour, a ramp, hard edges, a texture and some noise. Made from a
/// formula, so nothing of anyone's is in the tests.
fn synthetic(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let mut rng = seed.wrapping_mul(2654435761).wrapping_add(12345);
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng
    };
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f32 / w as f32, y as f32 / h as f32);
            let mut r = 255.0 * fx;
            let mut g = 255.0 * (0.5 + 0.5 * (fx * 6.0 + fy * 3.0).sin());
            let mut b = 255.0 * fy;
            if (fx - 0.5).powi(2) + (fy - 0.5).powi(2) < 0.04 {
                r = 230.0;
                g = 60.0;
                b = 40.0;
            }
            if x % 16 < 8 && fy > 0.7 {
                r = 20.0;
                g = 20.0;
                b = 30.0;
            }
            if fy < 0.2 {
                let n = (next() % 41) as f32 - 20.0;
                r += n;
                g += n;
                b += n;
            }
            px.extend_from_slice(&[
                r.clamp(0.0, 255.0) as u8,
                g.clamp(0.0, 255.0) as u8,
                b.clamp(0.0, 255.0) as u8,
                255,
            ]);
        }
    }
    px
}

fn solid(w: u32, h: u32, c: [u8; 3]) -> Vec<u8> {
    (0..w * h).flat_map(|_| [c[0], c[1], c[2], 255]).collect()
}

fn noise(w: u32, h: u32) -> Vec<u8> {
    let mut s = 0x1234_5678u32;
    (0..w * h * 4)
        .map(|i| {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            if i % 4 == 3 { 255 } else { (s >> 8) as u8 }
        })
        .collect()
}

fn gradient(w: u32, h: u32) -> Vec<u8> {
    (0..w * h)
        .flat_map(|i| {
            [
                (i % w * 255 / w.max(1)) as u8,
                (i / w * 255 / h.max(1)) as u8,
                128,
                255,
            ]
        })
        .collect()
}

fn decode_oxide(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let mut img = jxl_oxide::JxlImage::builder()
        .read(Cursor::new(bytes))
        .expect("jxl-oxide reads the file");
    img.request_color_encoding(jxl_oxide::EnumColourEncoding::srgb(
        jxl_oxide::RenderingIntent::Relative,
    ));
    let r = img.render_frame(0).expect("jxl-oxide decodes the frame");
    let fb = r.image_all_channels();
    let ch = fb.channels();
    let rgb = fb
        .buf()
        .chunks_exact(ch)
        .flat_map(|c| [c[0], c[1], c[2]].map(|v| (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8))
        .collect();
    (fb.width() as u32, fb.height() as u32, rgb)
}

fn decode_jxl_rs(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let d = jxl_image_rs_integration::JxlDecoder::new(Cursor::new(bytes))
        .expect("jxl-rs reads the file");
    let img = image::DynamicImage::from_decoder(d)
        .expect("jxl-rs decodes the picture")
        .to_rgb8();
    (img.width(), img.height(), img.into_raw())
}

fn score(w: u32, h: u32, a_rgba: &[u8], b_rgb: &[u8]) -> f64 {
    let a: Vec<[f32; 3]> = a_rgba
        .chunks_exact(4)
        .map(|c| {
            [
                c[0] as f32 / 255.0,
                c[1] as f32 / 255.0,
                c[2] as f32 / 255.0,
            ]
        })
        .collect();
    let b: Vec<[f32; 3]> = b_rgb
        .chunks_exact(3)
        .map(|c| {
            [
                c[0] as f32 / 255.0,
                c[1] as f32 / 255.0,
                c[2] as f32 / 255.0,
            ]
        })
        .collect();
    let mk = |d| {
        Rgb::new(
            d,
            w as usize,
            h as usize,
            TransferCharacteristic::SRGB,
            ColorPrimaries::BT709,
        )
        .unwrap()
    };
    if w < 8 || h < 8 {
        // too small for the metric: compare the numbers
        let worst = a
            .iter()
            .zip(&b)
            .flat_map(|(p, q)| (0..3).map(|i| (p[i] - q[i]).abs()))
            .fold(0.0f32, f32::max);
        return 100.0 - worst as f64 * 100.0;
    }
    compute_frame_ssimulacra2(mk(a), mk(b)).unwrap()
}

fn check(name: &str, w: u32, h: u32, px: &[u8], quality: f32, min: f64) {
    let bytes = rf_jxl::encode(w, h, px, false, quality).unwrap();
    for (who, dec) in [
        ("jxl-oxide", decode_oxide as fn(&[u8]) -> _),
        ("jxl-rs", decode_jxl_rs),
    ] {
        let (dw, dh, rgb) = dec(&bytes);
        assert_eq!((dw, dh), (w, h), "{name}: {who} says the size is {dw}x{dh}");
        let s = score(w, h, px, &rgb);
        eprintln!(
            "{name:<14} {w}x{h} q{quality}: {} bytes, {who} SSIMULACRA2 {s:.1}",
            bytes.len()
        );
        assert!(
            s > min,
            "{name}: {who} scores {s:.1}, wanted more than {min}"
        );
    }
}

#[test]
fn synthetic_photo_like() {
    check("synthetic", 256, 256, &synthetic(256, 256, 1), 90.0, 70.0);
    check("synthetic", 200, 150, &synthetic(200, 150, 2), 90.0, 70.0);
}

#[test]
fn odd_sizes() {
    for (w, h) in [
        (1, 1),
        (7, 13),
        (8, 8),
        (9, 9),
        (17, 31),
        (64, 3),
        (3, 64),
        (100, 99),
    ] {
        // the metric looks at a few pixels only on very narrow pictures: be easier on those
        check(
            "odd",
            w,
            h,
            &synthetic(w, h, 3),
            90.0,
            if w.min(h) < 8 { 40.0 } else { 60.0 },
        );
    }
}

#[test]
fn flat_colours() {
    check(
        "flat white",
        64,
        64,
        &solid(64, 64, [255, 255, 255]),
        90.0,
        85.0,
    );
    check("flat black", 64, 64, &solid(64, 64, [0, 0, 0]), 90.0, 85.0);
    check(
        "flat colour",
        64,
        64,
        &solid(64, 64, [200, 40, 90]),
        90.0,
        85.0,
    );
}

#[test]
fn gradients_and_noise() {
    check("gradient", 256, 256, &gradient(256, 256), 90.0, 70.0);
    check("noise", 128, 128, &noise(128, 128), 90.0, 30.0);
}

#[test]
fn the_ends_of_the_quality_scale() {
    let px = synthetic(128, 96, 7);
    check("quality 100", 128, 96, &px, 100.0, 90.0);
    check("quality 50", 128, 96, &px, 50.0, 40.0);
    check("quality 0", 128, 96, &px, 0.0, -50.0);
    // smaller files for lower qualities
    let sizes: Vec<usize> = [100.0, 90.0, 70.0, 40.0, 10.0]
        .iter()
        .map(|&q| rf_jxl::encode(128, 96, &px, false, q).unwrap().len())
        .collect();
    assert!(sizes.windows(2).all(|w| w[0] > w[1]), "{sizes:?}");
}

#[test]
fn stripes_keep_their_direction() {
    let (w, h) = (64u32, 64u32);
    // brightness varies along x only / along y only, one frequency per block
    let vertical: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            let x = (i % w) as f32;
            let v = (128.0 + 60.0 * (x * std::f32::consts::PI / 8.0).cos()) as u8;
            [v, v, v, 255]
        })
        .collect();
    let horizontal: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            let y = (i / w) as f32;
            let v = (128.0 + 60.0 * (y * std::f32::consts::PI / 8.0).cos()) as u8;
            [v, v, v, 255]
        })
        .collect();
    {
        let bytes = rf_jxl::encode(w, h, &vertical, false, 90.0).unwrap();
        let (_, _, rgb) = decode_oxide(&bytes);
        eprintln!(
            "orig row0: {:?}",
            (0..16).map(|x| vertical[x * 4]).collect::<Vec<_>>()
        );
        eprintln!(
            "dec  row0: {:?}",
            (0..16).map(|x| rgb[x * 3]).collect::<Vec<_>>()
        );
        eprintln!(
            "dec  row5: {:?}",
            (0..16).map(|x| rgb[(5 * 64 + x) * 3]).collect::<Vec<_>>()
        );
    }
    check("vertical stripes", w, h, &vertical, 90.0, 60.0);
    check("horizontal stripes", w, h, &horizontal, 90.0, 60.0);
}

/// A picture whose alpha is a soft-edged disc (and fully transparent outside, with colour under it that must not
/// matter).
fn with_alpha(w: u32, h: u32) -> Vec<u8> {
    let mut px = synthetic(w, h, 5);
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f32 / w as f32 - 0.5, y as f32 / h as f32 - 0.5);
            let d = (fx * fx + fy * fy).sqrt();
            let a = ((0.42 - d) * 40.0).clamp(0.0, 1.0);
            px[((y * w + x) * 4 + 3) as usize] = (a * 255.0).round() as u8;
        }
    }
    px
}

fn check_alpha(w: u32, h: u32) {
    let px = with_alpha(w, h);
    let bytes = rf_jxl::encode(w, h, &px, true, 90.0).unwrap();
    let d = jxl_image_rs_integration::JxlDecoder::new(Cursor::new(&bytes))
        .expect("jxl-rs reads the file");
    let rs_ok = image::DynamicImage::from_decoder(d).map(|i| i.to_rgba8().into_raw());
    eprintln!(
        "jxl-rs on {w}x{h}: {}",
        if rs_ok.is_ok() {
            "ok".to_string()
        } else {
            format!("{:?}", rs_ok.as_ref().err())
        }
    );
    // jxl-oxide: all channels, the fourth is alpha
    let mut img = jxl_oxide::JxlImage::builder()
        .read(Cursor::new(&bytes))
        .expect("jxl-oxide reads the file");
    img.request_color_encoding(jxl_oxide::EnumColourEncoding::srgb(
        jxl_oxide::RenderingIntent::Relative,
    ));
    let r = img.render_frame(0).expect("jxl-oxide decodes the frame");
    let fb = r.image_all_channels();
    assert_eq!(fb.channels(), 4, "colour and alpha");
    let ox: Vec<u8> = fb
        .buf()
        .iter()
        .map(|v| (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8)
        .collect();
    let d = jxl_image_rs_integration::JxlDecoder::new(Cursor::new(&bytes))
        .expect("jxl-rs reads the file");
    let rs = image::DynamicImage::from_decoder(d)
        .expect("jxl-rs decodes the picture")
        .to_rgba8()
        .into_raw();
    for (who, dec) in [("jxl-oxide", &ox), ("jxl-rs", &rs)] {
        let (mut sum, mut n) = (0i64, 0i64);
        for (a, b) in px.chunks_exact(4).zip(dec.chunks_exact(4)) {
            assert_eq!(a[3], b[3], "{who}: alpha must be exact");
            if a[3] == 255 {
                for i in 0..3 {
                    sum += (a[i] as i32 - b[i] as i32).abs() as i64;
                    n += 1;
                }
            }
        }
        let mean = sum as f64 / n.max(1) as f64;
        eprintln!(
            "alpha {w}x{h}: {} bytes, {who}: alpha exact, mean colour error on opaque pixels {mean:.2}",
            bytes.len()
        );
        assert!(mean < 6.0, "{who}: colour error {mean}");
    }
}

#[test]
fn alpha_is_exact() {
    check_alpha(100, 80);
    check_alpha(256, 256);
    check_alpha(257, 100);
    check_alpha(600, 300);
    check_alpha(1, 1);
}

/// For big pictures, where SSIMULACRA2 would take too long: both decoders must give the size and colours close to the
/// original (mean absolute error), and all threads give the very same bytes.
fn check_big(w: u32, h: u32, alpha: bool) {
    let px = if alpha {
        with_alpha(w, h)
    } else {
        synthetic(w, h, 9)
    };
    let tuned = |threads| {
        let mut t = rf_jxl::Tuning::from_quality(85.0);
        t.threads = threads;
        t
    };
    let one = rf_jxl::encode_tuned(w, h, &px, alpha, &tuned(1)).unwrap();
    let many = rf_jxl::encode_tuned(w, h, &px, alpha, &tuned(4)).unwrap();
    assert!(
        one == many,
        "{w}x{h}: one thread and four give different bytes"
    );
    let rs = {
        let d = jxl_image_rs_integration::JxlDecoder::new(Cursor::new(&one))
            .expect("jxl-rs reads the file");
        image::DynamicImage::from_decoder(d)
            .expect("jxl-rs decodes the picture")
            .to_rgba8()
            .into_raw()
    };
    let (ow, oh, ox) = decode_oxide(&one);
    assert_eq!((ow, oh), (w, h));
    for (who, a, stride) in [("jxl-rs", &rs, 4usize), ("jxl-oxide", &ox, 3usize)] {
        let (mut sum, mut n) = (0u64, 0u64);
        for (p, q) in px.chunks_exact(4).zip(a.chunks_exact(stride)) {
            if alpha {
                if stride == 4 {
                    assert_eq!(p[3], q[3], "{who}: alpha must be exact");
                }
                if p[3] != 255 {
                    continue;
                }
            }
            for i in 0..3 {
                sum += (p[i] as i32 - q[i] as i32).unsigned_abs() as u64;
                n += 1;
            }
        }
        let mean = sum as f64 / n.max(1) as f64;
        eprintln!(
            "big {w}x{h} alpha {alpha}: {} bytes, {who} mean error {mean:.2}",
            one.len()
        );
        assert!(mean < 6.0, "{who}: mean error {mean}");
    }
}

#[test]
fn sixteen_by_sixteen_blocks_decode_right() {
    // smooth pictures with a few edges, with the big blocks taken wherever they are not clearly worse
    let mut t = rf_jxl::Tuning::from_quality(85.0);
    t.big_min_pixels = 0;
    t.big_bias = 1.3;
    t.big_max_nonzero = 1000;
    for (name, w, h, px) in [
        ("gradient", 256u32, 256u32, gradient(256, 256)),
        ("synthetic", 300, 200, synthetic(300, 200, 11)),
        ("odd", 77, 51, synthetic(77, 51, 12)),
        ("flat", 64, 64, solid(64, 64, [30, 90, 200])),
    ] {
        let big = rf_jxl::encode_tuned(w, h, &px, false, &t).unwrap();
        let mut small = t.clone();
        small.big_blocks = false;
        let small = rf_jxl::encode_tuned(w, h, &px, false, &small).unwrap();
        assert_ne!(big, small, "{name}: no 16x16 block was taken");
        for (who, dec) in [
            ("jxl-oxide", decode_oxide as fn(&[u8]) -> _),
            ("jxl-rs", decode_jxl_rs),
        ] {
            let (_, _, rgb) = dec(&big);
            let s = score(w, h, &px, &rgb);
            let (_, _, rgb) = dec(&small);
            let s_small = score(w, h, &px, &rgb);
            eprintln!(
                "{name:<10} {w}x{h}: {} bytes ({} with 8x8 only), {who} SSIMULACRA2 {s:.1} ({s_small:.1})",
                big.len(),
                small.len()
            );
            // about as good as the same picture in 8x8 blocks
            assert!(
                s > s_small - 3.0,
                "{name}: {who} scores {s:.1} against {s_small:.1}"
            );
        }
    }
}

#[test]
fn just_over_one_low_frequency_group() {
    check_big(700, 500, false);
    check_big(2049, 40, false);
    check_big(40, 2049, false);
    check_big(2100, 300, true);
}

#[test]
fn errors_instead_of_panics() {
    use rf_jxl::Error;
    assert_eq!(
        rf_jxl::encode(0, 5, &[], false, 80.0),
        Err(Error::EmptyPicture)
    );
    assert_eq!(
        rf_jxl::encode(4, 4, &[0; 10], false, 80.0),
        Err(Error::BufferTooShort {
            needed: 64,
            got: 10
        })
    );
    assert_eq!(
        rf_jxl::encode(u32::MAX, 4, &[], false, 80.0),
        Err(Error::TooLarge)
    );
}

#[test]
#[ignore = "big: cargo test --release -p rf-jxl -- --ignored"]
fn very_big_pictures() {
    check_big(4096, 3072, false);
    check_big(5001, 2049, false);
    check_big(4200, 2300, true);
}

#[test]
fn bigger_than_a_group() {
    check("synthetic", 600, 400, &synthetic(600, 400, 4), 90.0, 70.0);
}
