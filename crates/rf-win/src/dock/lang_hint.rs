//! The input language shown for a moment where the user types, when it was switched (Settings > Dock, "Dil değişince göster"; off by
//! default). A user: "it is unclear which language you are typing in; on a MacBook a small sign shows what you switched to". Windows
//! shows the new language only in the taskbar's corner (the dock's right island, `crate::inputlang`), far from the text.
//!
//! WHAT IS A SWITCH ([`SwitchWatch`], pure). The layout belongs to a THREAD (see `crate::inputlang`), so the language read for "the
//! window in front" also changes when the keyboard simply goes to another window whose thread types in another layout (Windows' "a
//! different input method for each app window"). That is not a switch and shows nothing. A switch is: the SAME window has the keyboard
//! at two readings in a row and its layout changed between them. Three more rules keep it truthful:
//!
//! * The first reading only learns what is there (the dock's start, the setting switched on, a layout added or removed): nothing is
//!   shown for a language nobody switched to just now.
//! * A window that has just got the keyboard is given [`SETTLE_MS`] before a change of its layout counts. With one input method for
//!   every window (Windows' default), a thread takes up the layout chosen elsewhere only when its window is activated, a moment after
//!   the focus moved: read in that moment, the new window's layout changes under the same window, and that is still the focus change.
//! * A thread that is busy when its window gets the keyboard (Office, Visual Studio, Photoshop at work) takes up that layout later
//!   than [`SETTLE_MS`], up to a few seconds. So the FIRST change of a new window's layout, within [`PICKUP_MS`] of it getting the
//!   keyboard, TO the layout the window before it had, is that pick-up too, however late it comes. What is given up: going to a
//!   window and switching it, within those two seconds, to the language of the window just left shows nothing.
//! * A reading whose window in front is a PASSING one (another program's always-on-top tool window: a shell flyout, a switcher) is
//!   left out, as a reading with no window in front is: the window that had the keyboard before it is still the one compared. If
//!   Windows' own language flyout (Win+Space) takes the front while it is up, the switch is still seen in the window the user went
//!   back to. What is given up: a switch made inside such a window itself (a launcher's search box) shows nothing.
//!
//! WHERE IT GOES. Next to the text caret of the window with the keyboard, the way macOS puts it: under the caret, or above it at the
//! bottom of the screen. The caret is the one Win32 keeps for the window's thread (`GetGUIThreadInfo`), read in that window's own DPI
//! context and turned into device px with the system's own conversion (a program that is not DPI aware reports its caret in its own
//! scaled coordinates). Many programs keep no Win32 caret; some give the caret to the accessibility interface that magnifiers follow
//! (`OBJID_CARET`, MSAA), which is asked next: one call into the program, only when a switch was seen, on a thread of its own and
//! waited for 150 ms at most (`ask_magnifier_caret`). Chromium's, Firefox's, Qt's and Java's windows are not asked: answering it can
//! turn their accessibility on (`asks_magnifier_caret`). A caret that is empty or lies outside its window is not believed. Without one the pointer stands in: the user's
//! eyes are often there too. UI Automation's text pattern was weighed and left out: it needs a COM client of its own, a walk to the
//! focused element and its text range for every switch, and its calls into a program that hangs wait for many seconds.
//!
//! WHAT RUNS. The app looks a few times a second while the setting is on and the user has two layouts or more (two system calls, the
//! same as the right island's); the caret is read only for a switch. Everything here may be called from a worker thread.

use super::layout::{Rect, px};
use super::system::MonitorInfo;

/// How long a window that has just got the keyboard is given before a change of its layout is a switch (see the module docs).
pub const SETTLE_MS: u64 = 400;
/// How long after a window got the keyboard its first change to the layout of the window before it is taken for a late pick-up of that
/// layout, not a switch (see the module docs).
pub const PICKUP_MS: u64 = 2_000;
/// How long the sign stays fully visible, then how long it takes to fade out.
pub const HOLD_MS: u64 = 900;
pub const FADE_MS: u64 = 250;

