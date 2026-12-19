//! Where the time of a many-small-files copy goes: our engine whole (`fastcopy::transfer`) against bare copies on the same 16
//! threads that add one of its per-file costs at a time, and robocopy /MT:16. Uses copy_bench's `small` set (run it once).
//!
//!     cargo run --release -p rf-win --example copy_parts -- [E:] [runs]
//!
//! The variants: `bare` (CopyFile2, no callback, folders made beforehand, the file list made beforehand); `+hold` (the source held
//! open while it is copied, as `hold_source`); `+callback` (CopyFile2's progress callback, doing nothing); `+both`; `listing` (only
//! walking the set, what the plan costs before the first byte); `copyfileex` (CopyFileExW, no callback); `transfer` (our engine as
//! a paste uses it); `robocopy-mt16`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Storage::FileSystem::{
    COPY_FILE_FAIL_IF_EXISTS, COPYFILE2_EXTENDED_PARAMETERS, COPYFILE2_MESSAGE,
    COPYFILE2_MESSAGE_ACTION, COPYFILE2_PROGRESS_CONTINUE, CopyFile2, CopyFileExW,
};
use windows::core::PCWSTR;

fn wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain([0]).collect()
}

fn list(dir: &Path, base: &Path, files: &mut Vec<PathBuf>, dirs: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if e.file_type().unwrap().is_dir() {
            dirs.push(p.strip_prefix(base).unwrap().to_path_buf());
            list(&p, base, files, dirs);
        } else {
            files.push(p.strip_prefix(base).unwrap().to_path_buf());
        }
    }
}

unsafe extern "system" fn nothing(
    _: *const COPYFILE2_MESSAGE,
    _: *const core::ffi::c_void,
) -> COPYFILE2_MESSAGE_ACTION {
    COPYFILE2_PROGRESS_CONTINUE
}

fn bare(
    src: &Path,
    dst: &Path,
    files: &[PathBuf],
    dirs: &[PathBuf],
    hold: bool,
    callback: bool,
    ex: bool,
) {
    bare_with(src, dst, files, dirs, hold, callback, ex, false)
}

