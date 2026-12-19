//! Seer (1218.io) as the Space previewer instead of DirectLook: Settings › DirectLook › "Space opens Seer".
//! Seer watches Explorer's windows by itself, so rustyfiles hands it the focused file over Seer's
//! `WM_COPYDATA` IPC (`SeerWindowClass`, commands `5000` invoke/toggle and `5004` visibility query, per
//! `ccseer/Seer-sdk`).
//!
//! Sending `SEER_INVOKE_W32` (5000) opens a preview when Seer is hidden, switches to the new path when Seer
//! is showing another file, and hides the preview when sent the same path again. Seer asks for at least
//! 200 ms between invoke commands, so all IPC runs on one worker thread that coalesces rapid selection moves.
//!
//! Everything here may block (`SendMessageTimeoutW`, process start): the callers never wait on the UI thread.

use std::borrow::Cow;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, Once};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COPYDATA,
};
use windows::core::{PCWSTR, w};

/// `SEER_INVOKE_W32`: UTF-16 NUL-terminated path; opens, switches, or toggles closed on the same path.
const SEER_INVOKE_W32: usize = 5000;
/// `SEER_IS_VISIBLE`: returns 1 while Seer's preview window is visible, 0 otherwise.
const SEER_IS_VISIBLE: usize = 5004;
/// Minimum interval between `SEER_INVOKE_W32` commands recommended by Seer's SDK.
const MIN_INTERVAL: Duration = Duration::from_millis(200);
/// How long a just-started Seer gets to create `SeerWindowClass`.
const START_WAIT: Duration = Duration::from_secs(6);
/// Timeout for `SEER_INVOKE_W32` (cold-starting heavy viewers like WebEngine Markdown/PDF can take a few seconds).
const INVOKE_TIMEOUT_MS: u32 = 5000;
/// Timeout for the fast `SEER_IS_VISIBLE` query.
const QUERY_TIMEOUT_MS: u32 = 1000;

/// Strips a `\\?\` extended-length prefix so Seer receives a plain Windows path (`\\?\UNC\a\b` -> `\\a\b`).
fn normalize_path(path: &Path) -> Cow<'_, str> {
    let s = path.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        Cow::Owned(format!(r"\\{unc}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        Cow::Owned(rest.to_string())
    } else {
        s
    }
}

/// Encodes `path` as UTF-16LE with a trailing NUL, as `SEER_INVOKE_W32` expects.
fn encode_path(path: &Path) -> Vec<u16> {
    let norm = normalize_path(path);
    std::ffi::OsStr::new(norm.as_ref())
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Seer's IPC window, if Seer is running.
fn seer_window() -> Option<HWND> {
    unsafe { FindWindowW(w!("SeerWindowClass"), PCWSTR::null()) }
        .ok()
        .filter(|h| !h.is_invalid())
}

/// Sends one `WM_COPYDATA` command to `hwnd`. `None` when Seer did not answer in time or is gone.
fn send_copydata(hwnd: HWND, cmd: usize, wide: Option<&[u16]>, timeout_ms: u32) -> Option<usize> {
    let (cb, ptr) = match wide {
        Some(buf) => (
            (buf.len() * std::mem::size_of::<u16>()) as u32,
            buf.as_ptr() as *mut std::ffi::c_void,
        ),
        None => (0, std::ptr::null_mut()),
    };
    let cds = COPYDATASTRUCT {
        dwData: cmd,
        cbData: cb,
        lpData: ptr,
    };
    let mut result = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&cds as *const _ as isize),
            SMTO_ABORTIFHUNG,
            timeout_ms,
            Some(&mut result),
        )
    };
    (ok.0 != 0).then_some(result)
}

/// Whether Seer is running and currently showing a preview window.
fn is_visible() -> bool {
    seer_window()
        .and_then(|h| send_copydata(h, SEER_IS_VISIBLE, None, QUERY_TIMEOUT_MS))
        .is_some_and(|r| r != 0)
}