/// The sign's text size, its padding and its height, logical px; what one capital takes at that size (a guess that errs wide).
pub const TEXT: f32 = 13.0;
pub const PAD_X: f32 = 10.0;
pub const HEIGHT: f32 = 26.0;
const CHAR_W: f32 = 9.0;
/// The gap between the caret (or the pointer's arrow) and the sign, logical px.
pub const GAP: f32 = 6.0;
/// How far the sign stands to the right of and under the pointer's hot spot, logical px: clear of the arrow itself.
const POINTER_DX: f32 = 14.0;
const POINTER_DY: f32 = 20.0;

/// One look at the keyboard: the window that has it, the layout its thread types in, and whether the window in front is a passing one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub window: isize,
    pub layout: isize,
    pub passing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held {
    window: isize,
    layout: isize,
    /// When this window got the keyboard (ms on the caller's clock).
    since: u64,
    /// The layout the window before it had when the keyboard left it, until this window's layout first changes: what a late pick-up
    /// changes it to.
    before: Option<isize>,
}

/// Tells a switch of the input language from a focus change (pure; the rules are the module docs').
#[derive(Clone, Debug, Default)]
pub struct SwitchWatch {
    last: Option<Held>,
    /// How many layouts the user had at the last reading (0 before the first).
    layouts: usize,
}

impl SwitchWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// A reading at `now_ms`, with `layouts` layouts installed (`None`: no window in front for the moment). The layout to show when the
    /// reading is a switch.
    pub fn see(&mut self, now_ms: u64, layouts: usize, reading: Option<Reading>) -> Option<isize> {
        let reading = reading.filter(|r| !r.passing && r.window != 0 && r.layout != 0);
        if layouts != self.layouts {
            // the first reading, or a layout added or removed: only learnt
            self.layouts = layouts;
            self.last = reading.map(|r| Held {
                window: r.window,
                layout: r.layout,
                since: now_ms,
                before: None,
            });
            return None;
        }
        let r = reading?;
        let Some(last) = self.last.as_mut().filter(|l| l.window == r.window) else {
            // another window has the keyboard: its language may differ, and that is not a switch
            let before = self.last.map(|l| l.layout).filter(|l| *l != r.layout);
            self.last = Some(Held {
                window: r.window,
                layout: r.layout,
                since: now_ms,
                before,
            });
            return None;
        };
        if last.layout == r.layout {
            return None;
        }
        let waited = now_ms.saturating_sub(last.since);
        let picked_up = last.before.take() == Some(r.layout) && waited < PICKUP_MS;
        last.layout = r.layout;
        (layouts >= 2 && waited >= SETTLE_MS && !picked_up).then_some(r.layout)
    }
}

/// How opaque the sign is `ms` after it was shown; `None` once it is gone. With animations off it stays fully visible and then goes
/// at once.
pub fn opacity_at(ms: u64, animate: bool) -> Option<f32> {
    if ms < HOLD_MS {
        return Some(1.0);
    }
    if !animate || ms >= HOLD_MS + FADE_MS {
        return None;
    }
    let t = (ms - HOLD_MS) as f32 / FADE_MS as f32;
    // (eased: it leaves slowly and goes quickly)
    Some(1.0 - t * t)
}

/// The sign's size for a language's short name, logical px.
pub fn size(code: &str) -> (f32, f32) {
    let n = code.chars().count().max(2) as f32;
    (n * CHAR_W + 2.0 * PAD_X, HEIGHT)
}

/// What the sign is placed by: the caret (device px, screen coordinates) or the pointer's hot spot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    Caret(Rect),
    Pointer(i32, i32),
}

impl Anchor {
    /// The point whose monitor the sign goes on.
    pub fn point(&self) -> (i32, i32) {
        match *self {
            Anchor::Caret(r) => (r.left, r.top + r.height() / 2),
            Anchor::Pointer(x, y) => (x, y),
        }
    }
}

