//! Explorer's desktop icons are hidden while rustyfiles' see-through desktop is up (issue 2782).
//!
//! WHY: beside Explorer, "Live wallpaper apps" makes the cover windows transparent, so that Wallpaper Engine or Lively, drawing behind
//! Explorer's icons, show through them. Explorer's own icons (its `SysListView32` "FolderView") showed through with them, under ours:
//! two sets of icons, and only ours took the clicks. An opaque cover hides Explorer's icons by itself, so nothing is hidden then.
//!
//! WHAT IS CHANGED: the visibility of that one Explorer window, nothing else: not Windows' "Show desktop icons" setting (which our
//! desktop follows), not the registry. It is hidden only when it is visible, and only the window this process hid is shown again,
//! never while Windows' "Show desktop icons" is off. Every way out gives it back: the desktop becoming opaque again or stopping
//! ([`show_back`]), a panic ([`show_back_now`]), and for a process that was killed or crashed hard, a small record file read at the
//! next start of any rustyfiles process ([`recover`]). Explorer starting again makes a new, visible window by itself.
//!
//! Nothing here waits for Explorer: the lookups read the window manager's own state and send no message, and the change is posted
//! (`ShowWindowAsync`), so a hung Explorer cannot hold the interface thread.

use std::path::Path;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};

use windows::Win32::Foundation::{CloseHandle, FILETIME, HWND};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetExitCodeProcess, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetClassNameW, GetParent, GetShellWindow, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, SW_HIDE, SW_SHOWNA, ShowWindowAsync,
};
use windows::core::{PCWSTR, w};

/// The record file's name, in the settings folder.
pub const RECORD_FILE: &str = "explorer-icons-hidden.txt";

const HEADER: &str = "rustyfiles explorer-icons 1";

/// The Explorer window this process hid (0: none) and the Explorer process it belongs to.
static HIDDEN: AtomicIsize = AtomicIsize::new(0);
static HIDDEN_PID: AtomicU32 = AtomicU32::new(0);

/// Who hid which window: what the record file holds, so that the next start can give the window back after a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    pub hider_pid: u32,
    /// The hiding process's creation time (the system's 100 ns count), so that a later process given the same id is not taken for it.
    pub hider_created: u64,
    pub view: isize,
    pub explorer_pid: u32,
}

impl Record {
    pub fn to_text(&self) -> String {
        format!(
            "{HEADER}\n{} {} {} {}\n",
            self.hider_pid, self.hider_created, self.view, self.explorer_pid
        )
    }

    pub fn parse(text: &str) -> Option<Record> {
        let mut lines = text.lines();
        if lines.next()?.trim() != HEADER {
            return None;
        }
        let mut f = lines.next()?.split_whitespace();
        let rec = Record {
            hider_pid: f.next()?.parse().ok()?,
            hider_created: f.next()?.parse().ok()?,
            view: f.next()?.parse().ok()?,
            explorer_pid: f.next()?.parse().ok()?,
        };
        (f.next().is_none() && rec.view != 0 && rec.explorer_pid != 0).then_some(rec)
    }
}

/// What [`recover`] does with a record left by an earlier process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// The hiding process is this one or still runs: the record is its own, left alone.
    Leave,
    /// The hider is gone: the file goes, and the window is shown again when `show` (it is still Explorer's hidden icon window and
    /// Windows' "Show desktop icons" is on).
    Clear { show: bool },
}

/// The pure rule of [`recover`].
pub fn recovery(
    hider_running: bool,
    window_is_it: bool,
    visible: bool,
    icons_off_in_windows: bool,
) -> Recovery {
    if hider_running {
        return Recovery::Leave;
    }
    Recovery::Clear {
        show: window_is_it && !visible && !icons_off_in_windows,
    }
}

fn hwnd(h: isize) -> HWND {
    HWND(h as *mut _)
}

