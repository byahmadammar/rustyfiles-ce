//! Deleting a folder of many small files to the Recycle Bin: Windows' engine (what File Explorer does) against rustyfiles' rename
//! into the bin (`fastrecycle`), on the C: drive.
//!
//!     cargo run --release -p rf-win --example recycle_bench -- [files, default 20000]
//!
//! Each way gets a folder of its own under `%LOCALAPPDATA%\rf-bench-recycle` (files in 100 subfolders, a few hundred bytes each).
//! Afterwards ONLY what this run put in the bin is removed from it for good: the bin's `$I` files are read and an item goes only
//! when its original path is inside that test folder. Nothing else in the bin is touched.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn make(dir: &Path, n: usize) {
    std::fs::create_dir_all(dir).unwrap();
    for i in 0..n {
        let sub = dir.join(format!("d{:03}", i % 100));
        if i < 100 {
            std::fs::create_dir_all(&sub).unwrap();
        }
        std::fs::write(
            sub.join(format!("file{i:06}.txt")),
            format!("rustyfiles recycle bench {i}\n").repeat(8),
        )
        .unwrap();
    }
}

/// The bin's items whose original path is under `root`: (`$I` file, `$R` item).
fn ours_in_bin(root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Some(sid) = rf_win::dock::startuser::current_sid() else {
        return Vec::new();
    };
    let bin = PathBuf::from(format!(r"C:\$Recycle.Bin\{sid}"));
    let want = root.to_string_lossy().to_lowercase();
    let mut out = Vec::new();
    for e in std::fs::read_dir(&bin).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix("$I") else {
            continue;
        };
        let Ok(b) = std::fs::read(e.path()) else {
            continue;
        };
        if b.len() < 28 {
            continue;
        }
        let units: Vec<u16> = b[28..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        let original = String::from_utf16_lossy(&units).to_lowercase();
        if original.starts_with(&want) {
            out.push((e.path(), bin.join(format!("$R{rest}"))));
        }
    }
    out
}

fn clean(root: &Path) -> usize {
    let items = ours_in_bin(root);
    for (i, r) in &items {
        if r.is_dir() {
            let _ = std::fs::remove_dir_all(r);
        } else {
            let _ = std::fs::remove_file(r);
        }
        let _ = std::fs::remove_file(i);
    }
    items.len()
}

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    rf_win::shell::ensure_com();
    let root = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap()).join("rf-bench-recycle");
    let _ = std::fs::remove_dir_all(&root);
    println!(
        "left in the bin from an earlier run, removed: {}",
        clean(&root)
    );

    // Windows' engine, as File Explorer deletes
    let a = root.join("explorer-way");
    make(&a, n);
    let t = Instant::now();
    let ok = rf_win::fileops::delete(std::slice::from_ref(&a), false);
    let shell_s = t.elapsed().as_secs_f64();
    println!(
        "Windows' engine: {n} files in {shell_s:.2} s ({ok:?}), folder gone: {}",
        !a.exists()
    );

    // rustyfiles: the folder renamed into the bin
    let b = root.join("rustyfiles-way");
    make(&b, n);
    let tracker = Arc::new(rf_win::fileops::Tracker::new(
        Box::new(|_, _, _| {}),
        Arc::new(AtomicBool::new(false)),
    ));
    let t = Instant::now();
    let left = rf_win::fastrecycle::recycle(std::slice::from_ref(&b), &tracker);
    let ours_s = t.elapsed().as_secs_f64();
    println!(
        "rustyfiles: {n} files in {:.3} s, left for the engine: {}, folder gone: {}",
        ours_s,
        left.len(),
        !b.exists()
    );
    println!("{:.0}x faster", shell_s / ours_s.max(1e-6));

    println!("this run's items removed from the bin: {}", clean(&root));
    let _ = std::fs::remove_dir_all(&root);
}