/// The sign's rectangle (device px) for a sign of `size` logical px, inside the monitor's `work` area at `scale`. At a caret: under it,
/// starting at its left edge; above it when there is no room below. At the pointer: to the right of and under the arrow; to its left
/// or above it near the work area's edges.
pub fn place(anchor: Anchor, size: (f32, f32), scale: f32, work: Rect) -> Rect {
    let w = px(size.0, scale).clamp(1, work.width().max(1));
    let h = px(size.1, scale).clamp(1, work.height().max(1));
    let gap = px(GAP, scale);
    let (left, top) = match anchor {
        Anchor::Caret(c) => {
            let below = c.bottom + gap;
            (
                c.left - px(PAD_X / 2.0, scale),
                if below + h <= work.bottom {
                    below
                } else {
                    c.top - gap - h
                },
            )
        }
        Anchor::Pointer(x, y) => {
            let (right, under) = (x + px(POINTER_DX, scale), y + px(POINTER_DY, scale));
            (
                if right + w <= work.right {
                    right
                } else {
                    x - gap - w
                },
                if under + h <= work.bottom {
                    under
                } else {
                    y - gap - h
                },
            )
        }
    };
    let left = left.clamp(work.left, (work.right - w).max(work.left));
    let top = top.clamp(work.top, (work.bottom - h).max(work.top));
    Rect::from_xywh(left, top, w, h)
}

/// Whether a caret read from a program can be believed: it has a height (a program may keep an empty caret it does not use) and it lies
/// in its window (one left behind where a window used to be is not where the user types).
pub fn caret_believable(caret: Rect, window: Rect) -> bool {
    caret.height() > 0
        && caret.right >= caret.left
        && window.width() > 0
        && window.contains(caret.left, caret.top + caret.height() / 2)
}

/// Whether an extended window style is a passing window's: always on top and a tool window (see the module docs; the caller leaves its
/// own windows out).
pub fn passing_style(ex_style: u32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{WS_EX_TOOLWINDOW, WS_EX_TOPMOST};
    ex_style & WS_EX_TOOLWINDOW.0 != 0 && ex_style & WS_EX_TOPMOST.0 != 0
}

// ---------------------------------------------------------------- the few calls into Windows

use windows::Win32::Foundation::{HWND, POINT, RECT};

fn hwnd_of(h: isize) -> HWND {
    HWND(h as *mut _)
}

fn rect_of(r: RECT) -> Rect {
    Rect::new(r.left, r.top, r.right, r.bottom)
}

fn window_rect(hwnd: HWND) -> Option<Rect> {
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some(rect_of(r))
}

/// One look at the keyboard ([`Reading`]). `None` when no window is in front for the moment.
pub fn read() -> Option<Reading> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetForegroundWindow, GetWindowLongPtrW, GetWindowThreadProcessId,
    };
    let (window, layout) = crate::inputlang::of_foreground()?;
    let passing = unsafe {
        let fg = GetForegroundWindow();
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid as *mut u32));
        // (this process's own panels are always-on-top tool windows too, and the user types in them)
        pid != std::process::id() && passing_style(GetWindowLongPtrW(fg, GWL_EXSTYLE) as u32)
    };
    Some(Reading {
        window,
        layout,
        passing,
    })
}

/// Where the caret of `window` (the window with the keyboard, from [`read`]) is on the screen, device px: the Win32 caret of its
/// thread, else the one it gives magnifiers. `None` when it has neither that can be believed, or the program did not answer within
/// [`ASK_WAIT`]. Waits at most that long: for a worker thread.
pub fn caret(window: isize) -> Option<Rect> {
    let _aware = super::system::aware_thread();
    win32_caret(window).or_else(|| {
        asks_magnifier_caret(window)
            .then(|| ask_magnifier_caret(window))
            .flatten()
    })
}

