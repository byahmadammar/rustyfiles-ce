//! Measures the thumbnail files on disk (`rf_win::thumb_disk`) through the real worker pool: a folder of pictures is
//! asked for at 256 px (1) cold (our cache empty, it fills; the shell has not seen the files either), (2) warm (a new pool, as after
//! a restart), (3) with our cache off again, which is now what the shell's own cache gives for the same files.
//!
//!   cargo run --release -p rf-win --example thumb_disk_bench -- [FOLDER]
//!
//! With no folder it makes 48 JPEGs of 3000 x 2000 in a temp folder (new files, so the shell has no thumbnail of them in its
//! own cache either). The cache folder is a temp folder too; nothing of the user's settings or files is touched.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rf_win::thumbs::{Kind, Request, ThumbPool};

fn run(files: &[PathBuf], workers: usize) -> (f64, usize) {
    let done = Arc::new(AtomicUsize::new(0));
    let got = Arc::new(AtomicUsize::new(0));
    let (d, g) = (done.clone(), got.clone());
    let pool = ThumbPool::new(workers, move |r| {
        if r.image.is_some() {
            g.fetch_add(1, Ordering::SeqCst);
        }
        d.fetch_add(1, Ordering::SeqCst);
    });
    let t = Instant::now();
    for (i, f) in files.iter().enumerate() {
        pool.request(Request::new(i as u64, f.clone(), 256, Kind::Thumbnail));
    }
    while done.load(Ordering::SeqCst) < files.len() {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    (
        t.elapsed().as_secs_f64() * 1000.0,
        got.load(Ordering::SeqCst),
    )
}

fn make_pictures(dir: &Path, n: usize) -> Vec<PathBuf> {
    std::fs::create_dir_all(dir).unwrap();
    let (w, h) = (3000u32, 2000u32);
    (0..n)
        .map(|i| {
            let p = dir.join(format!("p{i:03}.jpg"));
            let mut img = image::RgbImage::new(w, h);
            let mut seed = 0x9e37_79b9u32.wrapping_mul(i as u32 + 1);
            for (x, y, px) in img.enumerate_pixels_mut() {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (seed >> 24) as u8 / 8;
                *px = image::Rgb([
                    ((x * 255 / w) as u8)
                        .wrapping_add(i as u8 * 5)
                        .wrapping_add(noise),
                    (y * 255 / h) as u8,
                    ((x ^ y) & 255) as u8,
                ]);
            }
            img.save(&p).unwrap();
            p
        })
        .collect()
}

fn main() {
    let arg = std::env::args().nth(1).map(PathBuf::from);
    let tmp = std::env::temp_dir().join(format!("rf-thumb-disk-bench-{}", std::process::id()));
    let files: Vec<PathBuf> = match &arg {
        Some(dir) => {
            let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                        matches!(
                            e.to_lowercase().as_str(),
                            "jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif"
                        )
                    })
                })
                .collect();
            v.sort();
            v.truncate(200);
            v
        }
        None => make_pictures(&tmp.join("pics"), 48),
    };
    let cache = tmp.join("cache");
    let workers = 4;
    println!(
        "{} pictures, {workers} workers, cache at {}",
        files.len(),
        cache.display()
    );

    rf_win::thumb_disk::configure(Some(cache.clone()), true, 512);
    let (cold, n) = run(&files, workers);
    println!("cold (fills)   : {cold:8.1} ms  ({n} pictures)");
    // (writes happen on the worker that made the picture, before the next one; give a last walk a moment)
    std::thread::sleep(std::time::Duration::from_millis(200));
    let s = rf_win::thumb_disk::store().unwrap();
    let (nf, nb) = s.measure();
    println!(
        "on disk        : {nf} files, {} KB ({} KB each)",
        nb / 1024,
        nb / 1024 / nf.max(1)
    );

    let (warm, n) = run(&files, workers);
    println!("warm (new pool): {warm:8.1} ms  ({n} pictures)");
    let (warm2, _) = run(&files, workers);
    println!("warm again     : {warm2:8.1} ms");
    println!("speed-up cold -> warm: {:.1}x", cold / warm);
    rf_win::thumb_disk::configure(Some(cache.clone()), false, 512);
    let (off, n) = run(&files, workers);
    println!("cache off, shell's own cache warm: {off:8.1} ms  ({n} pictures)");
    rf_win::thumb_disk::configure(Some(cache.clone()), true, 512);

    let (cleared, bytes) = s.clear();
    println!(
        "clear: {cleared} files, {} KB deleted; {} left",
        bytes / 1024,
        s.measure().0
    );
    if arg.is_none() {
        let _ = std::fs::remove_dir_all(&tmp);
    } else {
        let _ = std::fs::remove_dir_all(&cache);
    }
}