/// Sends `SEER_INVOKE_W32` with `path` to a running Seer; false when Seer is not running or did not answer.
fn invoke(path: &Path) -> bool {
    let Some(hwnd) = seer_window() else {
        return false;
    };
    let wide = encode_path(path);
    send_copydata(hwnd, SEER_INVOKE_W32, Some(&wide), INVOKE_TIMEOUT_MS).is_some()
}

/// A desktop install's `Seer.exe`, if there is one: in the usual folders, else where its uninstall entry says it was put.
fn desktop_exe() -> Option<PathBuf> {
    let mut places = Vec::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(d) = std::env::var_os(var) {
            places.push(PathBuf::from(d).join(r"Seer\Seer.exe"));
        }
    }
    if let Some(d) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(d);
        places.push(base.join(r"Programs\Seer\Seer.exe"));
        places.push(base.join(r"Seer\Seer.exe"));
    }
    places
        .into_iter()
        .find(|p| p.is_file())
        .or_else(|| rf_win::editors::registered_program("Seer", "Seer.exe"))
}

/// Starts Seer if a desktop install can be found.
fn start() -> bool {
    desktop_exe().is_some_and(|exe| std::process::Command::new(exe).spawn().is_ok())
}

/// Space: Seer opens `path`, switches to it, or closes it if already shown. Starts Seer when it is not running.
pub fn toggle(path: &Path) -> bool {
    if invoke(path) {
        return true;
    }
    if !start() {
        log::warn!("seer: not running and could not be started");
        return false;
    }
    let until = Instant::now() + START_WAIT;
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(150));
        if invoke(path) {
            return true;
        }
    }
    log::warn!("seer: started, but SeerWindowClass did not appear");
    false
}