/// `own`: read the file whole and write it with one call, its times set on the same handle (small files only).
fn bare_with(
    src: &Path,
    dst: &Path,
    files: &[PathBuf],
    dirs: &[PathBuf],
    hold: bool,
    callback: bool,
    ex: bool,
    own: bool,
) {
    for d in dirs {
        std::fs::create_dir_all(dst.join(d)).unwrap();
    }
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..std::env::var("THREADS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(16usize)
        {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(f) = files.get(i) else { return };
                    let (a, b) = (src.join(f), dst.join(f));
                    let _held = hold.then(|| {
                        use std::os::windows::fs::OpenOptionsExt;
                        std::fs::OpenOptions::new()
                            .read(true)
                            .share_mode(1 | 2)
                            .open(&a)
                            .ok()
                    });
                    if own {
                        use std::io::Write;
                        // OWN_STEPS: 0 create and close, 1 + write, 2 + times (default)
                        let steps: u8 = std::env::var("OWN_STEPS")
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(2);
                        let data = std::fs::read(&a).unwrap();
                        let meta = std::fs::metadata(&a).unwrap();
                        if std::env::var_os("OWN_NOBUF").is_some() {
                            // past Windows' cache: the data goes to the disk with the write, so the close has nothing to wait for
                            use std::os::windows::fs::OpenOptionsExt;
                            let mut f = std::fs::OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .custom_flags(0x2000_0000)
                                .open(&b)
                                .unwrap();
                            let padded = data.len().div_ceil(4096) * 4096;
                            let mut raw = vec![0u8; padded + 4096];
                            let off = raw.as_ptr().align_offset(4096);
                            raw[off..off + data.len()].copy_from_slice(&data);
                            if padded > 0 {
                                f.write_all(&raw[off..off + padded]).unwrap();
                            }
                            drop(f);
                            if padded != data.len() {
                                let g = std::fs::OpenOptions::new().write(true).open(&b).unwrap();
                                g.set_len(data.len() as u64).unwrap();
                            }
                            let g = std::fs::OpenOptions::new().write(true).open(&b).unwrap();
                            let _ = g.set_times(
                                std::fs::FileTimes::new()
                                    .set_modified(meta.modified().unwrap())
                                    .set_accessed(meta.accessed().unwrap()),
                            );
                            continue;
                        }
                        let mut f = std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&b)
                            .unwrap();
                        if std::env::var_os("OWN_PRESIZE").is_some() {
                            // the final size first, then the data
                            f.set_len(data.len() as u64).unwrap();
                        }
                        if steps >= 1 {
                            f.write_all(&data).unwrap();
                        }
                        if steps >= 2 {
                            let _ = f.set_times(
                                std::fs::FileTimes::new()
                                    .set_modified(meta.modified().unwrap())
                                    .set_accessed(meta.accessed().unwrap()),
                            );
                        }
                        continue;
                    }
                    let (wa, wb) = (wide(&a), wide(&b));
                    unsafe {
                        if ex {
                            let _ = CopyFileExW(
                                PCWSTR(wa.as_ptr()),
                                PCWSTR(wb.as_ptr()),
                                None,
                                None,
                                None,
                                COPY_FILE_FAIL_IF_EXISTS,
                            );
                        } else {
                            let params = COPYFILE2_EXTENDED_PARAMETERS {
                                dwSize: std::mem::size_of::<COPYFILE2_EXTENDED_PARAMETERS>() as u32,
                                dwCopyFlags: windows::Win32::Storage::FileSystem::COPYFILE_FLAGS(
                                    COPY_FILE_FAIL_IF_EXISTS.0,
                                ),
                                pfCancel: std::ptr::null_mut(),
                                pProgressRoutine: if callback { Some(nothing) } else { None },
                                pvCallbackContext: std::ptr::null_mut(),
                            };
                            let _ =
                                CopyFile2(PCWSTR(wa.as_ptr()), PCWSTR(wb.as_ptr()), Some(&params));
                        }
                    }
                }
            });
        }
    });
}

