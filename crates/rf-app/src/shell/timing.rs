//! `shell-timing.log` in the app's data folder: when the shell host reached each step of its start, in ms since its process was
//! created (one line per step, each step once, the file written anew by every host the guard starts as the shell).
//!
//! WHY (the user's PC, 2026-12-11, rustyfiles as the shell): at sign-in the screen stayed a solid colour for a while and the desktop's
//! shortcut pictures came "very, very late", and nothing said where the time went: the host's start is not traced unless an
//! environment variable asks for it, which no sign-in sets. A few lines per sign-in cost nothing and answer that the next time.
//! Only in a host the guard started as the shell (`shellhost::ready::VAR`); everywhere else every call does nothing.

use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The log's file name in the app's data folder.
pub const FILE: &str = "shell-timing.log";

/// The steps written so far by this process (`None` before the first: the file is then made anew).
static WRITTEN: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// Desktop icons drawn with their fallback in the frame being built (no picture yet): see [`icon_pending`] and [`frame_done`].
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// The names of the icons still without a picture in the frame being built (only while the log is on and the late list not written).
static PENDING_NAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// From this age of the process on, the first frame with icons still waiting writes their names once (the user, 2026-12-11: the
/// shortcuts' pictures come very late on the first sign-in of the day; which ones, is what the log has to say).
const LATE_MS: u64 = 1500;

/// The desktops (by their number of icons) whose late list was written: its text differs from frame to frame, so `mark`'s own
/// once-only does not hold it.
static LATE_WRITTEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // the shell host alone: the main app the guard starts beside it (`--background`) carries the same variable, and its "main" made
    // the file anew after the host's steps were in it (the first sign-in with this log, 2026-12-11: one line left)
    *ON.get_or_init(|| {
        std::env::var_os(rf_win::shellhost::ready::VAR).is_some()
            && std::env::args().any(|a| a == "--shell")
    })
}

/// Writes `step` with the process's age, once per process (a step already written is skipped).
pub fn mark(step: &str) {
    if !on() {
        return;
    }
    let mut g = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    let first = g.is_none();
    let written = g.get_or_insert_with(Vec::new);
    if written.iter().any(|s| s == step) {
        return;
    }
    written.push(step.to_string());
    let Some(dir) = crate::settings::local_data_dir() else {
        return;
    };
    let line = format!("{:>7} ms  {step}\r\n", rf_win::process_age_ms());
    let file = if first {
        std::fs::File::create(dir.join(FILE))
    } else {
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(dir.join(FILE))
    };
    if let Ok(mut f) = file {
        let _ = f.write_all(line.as_bytes());
    }
}

/// A frame of the desktop starts: no icon is pending in it yet.
pub fn frame_begin() {
    PENDING.store(0, Ordering::Relaxed);
    if on() {
        PENDING_NAMES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// An icon of the frame was drawn with its fallback: its picture (icon or thumbnail) has not come yet.
pub fn icon_pending(name: &str) {
    PENDING.fetch_add(1, Ordering::Relaxed);
    if on() {
        let mut names = PENDING_NAMES.lock().unwrap_or_else(|e| e.into_inner());
        if names.len() < 40 {
            names.push(name.to_string());
        }
    }
}

/// A frame of the desktop with `items` icons is built: the first frame with icons and the first in which every icon had its picture
/// are written.
pub fn frame_done(items: usize) {
    if !on() || items == 0 {
        return;
    }
    // one desktop window per monitor, each told apart by its number of icons (the first sign-in with this log: the small second
    // desktop's "every icon" line was read as the main one's, which still waited for 109 of its 124)
    mark(&format!(
        "desktop of {items} icons: first frame with its icons laid out"
    ));
    let pending = PENDING.load(Ordering::Relaxed);
    if pending == 0 {
        mark(&format!(
            "desktop of {items} icons: every icon has its picture"
        ));
    } else if rf_win::process_age_ms() >= LATE_MS {
        let mut written = LATE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
        if !written.contains(&items) {
            written.push(items);
            drop(written);
            let names = PENDING_NAMES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .join(", ");
            mark(&format!(
                "desktop of {items} icons: {pending} still without their picture after {LATE_MS} ms: {names}"
            ));
        }
    }
}