/// The thread's Win32 caret. Read in the window's own DPI context, so that the caret, its window's client origin and the conversion to
/// device px all speak of the same coordinates whatever the program's DPI awareness is.
fn win32_caret(window: isize) -> Option<Rect> {
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::HiDpi::{
        GetWindowDpiAwarenessContext, LogicalToPhysicalPointForPerMonitorDPI,
        SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GetGUIThreadInfo, GetWindowThreadProcessId,
    };
    let h = hwnd_of(window);
    unsafe {
        let tid = GetWindowThreadProcessId(h, None);
        if tid == 0 {
            return None;
        }
        let theirs = GetWindowDpiAwarenessContext(h);
        let before = SetThreadDpiAwarenessContext(theirs);
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let got = GetGUIThreadInfo(tid, &mut info).is_ok() && !info.hwndCaret.0.is_null();
        let (mut a, mut b) = (
            POINT {
                x: info.rcCaret.left,
                y: info.rcCaret.top,
            },
            POINT {
                x: info.rcCaret.right,
                y: info.rcCaret.bottom,
            },
        );
        let screen = got
            && ClientToScreen(info.hwndCaret, &mut a).as_bool()
            && ClientToScreen(info.hwndCaret, &mut b).as_bool();
        if !before.0.is_null() {
            SetThreadDpiAwarenessContext(before);
        }
        if !screen {
            return None;
        }
        // (the program's coordinates to device px; for a program that is per-monitor aware nothing changes)
        let _ = LogicalToPhysicalPointForPerMonitorDPI(Some(info.hwndCaret), &mut a);
        let _ = LogicalToPhysicalPointForPerMonitorDPI(Some(info.hwndCaret), &mut b);
        let caret = Rect::new(a.x, a.y, b.x.max(a.x + 1), b.y);
        caret_believable(caret, window_rect(info.hwndCaret)?).then_some(caret)
    }
}

/// Whether a window is of a toolkit that a caret request can switch into accessibility mode: Chromium (Chrome, Edge, Electron
/// programs such as VS Code, Teams, Discord: the frame or the web content's window), Firefox and Thunderbird (`MozillaWindowClass`),
/// Qt (`Qt5QWindowIcon`, `Qt6110QWindowIcon`) and Java's AWT and Swing (`SunAwtFrame`).
pub fn wakes_accessibility(class: &str) -> bool {
    class.starts_with("Chrome_WidgetWin_")
        || class == "Chrome_RenderWidgetHostHWND"
        || class.starts_with("Mozilla")
        || (class.starts_with("Qt") && class.contains("QWindow"))
        || class.starts_with("SunAwt")
}

/// Whether the caret magnifiers get is asked of `window` and its program at all.
///
/// NOT THIS PROCESS'S windows: the request would be answered by this process's own toolkit, whose accessibility it would wake.
///
/// NOT CHROMIUM'S (Chrome, Edge and every Electron program). Read in Chromium's source (2026-11): the window answers `WM_GETOBJECT`
/// with `OBJID_CARET` by handing out its caret object and nothing more (`HWNDMessageHandler::OnGetObject`,
/// `LegacyRenderWidgetHostHWND::OnGetObject`; it is the `OBJID_CLIENT` and UI Automation requests that note an accessibility client),
/// but the caret's `accLocation` (`AXPlatformNodeWin::accLocation`) calls `AXPlatform::OnMinimalPropertiesUsed`, which turns on
/// `AXMode::kNativeAPIs` for the whole browser (`BrowserAccessibilityStateImpl::OnMinimalPropertiesUsed`) for the rest of its session.
/// An Electron program hears of that as accessibility support turned on (VS Code then asks "Are you using a screen reader?"), and
/// every Chromium program does the work of accessibility nobody asked for. Chromium keeps its caret for magnifiers only there, so a
/// Chromium window gets the sign at the pointer.
///
/// NOR FIREFOX'S, QT'S OR JAVA'S: an MSAA request can switch them into accessibility mode too, with the same cost. Their windows get the
/// sign at the pointer as well.
fn asks_magnifier_caret(window: isize) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetClassNameW, GetWindowThreadProcessId,
    };
    let h = hwnd_of(window);
    let class_of = |w: HWND| {
        let mut buf = [0u16; 64];
        let n = unsafe { GetClassNameW(w, &mut buf) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid as *mut u32)) };
    pid != 0
        && pid != std::process::id()
        && !wakes_accessibility(&class_of(h))
        && !wakes_accessibility(&class_of(unsafe { GetAncestor(h, GA_ROOT) }))
}