fn owner_pid(h: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: a plain out value; a dead handle gives 0.
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

fn class_is(h: HWND, want: &str) -> bool {
    let mut buf = [0u16; 64];
    // SAFETY: the buffer is ours and its length is passed with it.
    let n = unsafe { GetClassNameW(h, &mut buf) };
    n > 0 && String::from_utf16_lossy(&buf[..n as usize]) == want
}

/// Whether `view` is still Explorer's desktop icon window of process `explorer_pid`: a window handle can be given to another window
/// once the first one is gone.
fn is_explorer_view(view: isize, explorer_pid: u32) -> bool {
    let h = hwnd(view);
    // SAFETY: these only read the window manager's state; a dead handle answers false / null.
    unsafe {
        if !IsWindow(Some(h)).as_bool()
            || owner_pid(h) != explorer_pid
            || !class_is(h, "SysListView32")
        {
            return false;
        }
        GetParent(h).is_ok_and(|p| !p.0.is_null() && class_is(p, "SHELLDLL_DefView"))
    }
}

/// Explorer's desktop icon window and Explorer's process id, or `None` when Explorer is not the shell (rustyfiles as the shell, whose
/// own wallpaper host's windows are left out; `ShellAppRuntime`'s bare `Progman` has no icon window).
fn explorer_view() -> Option<(isize, u32)> {
    // SAFETY: the calls below only read the window manager's state.
    let shell = unsafe { GetShellWindow() };
    if shell.0.is_null() {
        return None;
    }
    let pid = owner_pid(shell);
    if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
        return None;
    }
    // (Windows 10 and 11 up to 23H2 move the icons into a `WorkerW` above the wallpaper's once a wallpaper program asked for one)
    let anchor = hwnd(super::wallhost::explorer_desktop_anchor(shell.0 as isize));
    let defview =
        unsafe { FindWindowExW(Some(anchor), None, w!("SHELLDLL_DefView"), PCWSTR::null()) }
            .ok()
            .filter(|h| !h.0.is_null())?;
    let view = unsafe { FindWindowExW(Some(defview), None, w!("SysListView32"), PCWSTR::null()) }
        .ok()
        .filter(|h| !h.0.is_null())?;
    (owner_pid(view) == pid).then_some((view.0 as isize, pid))
}

/// Whether process `pid` created at `created` (the system's 100 ns count) still runs. A process that was ended but is still held
/// open by somebody can be asked for its times, so its exit code is looked at too.
fn still_running(pid: u32, created: u64) -> bool {
    /// `STILL_ACTIVE`: the exit code of a process that has not ended.
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: the handle is closed here; the times and the code are plain out values.
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let (mut made, mut ended, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let same = GetProcessTimes(handle, &mut made, &mut ended, &mut kernel, &mut user).is_ok()
            && (u64::from(made.dwHighDateTime) << 32 | u64::from(made.dwLowDateTime)) == created;
        let mut code = 0u32;
        let alive = GetExitCodeProcess(handle, &mut code).is_ok() && code == STILL_ACTIVE;
        let _ = CloseHandle(handle);
        created != 0 && same && alive
    }
}

/// Windows' own "Show desktop icons" is off (`Explorer\Advanced\HideIcons` = 1): Explorer keeps its icon window hidden itself, and it
/// is not ours to show.
fn icons_off_in_windows() -> bool {
    windows_registry::CURRENT_USER
        .open(rf_core::desktop::virtuals::KEY_ADVANCED)
        .and_then(|k| k.get_u32("HideIcons"))
        .is_ok_and(|v| v == 1)
}

/// Hides Explorer's desktop icon window while it is visible (called again and again while the desktop is see-through: Explorer
/// restarting, or Windows' "Show desktop icons" turned on, shows it again). `record`: where to write down what was hidden first.
pub fn hide(record: Option<&Path>) {
    let Some((view, explorer_pid)) = explorer_view() else {
        return;
    };
    let h = hwnd(view);
    // SAFETY: reads the window manager's state.
    if !unsafe { IsWindowVisible(h) }.as_bool() {
        // hidden by us already, or by Windows' "Show desktop icons" being off (then it is not ours to give back)
        return;
    }
    if HIDDEN.load(Ordering::Acquire) == view {
        // ours already (Explorer has not taken the last hide yet, or showed the window again): hide again, the record stands
        // SAFETY: posts the change.
        let _ = unsafe { ShowWindowAsync(h, SW_HIDE) };
        return;
    }
    if let Some(path) = record {
        // SAFETY: `GetCurrentProcessId` has no preconditions.
        let me = unsafe { GetCurrentProcessId() };
        let rec = Record {
            hider_pid: me,
            hider_created: crate::appvolume::created_at(me),
            view,
            explorer_pid,
        };
        if let Err(e) = std::fs::write(path, rec.to_text()) {
            // (still hidden: every way out of this process gives it back; only a hard crash would leave it to Explorer's next start)
            log::warn!(
                "desktop: the record of Explorer's hidden icons could not be written to {}: {e}",
                path.display()
            );
        }
    }
    // (the process id first: a reader that sees the window sees its process too, a panic hook on another thread included)
    HIDDEN_PID.store(explorer_pid, Ordering::Release);
    HIDDEN.store(view, Ordering::Release);
    // SAFETY: posts the change; returns at once whatever Explorer is doing.
    let _ = unsafe { ShowWindowAsync(h, SW_HIDE) };
    log::info!(
        "desktop: Explorer's desktop icons hidden under the see-through desktop (issue 2782)"
    );
}

