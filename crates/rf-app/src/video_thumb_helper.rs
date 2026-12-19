//! The helper process of the video thumbnails: `rustyfiles.exe --thumb-helper` (the file manager's side and the protocol are in
//! `video_thumb`). It decodes a video's first picture on the graphics card and answers with the thumbnail's pixels.
//!
//! WHY ITS OWN PROCESS. The release profile aborts on a panic, and a graphics driver can crash outright: whichever of them happens
//! while a file is decoded ends only this process, and the file manager shows the shell's thumbnail for that file.
//!
//! WHAT IT CAN DO. Only what its parent asks on stdin, one request after another: read the named video (read only), answer on stdout.
//! It writes no file, opens no window, makes no connection, and logs nothing (stdout is the protocol). Nobody else can talk to it: its
//! stdin and stdout are the anonymous pipes of the process that started it. It still looks at what it is asked: an absolute path of a
//! file (not a device or a pipe) with the extension of a container it reads, and a size within limits.
//!
//! LIFETIME. It keeps its GPU device and compiled shaders between requests (the point of a helper over a process per file). It ends
//! when stdin closes or holds a request it cannot read (the reading thread ends the process even while a decode hangs), and after
//! `IDLE_EXIT` with no request.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use rf_win::thumbs::Bgra;
use rustdecoder::present::{Colorimetry, Converter, Params, Source};

pub const ARG: &str = "--thumb-helper";

/// With no request for this long the helper ends by itself (the file manager closes an idle one sooner; this is for the case it cannot).
const IDLE_EXIT: Duration = Duration::from_secs(5 * 60);
/// A thumbnail whose mean brightness (0-255) is below this is a black frame.
const BLACK: f64 = 10.0;

pub fn is_arg(first: Option<&str>) -> bool {
    first == Some(ARG)
}

/// Runs the helper; the exit code of the process.
pub fn run() -> i32 {
    // The helper's work gives way to the rest (the user, 2026-12-06: "the PC stutters" while a folder of 4K clips got its first
    // thumbnails): its CPU priority goes below normal and each GPU device it uses gets the lowest GPU priority (`low_gpu_priority`).
    // Measured on 207 and 159 cold clips scrolled through (notes/perf-2026-12-06.md): below normal 5.6 s / 4.1 s; Windows' background
    // mode 15.3 s / 8.1 s (it starved for CPU beside other busy programs), so not that one.
    lower_priority();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::Builder::new()
        .name("rf-thumb-helper-in".into())
        .spawn(move || {
            let mut stdin = std::io::BufReader::new(std::io::stdin());
            loop {
                match crate::video_thumb::read_request(&mut stdin) {
                    Ok(Some(req)) => {
                        if tx.send(req).is_err() {
                            return;
                        }
                    }
                    // the parent is gone (or sent what is no request): end now, also when a decode is hanging
                    Ok(None) => std::process::exit(0),
                    Err(_) => std::process::exit(1),
                }
            }
        });
    if reader.is_err() {
        return 1;
    }
    let mut out = std::io::stdout().lock();
    let mut converters: HashMap<usize, Converter> = HashMap::new();
    loop {
        let (path, size) = match rx.recv_timeout(IDLE_EXIT) {
            Ok(r) => r,
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => return 0,
        };
        let pic = if allowed(&path) {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                make(&mut converters, &path, size.clamp(16, 1024))
            }))
            .unwrap_or(None)
        } else {
            None
        };
        if crate::video_thumb::write_reply(&mut out, pic.as_ref()).is_err() || out.flush().is_err()
        {
            return 1;
        }
    }
}

