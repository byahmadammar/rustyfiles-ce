//! A big JPEG's thumbnail from the average of each 8x8 block alone (`rf_core::dcjpeg`), instead of the shell decoding the whole
//! picture.
//!
//! WHY. Measured 2026-12-01 on `thumb_probe` (256 px, files already in the system's cache): Windows' thumbnail of a big JPEG took
//! 166-244 ms, one file after the other (a folder of 40 took 6.3 s); the DC-only decode on several threads 20-28 ms (0.57 s for
//! the folder). A camera JPEG with a preview inside is taken by `embedded_thumb` before this; this is for the big ones without.
//!
//! WHEN. Only a baseline JPEG (the decoder says no to anything else) that is big enough to win: the 1/8 picture must be at least
//! as large as the thumbnail (else the thumbnail would be upscaled and soft) and the file at least `MIN_BYTES` (below that Windows'
//! own decode is quick enough and the threads cost more than they save). Anything else, any error and any panic is `None`, and the
//! caller goes on to the shell as before. The picture is turned upright by the EXIF orientation, as the shell does.
//! `embedded_thumb::set_enabled(false)` (the `own_thumbnails` setting) turns this off too.

use std::path::Path;

use crate::thumbs::Bgra;

/// Files smaller than this are left to the shell (see the notes of the module).
pub const MIN_BYTES: u64 = 1 << 20;
/// Files larger than this are left to the shell (they would be read whole into memory).
const MAX_BYTES: u64 = 256 << 20;

/// Whether a file of this name and size may be made here (nothing is opened).
pub fn handles(path: &Path, len: u64) -> bool {
    crate::embedded_thumb::enabled()
        && (MIN_BYTES..=MAX_BYTES).contains(&len)
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
}

/// How many threads a file of `len` bytes is decoded on: the machine's, up to eight (the pool's workers run side by side).
fn threads_for(len: u64) -> usize {
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    cores.min(8).min((len / (512 << 10)).max(1) as usize)
}

/// How many files may be held in memory (and decoded) at once. Each of the pool's workers read a whole file (10 to 25 MB for a camera
/// JPEG, up to `MAX_BYTES`) and started up to eight threads of its own, so a folder filling in held five files and some forty
/// threads at once. A decode is already spread over the machine's cores, so two side by side keep them busy and the rest wait.
const IN_FLIGHT: usize = 2;

/// Counting gate for [`IN_FLIGHT`]; a guard gives the place back when dropped, panic or not.
static GATE: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

struct Place;

impl Place {
    fn take(limit: usize) -> Place {
        let mut n = GATE.0.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= limit {
            n = GATE.1.wait(n).unwrap_or_else(|e| e.into_inner());
        }
        *n += 1;
        Place
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        *GATE.0.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        GATE.1.notify_one();
    }
}

/// The file's thumbnail, its long side at most `size`, turned upright; `None` when this does not apply (see the module's notes).
pub fn thumbnail(path: &Path, size: u32) -> Option<Bgra> {
    let len = std::fs::metadata(path).ok()?.len();
    if !handles(path, len) {
        return None;
    }
    // (the place is held while the file is in memory: read, decode, drop)
    let _place = Place::take(IN_FLIGHT);
    let bytes = read_limited(path, crate::thumb_limit::LIMIT, |p| std::fs::read(p).ok())?;
    from_bytes(&bytes, size, threads_for(len))
}

/// The file's bytes, read on a thread of its own that is given up on after `wait`. The read used to run on the worker itself while
/// it held one of the [`IN_FLIGHT`] places: two files on a share that does not answer (or a OneDrive placeholder being downloaded)
/// kept both places for as long as those reads blocked, and every other big JPEG, the open preview's included, waited behind them.
/// Now a read that is too slow gives its place back after `wait` and the picture goes to the shell, as for any `None`; the thread
/// and its buffer are let go when the read finally returns (`thumb_limit` keeps the threads that never end few per drive).
fn read_limited(
    path: &Path,
    wait: std::time::Duration,
    read: impl FnOnce(std::path::PathBuf) -> Option<Vec<u8>> + Send + 'static,
) -> Option<Vec<u8>> {
    let p = path.to_path_buf();
    crate::thumb_limit::run_within(wait, path, move || read(p))
        .ok()
        .flatten()
}