/// Whether a selection move to `path` should send `SEER_INVOKE_W32`.
/// Skipped when Seer is hidden, or when Seer is already showing `path` (sending the same path again would close it).
fn should_follow(path: &Path, shown: Option<&Path>, visible: bool) -> bool {
    visible && shown.is_none_or(|s| !s.as_os_str().eq_ignore_ascii_case(path.as_os_str()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Request {
    Space(PathBuf),
    Follow(PathBuf),
}

/// Stores the next request in the single pending slot without letting a follow overwrite an unhandled Space press.
fn enqueue_pending(slot: &mut Option<Request>, req: Request) {
    if matches!(req, Request::Follow(_)) && matches!(slot, Some(Request::Space(_))) {
        return;
    }
    *slot = Some(req);
}

static USED: AtomicBool = AtomicBool::new(false);
static FOLLOWED: Mutex<Option<PathBuf>> = Mutex::new(None);
static PENDING: Mutex<Option<Request>> = Mutex::new(None);
static WAKE: Condvar = Condvar::new();
static WORKER_STARTED: Once = Once::new();

fn ensure_worker() {
    WORKER_STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("seer-ipc".into())
            .spawn(worker_loop);
    });
}

fn worker_loop() {
    let mut last_invoke: Option<Instant> = None;
    let mut shown: Option<PathBuf> = None;
    loop {
        let mut req = {
            let mut guard = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            while guard.is_none() {
                guard = WAKE.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            guard.take().unwrap()
        };
        // Respect Seer's 200 ms minimum interval between invokes; coalesce newer Follow requests while waiting.
        while let Some(prev) = last_invoke
            && let Some(wait) = MIN_INTERVAL.checked_sub(prev.elapsed())
        {
            if matches!(req, Request::Follow(_)) {
                let guard = PENDING.lock().unwrap_or_else(|e| e.into_inner());
                let (mut guard, _) = WAKE
                    .wait_timeout(guard, wait)
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(newer) = guard.take() {
                    req = newer;
                }
            } else {
                std::thread::sleep(wait);
            }
        }
        match req {
            Request::Space(path) => {
                let ok = toggle(&path);
                log::info!(
                    "seer: Space on {} -> {}",
                    path.display(),
                    if ok { "sent" } else { "not reached" }
                );
                last_invoke = Some(Instant::now());
                if ok {
                    USED.store(true, Ordering::Relaxed);
                    shown = is_visible().then_some(path);
                }
            }
            Request::Follow(path) => {
                let visible = is_visible();
                if !visible {
                    shown = None;
                    continue;
                }
                if !should_follow(&path, shown.as_deref(), true) {
                    continue;
                }
                if invoke(&path) {
                    last_invoke = Some(Instant::now());
                    shown = is_visible().then_some(path);
                }
            }
        }
    }
}

/// Space in the list with Seer chosen: handed off to the worker thread, as IPC and process start block.
pub fn space(path: PathBuf) {
    *FOLLOWED.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.clone());
    ensure_worker();
    enqueue_pending(
        &mut PENDING.lock().unwrap_or_else(|e| e.into_inner()),
        Request::Space(path),
    );
    WAKE.notify_one();
}

/// The focused item of the active list (each frame): once Seer has been used, a new item updates an open Seer preview.
pub fn selection_is(path: &Path) {
    if !USED.load(Ordering::Relaxed) {
        return;
    }
    let mut last = FOLLOWED.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_deref() == Some(path) {
        return;
    }
    *last = Some(path.to_path_buf());
    drop(last);
    ensure_worker();
    enqueue_pending(
        &mut PENDING.lock().unwrap_or_else(|e| e.into_inner()),
        Request::Follow(path.to_path_buf()),
    );
    WAKE.notify_one();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_path_strips_verbatim_prefixes() {
        assert_eq!(
            normalize_path(Path::new(r"C:\A folder\photo.jpg")),
            r"C:\A folder\photo.jpg"
        );
        assert_eq!(
            normalize_path(Path::new(r"\\?\C:\A folder\photo.jpg")),
            r"C:\A folder\photo.jpg"
        );
        assert_eq!(
            normalize_path(Path::new(r"\\?\UNC\server\share\a.txt")),
            r"\\server\share\a.txt"
        );
    }

    #[test]
    fn encode_path_is_utf16_with_trailing_nul() {
        let wide = encode_path(Path::new(r"\\?\C:\a.txt"));
        let expected: Vec<u16> = r"C:\a.txt"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        assert_eq!(wide, expected);
    }

    #[test]
    fn follow_skips_when_hidden_or_already_shown() {
        let a = Path::new(r"C:\dir\a.txt");
        let a_upper = Path::new(r"c:\DIR\A.TXT");
        let b = Path::new(r"C:\dir\b.txt");
        assert!(
            !should_follow(b, Some(a), false),
            "hidden preview must not be opened by moving selection"
        );
        assert!(
            !should_follow(a, Some(a), true),
            "re-sending the shown file would toggle Seer closed"
        );
        assert!(
            !should_follow(a_upper, Some(a), true),
            "Windows paths match case-insensitively"
        );
        assert!(should_follow(b, Some(a), true));
        assert!(should_follow(b, None, true));
    }

    #[test]
    fn pending_follow_does_not_overwrite_space() {
        let mut slot = None;
        enqueue_pending(&mut slot, Request::Follow(PathBuf::from(r"C:\a")));
        enqueue_pending(&mut slot, Request::Follow(PathBuf::from(r"C:\b")));
        assert_eq!(
            slot,
            Some(Request::Follow(PathBuf::from(r"C:\b"))),
            "rapid follows coalesce to latest"
        );

        enqueue_pending(&mut slot, Request::Space(PathBuf::from(r"C:\c")));
        enqueue_pending(&mut slot, Request::Follow(PathBuf::from(r"C:\d")));
        assert_eq!(
            slot,
            Some(Request::Space(PathBuf::from(r"C:\c"))),
            "follow must not drop an unhandled Space"
        );
    }

    /// Manual: `RF_SEER_PATH=<file> cargo test -p rf-app --lib seer::tests::manual_toggle -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn manual_toggle() {
        let p = PathBuf::from(std::env::var("RF_SEER_PATH").unwrap());
        println!("window {:?}, visible {}", seer_window(), is_visible());
        println!("toggle -> {}, visible {}", toggle(&p), is_visible());
    }
}