/// How long a worker waits for the program to say where its caret is (a request into a program whose window does not answer would
/// otherwise wait for as long as it hangs).
pub const ASK_WAIT: std::time::Duration = std::time::Duration::from_millis(150);

/// A request to the caret thread: the window, and where its answer goes.
type Ask = (isize, std::sync::mpsc::SyncSender<Option<Rect>>);

/// The caret thread's requests; `None` when the thread could not be started.
static ASKS: std::sync::OnceLock<Option<std::sync::Mutex<std::sync::mpsc::Sender<Ask>>>> =
    std::sync::OnceLock::new();
/// A request is with the caret thread and has not been answered yet.
static ASKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// [`magnifier_caret`] on the caret thread, waited for at most [`ASK_WAIT`].
///
/// WHY A THREAD OF ITS OWN (`rf-caret`). The request goes into the other program and is answered by ITS user-interface thread: a program
/// that hangs (VS Code, a browser at work) keeps the asking thread for as long as it hangs. And the request needs COM: initialised on
/// one of the app's pool threads it would stay there in the multithreaded apartment, and a later job on that thread that needs the
/// single-threaded one (the shell's calls) would be refused. So one long-lived thread initialises COM once and asks; the worker waits
/// for its answer a short while and then takes the pointer. One request at a time: while one hangs nothing more is asked (no queue of
/// requests to a program that does not answer), and the pointer stands in until it has come back.
fn ask_magnifier_caret(window: isize) -> Option<Rect> {
    use std::sync::atomic::Ordering;
    let asks = ASKS
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<Ask>();
            let started = std::thread::Builder::new()
                .name("rf-caret".into())
                .spawn(move || {
                    let _aware = super::system::aware_thread();
                    unsafe {
                        let _ = windows::Win32::System::Com::CoInitializeEx(
                            None,
                            windows::Win32::System::Com::COINIT_MULTITHREADED,
                        );
                    }
                    while let Ok((window, answer)) = rx.recv() {
                        let caret = magnifier_caret(window);
                        ASKING.store(false, Ordering::Release);
                        let _ = answer.try_send(caret);
                    }
                });
            started
                .map_err(|e| log::warn!("dock: the caret thread did not start: {e}"))
                .ok()
                .map(|_| std::sync::Mutex::new(tx))
        })
        .as_ref()?;
    if ASKING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return None;
    }
    let (answer, answered) = std::sync::mpsc::sync_channel(1);
    if asks
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .send((window, answer))
        .is_err()
    {
        ASKING.store(false, Ordering::Release);
        return None;
    }
    answered.recv_timeout(ASK_WAIT).ok().flatten()
}

/// The caret a program gives magnifiers and screen readers (`OBJID_CARET`), in screen coordinates. One request into the program: only
/// on the caret thread ([`ask_magnifier_caret`]), which has COM.
fn magnifier_caret(window: isize) -> Option<Rect> {
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{AccessibleObjectFromWindow, IAccessible};
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, OBJID_CARET};
    use windows::core::Interface;
    let h = hwnd_of(window);
    unsafe {
        let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
        AccessibleObjectFromWindow(h, OBJID_CARET.0 as u32, &IAccessible::IID, &mut raw).ok()?;
        if raw.is_null() {
            return None;
        }
        let acc = IAccessible::from_raw(raw);
        let (mut x, mut y, mut w, mut hh) = (0i32, 0i32, 0i32, 0i32);
        acc.accLocation(&mut x, &mut y, &mut w, &mut hh, &VARIANT::from(0i32))
            .ok()?;
        let caret = Rect::from_xywh(x, y, w.max(1), hh);
        // (in the top-level window: the caret's own window may be a child the size of the text field)
        caret_believable(caret, window_rect(GetAncestor(h, GA_ROOT))?).then_some(caret)
    }
}