fn main() {
    rf_win::shell::ensure_com();
    let drive = std::env::args().nth(1).unwrap_or("E:".into());
    let runs: usize = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let src =
        PathBuf::from(std::env::var("LOCALAPPDATA").unwrap()).join(r"rf-bench-copy\src\small");
    assert!(
        src.is_dir(),
        "run copy_bench once first: {} is missing",
        src.display()
    );
    let root = if drive.eq_ignore_ascii_case("C:") {
        PathBuf::from(std::env::var("LOCALAPPDATA").unwrap()).join(r"rf-bench-copy\dst")
    } else {
        PathBuf::from(format!(r"{drive}\rf-bench-copy-dst"))
    };
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    list(&src, &src, &mut files, &mut dirs);
    println!(
        "{} files, {} folders, to {}",
        files.len(),
        dirs.len(),
        root.display()
    );

    let variants: Vec<&str> = std::env::args()
        .nth(3)
        .map(|v| {
            v.split(',')
                .map(|x| &*Box::leak(x.to_string().into_boxed_str()))
                .collect()
        })
        .unwrap_or_else(|| {
            vec![
                "listing",
                "bare",
                "+hold",
                "+callback",
                "+both",
                "copyfileex",
                "own",
                "transfer",
                "robocopy-mt16",
            ]
        });
    let mut times: Vec<Vec<f64>> = vec![Vec::new(); variants.len()];
    for r in 0..runs {
        for k in 0..variants.len() {
            let k = (k + r) % variants.len();
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            std::thread::sleep(Duration::from_secs(2));
            let dst = root.join("small");
            let t = Instant::now();
            match variants[k] {
                "listing" => {
                    let (mut f, mut d) = (Vec::new(), Vec::new());
                    list(&src, &src, &mut f, &mut d);
                }
                "bare" => bare(&src, &dst, &files, &dirs, false, false, false),
                "+hold" => bare(&src, &dst, &files, &dirs, true, false, false),
                "+callback" => bare(&src, &dst, &files, &dirs, false, true, false),
                "+both" => bare(&src, &dst, &files, &dirs, true, true, false),
                "copyfileex" => bare(&src, &dst, &files, &dirs, false, false, true),
                "own" => bare_with(&src, &dst, &files, &dirs, false, false, false, true),
                "spread" => {
                    // consecutive files in different folders: the threads never create in the same folder at once
                    let mut by_dir: std::collections::BTreeMap<PathBuf, Vec<PathBuf>> =
                        Default::default();
                    for f in &files {
                        by_dir
                            .entry(f.parent().unwrap().to_path_buf())
                            .or_default()
                            .push(f.clone());
                    }
                    let lists: Vec<Vec<PathBuf>> = by_dir.into_values().collect();
                    let mut spread = Vec::with_capacity(files.len());
                    for i in 0..lists.iter().map(Vec::len).max().unwrap_or(0) {
                        for l in &lists {
                            if let Some(f) = l.get(i) {
                                spread.push(f.clone());
                            }
                        }
                    }
                    bare(&src, &dst, &spread, &dirs, false, false, false)
                }
                "transfer" => {
                    let tracker = Arc::new(rf_win::fileops::Tracker::new(
                        Box::new(|_, _, _| {}),
                        Arc::new(AtomicBool::new(false)),
                    ));
                    let _ = rf_win::fastcopy::transfer(
                        rf_win::fileops::Transfer::Copy,
                        std::slice::from_ref(&src),
                        &root,
                        tracker,
                    );
                }
                "robocopy1" | "robocopyJ" => {
                    let mut c = std::process::Command::new("robocopy");
                    c.arg(&src)
                        .arg(&dst)
                        .args(["/E", "/NFL", "/NDL", "/NJH", "/NJS", "/NP", "/R:0", "/W:0"]);
                    if variants[k] == "robocopyJ" {
                        c.arg("/J");
                    }
                    let _ = c.stdout(std::process::Stdio::null()).status();
                }
                "pscopy" => {
                    let _ = std::process::Command::new("powershell")
                        .args([
                            "-NoProfile",
                            "-Command",
                            &format!(
                                "Copy-Item -LiteralPath '{}' -Destination '{}' -Recurse",
                                src.display(),
                                dst.display()
                            ),
                        ])
                        .stdout(std::process::Stdio::null())
                        .status();
                }
                "cmdcopy" => {
                    std::fs::create_dir_all(&dst).unwrap();
                    let script = format!(
                        r#"for /d %d in ("{}\*") do @(mkdir "{}\%~nxd" & copy /y "%d\*.*" "{}\%~nxd" >nul)"#,
                        src.display(),
                        dst.display(),
                        dst.display()
                    );
                    use std::os::windows::process::CommandExt;
                    let _ = std::process::Command::new("cmd")
                        .raw_arg(format!("/c {script}"))
                        .stdout(std::process::Stdio::null())
                        .status();
                }
                "xcopy" => {
                    let _ = std::process::Command::new("xcopy")
                        .arg(&src)
                        .arg(format!("{}\\", dst.display()))
                        .args(["/E", "/I", "/Q", "/Y"])
                        .stdout(std::process::Stdio::null())
                        .status();
                }
                _ => {
                    let _ = std::process::Command::new("robocopy")
                        .arg(&src)
                        .arg(&dst)
                        .args([
                            "/E", "/NFL", "/NDL", "/NJH", "/NJS", "/NP", "/R:0", "/W:0", "/MT:16",
                        ])
                        .stdout(std::process::Stdio::null())
                        .status();
                }
            }
            times[k].push(t.elapsed().as_secs_f64() * 1000.0);
        }
    }
    let _ = std::fs::remove_dir_all(&root);
    for (k, v) in variants.iter().enumerate() {
        let mut t = times[k].clone();
        t.sort_by(f64::total_cmp);
        println!(
            "  {v:14} {:>7.0} ms   runs {:?}",
            t[t.len() / 2],
            t.iter().map(|x| x.round()).collect::<Vec<_>>()
        );
    }
}