/// What the helper agrees to open: a file (not a device name or a pipe) given by a full path, of a container it reads.
fn allowed(path: &Path) -> bool {
    path.is_absolute()
        && crate::video_thumb::is_video_file(path)
        && !path.to_string_lossy().starts_with(r"\\.\")
        && !path.to_string_lossy().starts_with(r"\\?\GLOBALROOT")
        && std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// Opens the file, decodes its first picture and makes the thumbnail on the GPU.
fn make(converters: &mut HashMap<usize, Converter>, path: &Path, size: u32) -> Option<Bgra> {
    // (only the start of a Matroska file is indexed: its whole table of a long film took over 5 s, issue 2116)
    let mut dec =
        rustdecoder::mkv::with_head_only(|| rustdecoder::VideoDecoder::open(path)).ok()?;
    let frame = dec.next_frame().ok()??;
    let info = dec.info().clone();
    let params = Params {
        colour: Colorimetry::from_vui(&info.vui, info.width, info.height),
        rotation: info.rotation,
        flip: false,
    };
    let gpu = dec.gpu();
    // (a device taken from rustdecoder's idle pool comes back as itself, so its converter is found again by the device's address)
    let key = windows::core::Interface::as_raw(&gpu.device) as usize;
    let mut conv = match converters.remove(&key) {
        Some(c) => c,
        None => {
            // (the first use of this device: from now on its work waits for the other programs' GPU work)
            low_gpu_priority(&gpu.device);
            Converter::new(&gpu.device, &gpu.context).ok()?
        }
    };
    let r = conv.thumbnail(&Source::from_frame(&frame), &params, size);
    // (kept for the next picture on this device: only a converter that worked is)
    if r.is_ok() {
        converters.insert(key, conv);
    }
    let (w, h, mut data) = r.ok()?;
    if w == 0
        || h == 0
        || w > crate::video_thumb::MAX_SIDE
        || h > crate::video_thumb::MAX_SIDE
        || data.len() != (w * h * 4) as usize
        || is_black(&data)
    {
        return None;
    }
    // (the picture of a video is opaque)
    for p in data.chunks_exact_mut(4) {
        p[3] = 255;
    }
    Some(Bgra {
        width: w,
        height: h,
        data,
    })
}

/// This process's CPU priority below normal (see `run`). Nothing happens when Windows refuses. `RUSTYFILES_VIDEO_PRIORITY` =
/// `normal` or `background` (Windows' background mode) instead, for measuring the choice.
fn lower_priority() {
    use windows::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, PROCESS_MODE_BACKGROUND_BEGIN,
        SetPriorityClass,
    };
    let how = std::env::var("RUSTYFILES_VIDEO_PRIORITY").unwrap_or_default();
    unsafe {
        let _ = match how.trim() {
            "normal" => return,
            "background" => SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN),
            _ => SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS),
        };
    }
}

/// The lowest GPU scheduling priority (-7) for `device`'s work: the desktop's compositor and the game in front are served first.
fn low_gpu_priority(device: &windows::Win32::Graphics::Direct3D11::ID3D11Device) {
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::core::Interface;
    // (`RUSTYFILES_VIDEO_GPU=normal`: left as it is, for measuring the choice)
    if std::env::var("RUSTYFILES_VIDEO_GPU").is_ok_and(|v| v.trim() == "normal") {
        return;
    }
    if let Ok(dxgi) = device.cast::<IDXGIDevice>() {
        let _ = unsafe { dxgi.SetGPUThreadPriority(-7) };
    }
}

/// Whether BGRA pixels are (nearly) black: the mean of the blue, green and red values below `BLACK`. Every 7th pixel is looked at.
fn is_black(bgra: &[u8]) -> bool {
    let (mut sum, mut n) = (0u64, 0u64);
    for p in bgra.chunks_exact(4).step_by(7) {
        sum += (p[0] as u64 + p[1] as u64 + p[2] as u64) / 3;
        n += 1;
    }
    n > 0 && (sum as f64 / n as f64) < BLACK
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A black picture is not a thumbnail; a dark but not black one is.
    #[test]
    fn a_black_first_picture_is_told_from_a_dark_one() {
        assert!(is_black(&vec![0u8; 4 * 64]));
        assert!(is_black(&[4u8, 6, 5, 255].repeat(64)));
        assert!(!is_black(&[30u8, 30, 30, 255].repeat(64)));
        assert!(!is_black(&[200u8, 200, 200, 255].repeat(64)));
        assert!(!is_black(&[]), "nothing to look at is not black");
    }

    /// The helper opens full paths of real video files only.
    #[test]
    fn the_helper_refuses_what_is_not_a_file_of_a_container_it_reads() {
        let dir = std::env::temp_dir().join(format!("rf-video-helper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = dir.join("a.mp4");
        std::fs::write(&ok, b"x").unwrap();
        std::fs::create_dir_all(dir.join("folder.mp4")).unwrap();
        assert!(allowed(&ok));
        assert!(!allowed(&dir.join("folder.mp4")), "a folder");
        assert!(!allowed(&dir.join("missing.mp4")));
        assert!(!allowed(Path::new("a.mp4")), "not a full path");
        assert!(!allowed(Path::new(r"\\.\pipe\x.mp4")));
        assert!(!allowed(Path::new(r"C:\Windows\notepad.exe")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file that is no video gives nothing and never a panic.
    #[test]
    fn a_file_that_is_no_video_gives_none() {
        let dir = std::env::temp_dir().join(format!("rf-video-helper-b-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("broken.mp4");
        std::fs::write(&p, b"this is not a movie").unwrap();
        let mut c = HashMap::new();
        assert!(make(&mut c, &p, 256).is_none());
        assert!(make(&mut c, &dir.join("missing.mp4"), 256).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