/// The monitor a point is on (the nearest one for a point between monitors), device px.
pub fn monitor_at(x: i32, y: i32) -> Option<MonitorInfo> {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    let _aware = super::system::aware_thread();
    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if hmon.is_invalid() {
            return None;
        }
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }
        let (mut dx, mut dy) = (0u32, 0u32);
        let dpi = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 {
            dx
        } else {
            96
        };
        Some(MonitorInfo {
            handle: hmon.0 as isize,
            rect: rect_of(mi.rcMonitor),
            work: rect_of(mi.rcWork),
            dpi,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENG: isize = 0x0409_0409;
    const RUS: isize = 0x0419_0419;
    const UKR: isize = 0x0422_0422;

    fn at(window: isize, layout: isize) -> Option<Reading> {
        Some(Reading {
            window,
            layout,
            passing: false,
        })
    }

    #[test]
    fn the_first_reading_only_learns_so_nothing_flashes_at_the_start() {
        let mut w = SwitchWatch::new();
        assert_eq!(w.see(0, 2, at(1, RUS)), None);
        assert_eq!(w.see(5_000, 2, at(1, RUS)), None, "nothing changed");
        assert_eq!(
            w.see(5_100, 2, at(1, ENG)),
            Some(ENG),
            "the first real switch shows"
        );
    }

    #[test]
    fn a_switch_in_the_same_window_shows_the_new_layout() {
        let mut w = SwitchWatch::new();
        w.see(0, 3, at(7, ENG));
        assert_eq!(w.see(1_000, 3, at(7, RUS)), Some(RUS));
        assert_eq!(
            w.see(1_100, 3, at(7, RUS)),
            None,
            "shown once, not at every reading"
        );
        assert_eq!(
            w.see(1_200, 3, at(7, UKR)),
            Some(UKR),
            "the next switch at once"
        );
    }

    #[test]
    fn the_keyboard_going_to_a_window_in_another_language_is_not_a_switch() {
        let mut w = SwitchWatch::new();
        w.see(0, 2, at(1, ENG));
        assert_eq!(w.see(1_000, 2, at(2, RUS)), None, "a focus change");
        assert_eq!(w.see(1_100, 2, at(1, ENG)), None, "and back");
    }

    #[test]
    fn a_new_window_taking_up_the_layout_a_moment_late_is_still_the_focus_change() {
        let mut w = SwitchWatch::new();
        w.see(0, 2, at(1, RUS));
        // the keyboard goes to window 2, whose thread takes up RUS only when its activation reaches it
        assert_eq!(w.see(1_000, 2, at(2, ENG)), None);
        assert_eq!(w.see(1_000 + SETTLE_MS - 1, 2, at(2, RUS)), None);
        // after the settling time a change is the user's
        assert_eq!(w.see(1_000 + SETTLE_MS + 500, 2, at(2, ENG)), Some(ENG));
    }

    #[test]
    fn a_pick_up_after_600_ms_shows_nothing() {
        let mut w = SwitchWatch::new();
        w.see(0, 2, at(1, RUS));
        // a busy program gets the keyboard and takes up RUS only 600 ms later
        assert_eq!(w.see(1_000, 2, at(2, ENG)), None);
        assert_eq!(
            w.see(1_600, 2, at(2, RUS)),
            None,
            "the layout of the window before: a late pick-up"
        );
        // the next change is the user's, however soon
        assert_eq!(w.see(1_700, 2, at(2, ENG)), Some(ENG));
    }

    #[test]
    fn only_the_first_change_to_the_layout_before_counts_as_a_pick_up_and_only_for_a_while() {
        let mut w = SwitchWatch::new();
        w.see(0, 3, at(1, RUS));
        w.see(1_000, 3, at(2, ENG));
        assert_eq!(
            w.see(1_600, 3, at(2, UKR)),
            Some(UKR),
            "another layout than the window before had: a switch"
        );
        assert_eq!(
            w.see(1_800, 3, at(2, RUS)),
            Some(RUS),
            "the pick-up is only ever the first change"
        );
        // a window whose layout first changes after the pick-up time: a switch, to any layout
        w.see(5_000, 3, at(3, ENG));
        assert_eq!(w.see(5_000 + PICKUP_MS, 3, at(3, RUS)), Some(RUS));
    }

    #[test]
    fn a_passing_window_or_none_in_front_does_not_break_the_comparison() {
        let mut w = SwitchWatch::new();
        w.see(0, 2, at(1, ENG));
        // Windows' language flyout in front for a moment, then nothing in front, then the window the user types in again
        assert_eq!(
            w.see(
                1_000,
                2,
                Some(Reading {
                    window: 9,
                    layout: RUS,
                    passing: true
                })
            ),
            None
        );
        assert_eq!(w.see(1_100, 2, None), None);
        assert_eq!(w.see(1_200, 2, at(1, RUS)), Some(RUS));
    }

    #[test]
    fn a_layout_added_or_removed_is_learnt_and_one_layout_shows_nothing() {
        let mut w = SwitchWatch::new();
        w.see(0, 1, at(1, ENG));
        assert_eq!(
            w.see(1_000, 2, at(1, RUS)),
            None,
            "the second layout was just added"
        );
        assert_eq!(w.see(2_000, 2, at(1, ENG)), Some(ENG));
        assert_eq!(w.see(3_000, 1, at(1, RUS)), None, "a layout was removed");
        assert_eq!(
            w.see(4_000, 1, at(1, ENG)),
            None,
            "with one layout there is nothing to tell"
        );
    }

    #[test]
    fn the_sign_holds_then_fades_and_goes_at_once_without_animations() {
        assert_eq!(opacity_at(0, true), Some(1.0));
        assert_eq!(opacity_at(HOLD_MS - 1, true), Some(1.0));
        let mid = opacity_at(HOLD_MS + FADE_MS / 2, true).unwrap();
        assert!(mid > 0.0 && mid < 1.0, "{mid}");
        assert!(
            opacity_at(HOLD_MS + FADE_MS - 10, true).unwrap() < mid,
            "it keeps fading"
        );
        assert_eq!(opacity_at(HOLD_MS + FADE_MS, true), None);
        assert_eq!(opacity_at(HOLD_MS - 1, false), Some(1.0));
        assert_eq!(opacity_at(HOLD_MS, false), None);
    }

    #[test]
    fn the_sign_is_as_wide_as_its_name_and_never_narrower_than_two_letters() {
        assert_eq!(size("ENG"), size("RUS"));
        assert!(size("ENG").0 > size("EN").0);
        assert_eq!(size("E"), size("EN"));
        assert_eq!(size("ENG").1, HEIGHT);
    }

    /// A 1920x1080 monitor at 150 % with a 72 px taskbar.
    fn work() -> Rect {
        Rect::new(0, 0, 1920, 1008)
    }

    #[test]
    fn at_a_caret_the_sign_stands_under_it_or_above_it_near_the_bottom() {
        let caret = Rect::from_xywh(400, 300, 2, 30);
        let r = place(Anchor::Caret(caret), (47.0, HEIGHT), 1.5, work());
        assert_eq!((r.width(), r.height()), (71, 39));
        assert_eq!(r.top, 330 + 9, "under the caret with the gap");
        assert_eq!(
            r.left,
            400 - 8,
            "from the caret's left edge, less half the padding: the letters start at the caret"
        );
        let low = Rect::from_xywh(400, 980, 2, 24);
        let r = place(Anchor::Caret(low), (47.0, HEIGHT), 1.5, work());
        assert_eq!(
            r.bottom,
            980 - 9,
            "above the caret when there is no room below"
        );
    }

    #[test]
    fn the_sign_stays_inside_the_work_area() {
        let r = place(
            Anchor::Caret(Rect::from_xywh(1915, 10, 2, 20)),
            (47.0, HEIGHT),
            1.0,
            work(),
        );
        assert_eq!(r.right, 1920);
        let r = place(
            Anchor::Caret(Rect::from_xywh(-50, 10, 2, 20)),
            (47.0, HEIGHT),
            1.0,
            work(),
        );
        assert_eq!(r.left, 0);
        let r = place(
            Anchor::Pointer(5, 5),
            (47.0, HEIGHT),
            1.0,
            Rect::new(0, 0, 30, 20),
        );
        assert!(
            Rect::new(0, 0, 30, 20).covers(&r),
            "a work area smaller than the sign: the sign is cut to it"
        );
    }

    #[test]
    fn at_the_pointer_the_sign_keeps_clear_of_the_arrow() {
        let r = place(Anchor::Pointer(800, 500), (47.0, HEIGHT), 1.0, work());
        assert_eq!((r.left, r.top), (814, 520));
        let r = place(Anchor::Pointer(1910, 1000), (47.0, HEIGHT), 1.0, work());
        assert_eq!(
            r.right,
            1910 - 6,
            "to the left of the pointer at the right edge"
        );
        assert_eq!(r.bottom, 1000 - 6, "above it at the bottom");
    }

    #[test]
    fn an_empty_caret_or_one_outside_its_window_is_not_believed() {
        let win = Rect::new(100, 100, 900, 700);
        assert!(caret_believable(Rect::from_xywh(300, 300, 1, 18), win));
        assert!(
            caret_believable(Rect::from_xywh(300, 300, 0, 18), win),
            "a caret may be zero wide"
        );
        assert!(
            !caret_believable(Rect::from_xywh(300, 300, 1, 0), win),
            "no height"
        );
        assert!(
            !caret_believable(Rect::from_xywh(0, 0, 1, 18), win),
            "outside its window"
        );
        assert!(
            !caret_believable(Rect::from_xywh(300, 300, 1, 18), Rect::new(0, 0, 0, 0)),
            "a window with no size"
        );
    }

    #[test]
    fn toolkits_that_wake_accessibility_are_known_by_their_class() {
        assert!(
            wakes_accessibility("Chrome_WidgetWin_1"),
            "Chrome, Edge, an Electron program's frame"
        );
        assert!(wakes_accessibility("Chrome_WidgetWin_0"));
        assert!(
            wakes_accessibility("Chrome_RenderWidgetHostHWND"),
            "the web content's own window"
        );
        assert!(
            wakes_accessibility("MozillaWindowClass"),
            "Firefox, Thunderbird"
        );
        assert!(wakes_accessibility("Qt5QWindowIcon"));
        assert!(wakes_accessibility("Qt6110QWindowIcon"));
        assert!(wakes_accessibility("SunAwtFrame"), "a Java program");
        assert!(!wakes_accessibility("Notepad"));
        assert!(!wakes_accessibility("Chrome_Something"));
        assert!(!wakes_accessibility("QtSomething"));
        assert!(!wakes_accessibility(""));
    }

    #[test]
    fn only_an_always_on_top_tool_window_is_passing() {
        use windows::Win32::UI::WindowsAndMessaging::{
            WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        };
        assert!(passing_style(WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0));
        assert!(passing_style(
            WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0 | WS_EX_NOACTIVATE.0
        ));
        assert!(
            !passing_style(WS_EX_TOOLWINDOW.0),
            "a tool window that is not on top: a program's palette the user types in"
        );
        assert!(
            !passing_style(WS_EX_TOPMOST.0 | WS_EX_APPWINDOW.0),
            "an always-on-top program window"
        );
        assert!(!passing_style(0));
    }

    /// On the PC the tests run on: reading the keyboard and asking for the caret of whatever window is in front does not fail.
    #[test]
    fn reading_the_keyboard_and_the_caret_does_not_fail() {
        if let Some(r) = read() {
            assert_ne!(r.window, 0);
            let _ = caret(r.window);
        }
        assert!(monitor_at(0, 0).is_some_and(|m| m.work.width() > 0 && m.dpi >= 96));
    }
}

#[cfg(test)]
mod manual {
    /// The keyboard's window in front, its layout and where its caret is, as the sign would be placed (nothing is shown). Run it, then
    /// click into a text field within three seconds.
    #[test]
    #[ignore]
    fn manual_read_the_caret_of_the_window_in_front() {
        std::thread::sleep(std::time::Duration::from_secs(3));
        let r = super::read();
        let caret = r.and_then(|r| super::caret(r.window));
        println!(
            "reading {r:x?}, code {:?}, caret {caret:?}",
            r.map(|r| crate::inputlang::code(r.layout))
        );
        assert!(r.is_some());
    }
}