/// The same from the bytes of the file (the part that is tested).
pub fn from_bytes(bytes: &[u8], size: u32, threads: usize) -> Option<Bgra> {
    let size = size.max(16);
    // a damaged file may panic the decoder (a table cut short): that is an answer of "none" here, and the shell gets the file
    let (w, h, rgb) = std::panic::catch_unwind(|| {
        // threads of a background worker are made background too: a folder of thousands of files must not slow the user down
        let lower = || unsafe {
            use windows::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            };
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        };
        let d = rf_core::dcjpeg::decode(bytes, size, threads, true, &lower)?;
        Some(rf_core::dcjpeg::to_rgb(&d))
    })
    .ok()
    .flatten()?;
    let img = image::RgbImage::from_raw(w as u32, h as u32, rgb)?;
    let mut img = image::DynamicImage::ImageRgb8(img);
    if let Some(o) = image::metadata::Orientation::from_exif(exif_orientation(bytes)) {
        img.apply_orientation(o);
    }
    Some(crate::look::decode::bgra_within(img.into_rgba8(), size))
}

/// The orientation (1 to 8) of the EXIF block in the JPEG's head; 1 when there is none.
fn exif_orientation(bytes: &[u8]) -> u8 {
    let mut i = 2;
    while i + 4 <= bytes.len() && bytes[i] == 0xFF {
        let marker = bytes[i + 1];
        if marker == 0xDA {
            break;
        }
        let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
        if marker == 0xE1 && bytes.get(i + 4..i + 10) == Some(b"Exif\0\0") {
            let end = (i + 2 + len).min(bytes.len());
            return bytes
                .get(i + 10..end)
                .and_then(crate::embedded_thumb::tiff_orientation)
                .unwrap_or(1);
        }
        i += 2 + len;
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A baseline JPEG of `w` x `h`: a smooth colour field with a red left half and a green right half, so that both its colours and
    /// its sides can be told in a thumbnail.
    fn field_jpeg(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| {
            let g = (y * 255 / h) as u8;
            if x < w / 2 {
                image::Rgb([200, g / 2, 30])
            } else {
                image::Rgb([30, 190, g / 2 + 40])
            }
        });
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90)
            .encode_image(&img)
            .unwrap();
        out
    }

    /// The same JPEG with an EXIF block (orientation `o`) right after the start-of-image marker.
    fn with_orientation(jpeg: &[u8], o: u16) -> Vec<u8> {
        let mut t = b"II\x2a\0\x08\0\0\0".to_vec();
        t.extend_from_slice(&1u16.to_le_bytes());
        for v in [0x0112u16, 3, 1, 0, o, 0] {
            t.extend_from_slice(&v.to_le_bytes());
        }
        t.extend_from_slice(&0u32.to_le_bytes());
        let mut block = b"Exif\0\0".to_vec();
        block.extend_from_slice(&t);
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&((block.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&block);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    /// Mean difference per channel between two BGRA pictures whose sizes differ by a pixel at most (the block grid rounds a side
    /// differently from the resize): `b` is sampled at `a`'s places.
    fn mean_diff(a: &Bgra, b: &Bgra) -> f64 {
        assert!(
            a.width.abs_diff(b.width) <= 1 && a.height.abs_diff(b.height) <= 1,
            "{}x{} against {}x{}",
            a.width,
            a.height,
            b.width,
            b.height
        );
        let mut sum = 0u64;
        for y in 0..a.height {
            for x in 0..a.width {
                let (bx, by) = (x.min(b.width - 1), y.min(b.height - 1));
                let (i, j) = (
                    ((y * a.width + x) * 4) as usize,
                    ((by * b.width + bx) * 4) as usize,
                );
                sum += (0..3)
                    .map(|c| a.data[i + c].abs_diff(b.data[j + c]) as u64)
                    .sum::<u64>();
            }
        }
        sum as f64 / (a.width * a.height * 3) as f64
    }

    /// The image crate's own decode, shrunk to the same size: what the block averages are compared to.
    fn reference(
        jpeg: &[u8],
        size: u32,
        orientation: Option<image::metadata::Orientation>,
    ) -> Bgra {
        let mut img = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).unwrap();
        if let Some(o) = orientation {
            img.apply_orientation(o);
        }
        crate::look::decode::bgra_within(img.into_rgba8(), size)
    }

    /// The block averages come out near the picture the image crate decodes (the averages lose the fine detail, the colours stay),
    /// whether the file is cut over one thread or several.
    #[test]
    fn the_block_averages_match_a_full_decode_within_a_tolerance() {
        let jpeg = field_jpeg(2400, 1600);
        let want = reference(&jpeg, 256, None);
        for threads in [1, 4] {
            let got = from_bytes(&jpeg, 256, threads).expect("a thumbnail");
            let d = mean_diff(&got, &want);
            assert!(d < 6.0, "{threads} threads: mean difference {d}");
        }
    }

    /// Several threads give the very picture one thread gives (the guessed starts are joined exactly).
    #[test]
    fn threads_do_not_change_the_picture() {
        let jpeg = field_jpeg(3000, 2000);
        let one = from_bytes(&jpeg, 256, 1).unwrap();
        for threads in [2, 5, 8] {
            let many = from_bytes(&jpeg, 256, threads).unwrap();
            assert_eq!(one.data, many.data, "{threads} threads");
        }
    }

    /// The EXIF orientation turns the thumbnail upright, as for the shell's: orientation 6 puts the picture's left half (red) at
    /// the top.
    #[test]
    fn exif_orientation_is_respected() {
        let jpeg = with_orientation(&field_jpeg(2400, 1600), 6);
        let b = from_bytes(&jpeg, 256, 4).expect("a thumbnail");
        assert_eq!(
            (b.width.abs_diff(171) <= 1, b.height),
            (true, 256),
            "a 2400 x 1600 picture turned a quarter, within 256"
        );
        let px = |x: u32, y: u32| {
            let i = ((y * b.width + x) * 4) as usize;
            (b.data[i + 2], b.data[i + 1], b.data[i])
        };
        let (top, bottom) = (px(b.width / 2, 20), px(b.width / 2, b.height - 20));
        assert!(top.0 > 150 && top.1 < 120, "red is at the top: {top:?}");
        assert!(
            bottom.1 > 150 && bottom.0 < 80,
            "green is at the bottom: {bottom:?}"
        );
        let want = reference(&jpeg, 256, Some(image::metadata::Orientation::Rotate90));
        assert!(mean_diff(&b, &want) < 6.0);
    }

    /// What the block averages cannot serve is `None`, so that the shell gets the file: a picture whose 1/8 size is smaller than
    /// the thumbnail, a file marked progressive whose first scan is the AC of the whole picture (the DC coefficients never
    /// arrive for such a scan, so there is nothing to average), bytes that are no JPEG, a file cut short or damaged (and none of
    /// them may panic).
    #[test]
    fn what_it_cannot_serve_is_left_to_the_shell() {
        // 1200 px is 150 blocks: too few for a 256 px thumbnail
        assert!(from_bytes(&field_jpeg(1200, 800), 256, 4).is_none());
        let jpeg = field_jpeg(2400, 1600);
        let mut progressive = jpeg.clone();
        let sof = progressive
            .windows(2)
            .position(|w| w == [0xFF, 0xC0])
            .unwrap();
        progressive[sof + 1] = 0xC2;
        assert!(from_bytes(&progressive, 256, 4).is_none());
        let mut twelve_bit = jpeg.clone();
        twelve_bit[sof + 4] = 12;
        assert!(from_bytes(&twelve_bit, 256, 4).is_none());
        assert!(from_bytes(b"not a picture at all", 256, 4).is_none());
        assert!(from_bytes(&[], 256, 4).is_none());
        for cut in [30, 300, 2000, jpeg.len() / 2] {
            let _ = from_bytes(&jpeg[..cut], 256, 4);
        }
        // damage in the tables and in the scan: whatever comes out, nothing panics
        for at in (20..400)
            .step_by(7)
            .chain((1000..jpeg.len()).step_by(jpeg.len() / 50))
        {
            let mut bad = jpeg.clone();
            bad[at] ^= 0xA5;
            let _ = from_bytes(&bad, 256, 4);
        }
    }

    /// A progressive file is served from its first scan, which holds the DC coefficients of every component: its block averages
    /// match the image crate's full decode as a baseline file's do, and the AC scans that make up the rest of the file are never
    /// read (damaging them leaves the thumbnail as it was).
    #[test]
    fn a_progressive_file_is_served_from_its_first_scan() {
        let bytes = include_bytes!("../tests/data/progressive.jpg");
        let want = reference(bytes, 256, None);
        let got = from_bytes(bytes, 256, 4).expect("a thumbnail of a progressive file");
        assert!(mean_diff(&got, &want) < 6.0);
        // every scan after the first is an AC scan: flipping its bytes may not change the picture
        let first = bytes
            .windows(2)
            .position(|w| w == [0xFF, 0xDA])
            .expect("a scan");
        let rest = first
            + 2
            + bytes[first + 2..]
                .windows(2)
                .position(|w| w == [0xFF, 0xDA])
                .expect("a second scan");
        let mut damaged = bytes.to_vec();
        for b in &mut damaged[rest..] {
            *b ^= 0xA5;
        }
        assert_eq!(
            from_bytes(&damaged, 256, 4)
                .expect("the same thumbnail")
                .data,
            got.data
        );
    }

    /// The release build aborts on a panic (`panic = "abort"`), so the `catch_unwind` above holds nothing there: the decoder itself
    /// must not panic on any bytes. Random damage to the head and to the scan, with and without a restart interval, decoded
    /// directly (a panic fails this test) on one thread and on several.
    #[test]
    fn damaged_files_never_panic_the_decoder() {
        let base = field_jpeg(2100, 160);
        let mut with_dri = base[..2].to_vec();
        with_dri.extend_from_slice(&[0xFF, 0xDD, 0, 4, 0, 16]);
        with_dri.extend_from_slice(&base[2..]);
        // the progressive file's DC scan is the newer code: damage there too
        let progressive = include_bytes!("../tests/data/progressive.jpg").to_vec();
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let nothing = || {};
        for file in [&base, &with_dri, &progressive] {
            for round in 0..1500 {
                let mut bad = file.clone();
                // damage the first 700 bytes (markers, tables, headers) as often as the scan
                for _ in 0..1 + next() % 4 {
                    let at = if round % 2 == 0 {
                        next() as usize % 700.min(bad.len())
                    } else {
                        next() as usize % bad.len()
                    };
                    match next() % 3 {
                        0 => bad[at] = next() as u8,
                        1 => bad[at] ^= 1 << (next() % 8),
                        _ => bad[at] = [0x00, 0xFF, 0xFE, 0x01][next() as usize % 4],
                    }
                }
                if round % 11 == 0 {
                    bad.truncate(next() as usize % bad.len());
                }
                for threads in [1, 3] {
                    let _ = rf_core::dcjpeg::decode(&bad, 256, threads, true, &nothing);
                }
            }
        }
    }

    /// The choice of path: only a JPEG by name, big enough to win and not so big that it would be read whole into memory.
    #[test]
    fn only_a_big_jpeg_is_taken() {
        let big = MIN_BYTES + 1;
        assert!(handles(Path::new("a.jpg"), big));
        assert!(handles(Path::new("A.JPEG"), big));
        assert!(
            !handles(Path::new("a.jpg"), MIN_BYTES - 1),
            "a small file is the shell's"
        );
        assert!(
            !handles(Path::new("a.jpg"), 300 << 20),
            "too big to read whole"
        );
        assert!(!handles(Path::new("a.png"), big));
        assert!(!handles(Path::new("a.arw"), big));
        assert!(!handles(Path::new("jpg"), big));
    }

    /// Never more than the limit of files at once, and a place comes back even when the holder panics.
    #[test]
    fn the_gate_lets_in_no_more_than_the_limit_and_gives_places_back() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (inside, peak) = (
            std::sync::Arc::new(AtomicUsize::new(0)),
            std::sync::Arc::new(AtomicUsize::new(0)),
        );
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (inside, peak) = (inside.clone(), peak.clone());
                std::thread::spawn(move || {
                    let _p = Place::take(2);
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    inside.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        let _ = std::thread::spawn(|| {
            let _p = Place::take(2);
            panic!("a decode that panics");
        })
        .join();
        // both places are free again: two more can be taken without waiting
        let _a = Place::take(2);
        let _b = Place::take(2);
    }

    /// Two reads that never come back must not keep both places for good: after the wait they are given up on and a third file is
    /// let in at once (the old code held the places for as long as the reads blocked).
    #[test]
    fn reads_that_never_come_back_give_their_places_back() {
        let wait = std::time::Duration::from_millis(100);
        let hung: Vec<_> = (0..2)
            .map(|i| {
                std::thread::spawn(move || {
                    let _place = Place::take(2);
                    // (each on a drive of its own, so that no root is left alone)
                    let path = std::path::PathBuf::from(format!(
                        "{}:\\hung-{}.jpg",
                        ['X', 'Y'][i],
                        std::process::id()
                    ));
                    read_limited(&path, wait, |_| {
                        std::thread::sleep(std::time::Duration::from_secs(3));
                        Some(vec![1])
                    })
                })
            })
            .collect();
        for h in hung {
            assert_eq!(h.join().unwrap(), None, "a read that is too slow is none");
        }
        let started = std::time::Instant::now();
        let _third = Place::take(2);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "a place was free again: {:?}",
            started.elapsed()
        );
        let path = std::path::PathBuf::from("Z:\\ok.jpg");
        assert_eq!(
            read_limited(&path, std::time::Duration::from_secs(5), |_| Some(vec![7])),
            Some(vec![7]),
            "a quick read is returned"
        );
    }
}