/// Shows the window this process hid, if it did. Safe to call any time, and twice.
pub fn show_back(record: Option<&Path>) {
    if !show_back_now() {
        return;
    }
    if let Some(path) = record
        && let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!(
            "desktop: the record of Explorer's hidden icons could not be removed ({}): {e}",
            path.display()
        );
    }
    log::info!("desktop: Explorer's desktop icons given back");
}

/// [`show_back`] without the file, for a panic: no lock, no file. True when this process had hidden one.
pub fn show_back_now() -> bool {
    let view = HIDDEN.swap(0, Ordering::AcqRel);
    let explorer_pid = HIDDEN_PID.swap(0, Ordering::AcqRel);
    if view == 0 {
        return false;
    }
    // No look at the window's visibility: the hide is posted, and Explorer may not have taken it yet (busy, or a quick on and off).
    // The window would still read as visible, and the hide would come after and stay. Posted after it, the show comes after it too.
    // SAFETY: reads the window manager's state, then posts the change.
    if is_explorer_view(view, explorer_pid) && !icons_off_in_windows() {
        let _ = unsafe { ShowWindowAsync(hwnd(view), SW_SHOWNA) };
    }
    true
}

/// At a process's start: a record left by a process that is gone (killed, crashed hard) means Explorer's icons may still be hidden.
/// They are shown again and the record goes. A record of a process that still runs (the dock, while this is a folder window) is left.
pub fn recover(record: &Path) {
    let text = match std::fs::read_to_string(record) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            log::warn!(
                "desktop: the record of Explorer's hidden icons could not be read ({}): {e}",
                record.display()
            );
            return;
        }
    };
    let action = match Record::parse(&text) {
        None => Recovery::Clear { show: false },
        Some(rec) => {
            let running = still_running(rec.hider_pid, rec.hider_created);
            let window_is_it = is_explorer_view(rec.view, rec.explorer_pid);
            // SAFETY: reads the window manager's state.
            let visible = window_is_it && unsafe { IsWindowVisible(hwnd(rec.view)) }.as_bool();
            let action = recovery(running, window_is_it, visible, icons_off_in_windows());
            if action == (Recovery::Clear { show: true }) {
                // SAFETY: posts the change.
                let _ = unsafe { ShowWindowAsync(hwnd(rec.view), SW_SHOWNA) };
                log::info!(
                    "desktop: Explorer's desktop icons, left hidden by a process that is gone, shown again"
                );
            }
            action
        }
    };
    if matches!(action, Recovery::Clear { .. }) {
        let _ = std::fs::remove_file(record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_reads_back_as_written_and_anything_else_is_refused() {
        let rec = Record {
            hider_pid: 4242,
            hider_created: 133_900_000_000_000_000,
            view: 0x0002_01a4,
            explorer_pid: 7,
        };
        assert_eq!(Record::parse(&rec.to_text()), Some(rec));
        for bad in [
            "",
            "rustyfiles explorer-icons 1\n",
            "rustyfiles explorer-icons 2\n1 2 3 4\n",
            "x\n1 2 3 4\n",
            "rustyfiles explorer-icons 1\n1 2 3\n",
            "rustyfiles explorer-icons 1\n1 2 3 4 5\n",
            "rustyfiles explorer-icons 1\n1 2 0 4\n",
            "rustyfiles explorer-icons 1\n1 2 3 0\n",
            "rustyfiles explorer-icons 1\n-1 2 3 4\n",
        ] {
            assert_eq!(Record::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn only_a_gone_hiders_window_is_shown_again_and_only_when_it_is_still_explorers_and_hidden() {
        // the dock still runs (this is a folder window starting): its record is its own
        assert_eq!(recovery(true, true, false, false), Recovery::Leave);
        // the dock is gone, the icons still hidden: shown again
        assert_eq!(
            recovery(false, true, false, false),
            Recovery::Clear { show: true }
        );
        // Explorer started again (the handle is another window's, or none), or the icons are visible already: the file just goes
        assert_eq!(
            recovery(false, false, false, false),
            Recovery::Clear { show: false }
        );
        assert_eq!(
            recovery(false, true, true, false),
            Recovery::Clear { show: false }
        );
        // the user turned Windows' "Show desktop icons" off meanwhile: that is Explorer's to keep hidden
        assert_eq!(
            recovery(false, true, false, true),
            Recovery::Clear { show: false }
        );
    }
}
