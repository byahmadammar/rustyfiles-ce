//! The room between the Dock's islands as a right-click target: a right click there opens the Dock's own menu instead of the menu of
//! whatever lies behind the Dock (setting "Adalar arasındaki boşlukta Dock menüsü", off by default).
//!
//! WHY: each island is a window of its own, so the room between two islands belongs to what is behind the Dock. On the bare desktop
//! a right click there opened the desktop's menu, a few pixels from the glass where the same click opens the Dock's.
//!
//! WHAT A GAP IS: a topmost pop-up over the room between two neighbouring islands, of the corners' kind (`corners.rs`): layered with
//! alpha 1 (all but invisible, and still the mouse's), never activated by a click, with no taskbar button and not in Alt+Tab. Across
//! the Dock it is only as high as what BOTH neighbours cover, so it never reaches over a window above a lower island. It stands
//! BEHIND the islands in the z order, as the backdrop strip does (`band_backdrop.rs`): the middle island's glass and icons widen into
//! this room under the pointer and must stay in front of it.
//!
//! THE STRIP UNDER THE DOCK: the glass ends a few pixels short of the edge the Dock stands at (`layout::MARGIN_BOTTOM`), and a pointer
//! pushed to the screen's edge without aiming lands in that room, which is nobody's either. One more window of the same kind covers
//! it, from the first island's glass to the last one's ([`under`]). The screen's corners beyond the islands stay the corners'.
//!
//! A DRAG GOES THROUGH. A file dragged over a gap must still land on what is behind it, the desktop for one: a drag looks for its
//! target with the window under the pointer, and a gap is no drop target. So while a mouse button is held that did NOT go down on a
//! gap, the gaps let the pointer through (`WS_EX_TRANSPARENT`, which a layered window passes on to every process's windows), and take
//! it again when the button is up ([`follow_buttons`], [`hold_next`]). A button that goes down on a gap keeps the gaps as they are
//! until it is up, so that the right click's release arrives here. The buttons are LOOKED AT, a few times a second: the program that
//! drags has the mouse to itself, so no window of ours hears of a drag, and a mouse hook was not wanted.
//!
//! WHAT IT COSTS: a window takes every button, not the right one alone. While the setting is on, a left click and the wheel in a gap
//! or in the strip do not reach what is behind it. That is why it is a setting.
//!
//! WHERE IT RUNS: [`sync`] and [`clear`] on the UI thread, from its message loop, which serves these windows too.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, Once};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXCLUDED_FROM_PEEK, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE, GetWindowLongPtrW, HWND_TOPMOST,
    IDC_ARROW, IsWindowVisible, LWA_ALPHA, LoadCursorW, RegisterClassExW, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_LBUTTONDOWN,
    WM_MBUTTONDOWN, WM_MOUSEACTIVATE, WM_NCDESTROY, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::island;
use super::layout::{DockEdge, Rect, edge_axes};
use super::panel::{any_button_down, cursor};

/// Not 0: a layered window with alpha 0 lets the mouse through.
const ALPHA: u8 = 1;

/// `MA_NOACTIVATE`: the click is delivered and the window in front keeps the keyboard.
const MA_NOACTIVATE: isize = 3;

const CLASS: PCWSTR = w!("rustyfiles.DockGap");

/// The room between neighbouring islands of one dock, device px, screen coordinates. `glass`: each island's glass as it is drawn now,
/// in any order. Along the edge a gap is the room between two neighbours; across it, only what both of them cover (the lower island's
/// height), so that a gap beside a tall middle island does not reach over a window that stands above the low side island. Islands
/// that touch or overlap have no gap. Pure.
pub fn between(glass: &[Rect], edge: DockEdge) -> Vec<Rect> {
    let mut along: Vec<Rect> = glass.iter().map(|g| edge_axes(*g, edge)).collect();
    along.sort_by_key(|r| r.left);
    along
        .windows(2)
        .map(|pair| {
            Rect::new(
                pair[0].right,
                pair[0].top.max(pair[1].top),
                pair[1].left,
                pair[0].bottom.min(pair[1].bottom),
            )
        })
        .filter(|r| r.width() > 0 && r.height() > 0)
        .map(|r| edge_axes(r, edge))
        .collect()
}

/// The room between the islands and the edge the dock stands at, as one strip, device px, screen coordinates. Along the edge it runs
/// from the first island's glass to the last one's; across it, from where the glass ends to the edge of `area`, the area the islands
/// were placed in: the monitor while the dock has the screen's edge, the work area while Windows' taskbar is there, which the strip
/// then stops at. None when the glass reaches that edge or there is no island. Pure.
pub fn under(glass: &[Rect], area: Rect, edge: DockEdge) -> Option<Rect> {
    let along: Vec<Rect> = glass.iter().map(|g| edge_axes(*g, edge)).collect();
    let (first, last) = (
        along.iter().map(|r| r.left).min()?,
        along.iter().map(|r| r.right).max()?,
    );
    // (from the glass that ends furthest from the edge: the strip stands behind the islands, so it may lie under one that ends nearer)
    let top = along.iter().map(|r| r.bottom).min()?;
    let strip = Rect::new(first, top, last, edge_axes(area, edge).bottom);
    (strip.width() > 0 && strip.height() > 0).then(|| edge_axes(strip, edge))
}

/// One gap that is wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    /// The dock's (its monitor's) id.
    pub mon: u32,
    /// Which gap of that dock, counted along the edge from 0; the strip under the dock comes after them.
    pub slot: usize,
    pub rect: Rect,
    /// The dock's island window that is furthest back: the gap's window stands right behind it (0: there is none).
    pub behind: isize,
}

/// One gap window that exists.
#[derive(Clone, Copy)]
struct Win {
    hwnd: isize,
    gap: Gap,
}

/// A window leaves the list when it goes (`WM_NCDESTROY`), whoever destroyed it.
static WINDOWS: Mutex<Vec<Win>> = Mutex::new(Vec::new());

type Handler = Box<dyn Fn(u32, i32, i32) + Send>;

static ON_RIGHT_CLICK: Mutex<Option<Handler>> = Mutex::new(None);

// (never held across a call into Windows: creating and destroying come back into the procedure)
fn list() -> MutexGuard<'static, Vec<Win>> {
    WINDOWS.lock().unwrap_or_else(|p| p.into_inner())
}

fn hwnd_of(h: isize) -> HWND {
    HWND(h as *mut _)
}

/// What a right click does: given the dock's id and the click (device px, screen coordinates). Replaces an earlier handler. It is
/// called from the window procedure, so it must only pass the news on.
pub fn on_right_click(handler: impl Fn(u32, i32, i32) + Send + 'static) {
    *ON_RIGHT_CLICK.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(handler));
}

/// Nobody listens any more.
pub fn clear_right_click() {
    *ON_RIGHT_CLICK.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

/// The gap windows become exactly `want`. A window whose gap only moved is moved, not made again (a tall side island's glass
/// changes height frame by frame while the dock goes thin), and one that stays is not touched, unless an island made after it has
/// come to stand behind it.
pub fn sync(want: &[Gap]) {
    let have: Vec<Win> = list().clone();
    for w in have.iter().filter(|w| {
        !want
            .iter()
            .any(|g| (g.mon, g.slot) == (w.gap.mon, w.gap.slot))
    }) {
        // SAFETY: a window of ours, on the thread that made it (the procedure takes it off the list)
        let _ = unsafe { DestroyWindow(hwnd_of(w.hwnd)) };
    }
    for &gap in want {
        match have
            .iter()
            .find(|w| (w.gap.mon, w.gap.slot) == (gap.mon, gap.slot))
        {
            Some(w) => {
                let moved = w.gap.rect != gap.rect;
                let in_front = gap.behind != 0 && island::is_above(w.hwnd, gap.behind);
                if moved || in_front {
                    place(w.hwnd, gap, moved, in_front);
                }
                if let Some(kept) = list().iter_mut().find(|k| k.hwnd == w.hwnd) {
                    kept.gap = gap;
                }
            }
            None => {
                if let Some(hwnd) = create(gap) {
                    list().push(Win { hwnd, gap });
                    log::info!(
                        "dock gaps: a window for gap {} of dock {}",
                        gap.slot,
                        gap.mon
                    );
                }
            }
        }
    }
}

/// What the gaps do about a mouse button that is held (A DRAG GOES THROUGH, in the module's text).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// No button is down: the gaps take the pointer.
    Free,
    /// A button is down, first seen with the pointer in a gap: one more look, by which a press on the gap itself has told of itself.
    Wait,
    /// The button went down on a gap: the gaps keep the pointer until it is up, so that the release arrives here too.
    Ours,
    /// The button went down somewhere else (a drag that may come this way): the gaps let the pointer through.
    Through,
}

/// The next state for what a look finds: `down`, a mouse button is held; `pressed_here`, a gap was told of a press since the
/// buttons were last all up; `over_gap`, the pointer is in a gap. WHY THE WAIT: a look can come between a press on a gap and the
/// message that tells the gap of it, and letting the pointer through then would hand the release, and with it the right click, to
/// the desktop. A press with the pointer away from the gaps is nobody's here, and needs no wait. Pure.
pub fn hold_next(was: Hold, down: bool, pressed_here: bool, over_gap: bool) -> Hold {
    match was {
        _ if !down => Hold::Free,
        Hold::Through => Hold::Through,
        _ if pressed_here => Hold::Ours,
        Hold::Ours => Hold::Ours,
        Hold::Free if over_gap => Hold::Wait,
        Hold::Free | Hold::Wait => Hold::Through,
    }
}

static HOLD: Mutex<Hold> = Mutex::new(Hold::Free);

/// A gap was told that a button went down on it; taken back by [`follow_buttons`] when no button is down.
static PRESSED_HERE: AtomicBool = AtomicBool::new(false);

/// Looks at the mouse buttons and lets the pointer through the gap windows, or not ([`hold_next`]). On the UI thread, a few times a
/// second while the setting is on; a look with no button down and nothing to undo asks Windows for the three buttons and no more.
pub fn follow_buttons() {
    let down = any_button_down();
    if !down {
        PRESSED_HERE.store(false, Ordering::Relaxed);
    }
    let was = *HOLD.lock().unwrap_or_else(|p| p.into_inner());
    if !down && was == Hold::Free {
        return;
    }
    let over_gap = was == Hold::Free
        && cursor().is_some_and(|(x, y)| list().iter().any(|w| w.gap.rect.contains(x, y)));
    let now = hold_next(was, down, PRESSED_HERE.load(Ordering::Relaxed), over_gap);
    *HOLD.lock().unwrap_or_else(|p| p.into_inner()) = now;
    if (now == Hold::Through) != (was == Hold::Through) {
        let have: Vec<Win> = list().clone();
        for w in have {
            set_through(w.hwnd, now == Hold::Through);
        }
    }
}

/// Whether the window lets the pointer through to what is behind it, in any process.
fn set_through(hwnd: isize, through: bool) {
    let bit = WS_EX_TRANSPARENT.0 as isize;
    // SAFETY: a window of ours, on the thread that made it
    unsafe {
        let ex = GetWindowLongPtrW(hwnd_of(hwnd), GWL_EXSTYLE);
        let want = if through { ex | bit } else { ex & !bit };
        if want != ex {
            SetWindowLongPtrW(hwnd_of(hwnd), GWL_EXSTYLE, want);
        }
    }
}

/// All gap windows go.
pub fn clear() {
    sync(&[]);
}

/// Moves the window to the gap's rectangle (`moved`) and puts it right behind the dock's lowest island (`lower`).
fn place(hwnd: isize, gap: Gap, moved: bool, lower: bool) {
    let mut flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER;
    if !moved {
        flags |= SWP_NOMOVE | SWP_NOSIZE;
    }
    if !lower {
        flags |= SWP_NOZORDER;
    }
    let after = if gap.behind != 0 && crate::window::exists(gap.behind) {
        hwnd_of(gap.behind)
    } else {
        HWND_TOPMOST
    };
    let r = gap.rect;
    // SAFETY: a window of ours, on the thread that made it
    let _ = unsafe {
        SetWindowPos(
            hwnd_of(hwnd),
            Some(after),
            r.left,
            r.top,
            r.width(),
            r.height(),
            flags,
        )
    };
}

fn create(gap: Gap) -> Option<isize> {
    static CLASS_ONCE: Once = Once::new();
    let r = gap.rect;
    // SAFETY: standard window-class registration and window creation, on the UI thread, which runs a message loop
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        CLASS_ONCE.call_once(|| {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(gap_proc),
                hInstance: hinst.into(),
                lpszClassName: CLASS,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                ..Default::default()
            };
            RegisterClassExW(&wc);
        });
        let ex = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let h = match CreateWindowExW(
            ex,
            CLASS,
            w!(""),
            WS_POPUP,
            r.left,
            r.top,
            r.width(),
            r.height(),
            None,
            None,
            Some(hinst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                log::warn!("dock gaps: a window could not be made: {e}");
                return None;
            }
        };
        let _ = SetLayeredWindowAttributes(h, COLORREF(0), ALPHA, LWA_ALPHA);
        let on: u32 = 1;
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_EXCLUDED_FROM_PEEK,
            &on as *const u32 as *const _,
            size_of::<u32>() as u32,
        );
        // (shown by a call of its own, as the corners are; then behind the islands, which a new topmost window stands in front of)
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        if !IsWindowVisible(h).as_bool() {
            log::warn!("dock gaps: a window was not shown");
        }
        place(h.0 as isize, gap, false, true);
        // (made while a drag is under way: it lets the pointer through as the others do)
        if *HOLD.lock().unwrap_or_else(|p| p.into_inner()) == Hold::Through {
            set_through(h.0 as isize, true);
        }
        Some(h.0 as isize)
    }
}

/// Where a mouse message's `lParam` says the pointer is, in screen coordinates: the two signed 16-bit halves are the window's own
/// coordinates, and `rect` is the window's. Pure.
fn screen_point(lparam: isize, rect: Rect) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    (rect.left + x, rect.top + y)
}

unsafe extern "system" fn gap_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let key = hwnd.0 as isize;
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE),
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
            PRESSED_HERE.store(true, Ordering::Relaxed)
        }
        WM_RBUTTONUP => {
            let gap = list().iter().find(|w| w.hwnd == key).map(|w| w.gap);
            if let Some(gap) = gap
                && let Some(handler) = ON_RIGHT_CLICK
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
            {
                let (x, y) = screen_point(lp.0, gap.rect);
                handler(gap.mon, x, y);
            }
            return LRESULT(0);
        }
        WM_NCDESTROY => list().retain(|w| w.hwnd != key),
        _ => {}
    }
    // SAFETY: the default procedure, with the message as it arrived
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

#[cfg(test)]
mod tests {
    use super::super::layout::{
        MARGIN_BOTTOM, MIDDLE_HEIGHT, SIDE_HEIGHT, Widths, islands_with, px,
    };
    use super::*;

    const FULL_HD: Rect = Rect::new(0, 0, 1920, 1080);

    #[test]
    fn a_gap_lies_between_two_neighbours_and_is_as_high_as_the_lower_one() {
        let left = Rect::new(12, 1028, 342, 1076);
        let middle = Rect::new(660, 1004, 1260, 1076);
        let right = Rect::new(1628, 1028, 1908, 1076);
        let gaps = between(&[left, middle, right], DockEdge::Bottom);
        assert_eq!(
            gaps,
            [
                Rect::new(342, 1028, 660, 1076),
                Rect::new(1260, 1028, 1628, 1076)
            ]
        );
        // the order the islands are given in does not matter
        assert_eq!(between(&[right, left, middle], DockEdge::Bottom), gaps);
    }

    #[test]
    fn a_tall_side_island_that_is_lowered_makes_its_gap_as_low() {
        // side islands as tall as the dock, while the dock is thin: their glass is drawn 24 px lower
        let left = Rect::new(12, 1028, 342, 1076);
        let middle = Rect::new(660, 1004, 1260, 1076);
        assert_eq!(
            between(&[left, middle], DockEdge::Bottom),
            [Rect::new(342, 1028, 660, 1076)]
        );
        let full = Rect::new(12, 1004, 342, 1076);
        assert_eq!(
            between(&[full, middle], DockEdge::Bottom),
            [Rect::new(342, 1004, 660, 1076)]
        );
    }

    #[test]
    fn islands_that_touch_or_stand_alone_have_no_gap() {
        let a = Rect::new(0, 1000, 500, 1076);
        assert!(between(&[], DockEdge::Bottom).is_empty());
        assert!(between(&[a], DockEdge::Bottom).is_empty());
        assert!(
            between(&[a, Rect::new(500, 1000, 900, 1076)], DockEdge::Bottom).is_empty(),
            "touching"
        );
        assert!(
            between(&[a, Rect::new(480, 1000, 900, 1076)], DockEdge::Bottom).is_empty(),
            "overlapping"
        );
        assert!(
            between(&[a, Rect::new(600, 900, 900, 1000)], DockEdge::Bottom).is_empty(),
            "nothing both cover"
        );
    }

    #[test]
    fn on_the_right_edge_the_gaps_lie_between_the_islands_from_top_to_bottom() {
        let top = Rect::new(1868, 12, 1916, 300);
        let middle = Rect::new(1844, 400, 1916, 700);
        let bottom = Rect::new(1868, 800, 1916, 1068);
        assert_eq!(
            between(&[top, middle, bottom], DockEdge::Right),
            [
                Rect::new(1868, 300, 1916, 400),
                Rect::new(1868, 700, 1916, 800)
            ]
        );
    }

    #[test]
    fn the_gaps_of_a_real_layout_touch_the_islands_and_cover_none_of_them() {
        let widths = Widths {
            left: 330.0,
            middle: 600.0,
            right: 280.0,
        };
        for unit in [0.85, 1.0, 1.25, 1.5, 2.0] {
            for side in [SIDE_HEIGHT, MIDDLE_HEIGHT] {
                let i = islands_with(FULL_HD, unit, widths, side);
                let gaps = between(&[i.left, i.middle, i.right], DockEdge::Bottom);
                assert_eq!(gaps.len(), 2, "{unit} {side}");
                assert_eq!(
                    (gaps[0].left, gaps[0].right),
                    (i.left.right, i.middle.left),
                    "{unit} {side}"
                );
                assert_eq!(
                    (gaps[1].left, gaps[1].right),
                    (i.middle.right, i.right.left),
                    "{unit} {side}"
                );
                for g in &gaps {
                    assert_eq!(
                        (g.top, g.bottom),
                        (
                            i.left.top.max(i.middle.top),
                            i.left.bottom.min(i.middle.bottom)
                        ),
                        "{unit} {side}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_strip_under_the_dock_runs_from_the_first_glass_to_the_last_and_down_to_the_edge() {
        let left = Rect::new(12, 1028, 342, 1076);
        let middle = Rect::new(660, 1004, 1260, 1076);
        let right = Rect::new(1628, 1028, 1908, 1076);
        assert_eq!(
            under(&[left, middle, right], FULL_HD, DockEdge::Bottom),
            Some(Rect::new(12, 1076, 1908, 1080))
        );
        assert_eq!(
            under(&[right, left, middle], FULL_HD, DockEdge::Bottom),
            Some(Rect::new(12, 1076, 1908, 1080)),
            "in any order"
        );
        // one island alone has its strip too
        assert_eq!(
            under(&[middle], FULL_HD, DockEdge::Bottom),
            Some(Rect::new(660, 1076, 1260, 1080))
        );
        // on the right edge the strip stands between the glass and the screen's right edge
        let (top, mid, bottom) = (
            Rect::new(1868, 12, 1916, 300),
            Rect::new(1844, 400, 1916, 700),
            Rect::new(1868, 800, 1916, 1068),
        );
        assert_eq!(
            under(&[top, mid, bottom], FULL_HD, DockEdge::Right),
            Some(Rect::new(1916, 12, 1920, 1068))
        );
    }

    #[test]
    fn the_strip_stops_at_the_taskbar_and_is_not_there_without_room() {
        // Windows' taskbar is there: the islands were placed in the work area and float above it
        let work = Rect::new(0, 0, 1920, 1032);
        let (left, middle) = (
            Rect::new(12, 980, 342, 1028),
            Rect::new(660, 956, 1260, 1028),
        );
        assert_eq!(
            under(&[left, middle], work, DockEdge::Bottom),
            Some(Rect::new(12, 1028, 1260, 1032))
        );
        assert_eq!(under(&[], FULL_HD, DockEdge::Bottom), None);
        assert_eq!(
            under(&[Rect::new(12, 1032, 342, 1080)], FULL_HD, DockEdge::Bottom),
            None,
            "the glass reaches the edge"
        );
        assert_eq!(
            under(&[Rect::new(12, 1040, 342, 1088)], FULL_HD, DockEdge::Bottom),
            None,
            "the glass is past the edge"
        );
    }

    #[test]
    fn the_strip_of_a_real_layout_closes_the_room_under_the_islands_and_the_gaps() {
        let widths = Widths {
            left: 330.0,
            middle: 600.0,
            right: 280.0,
        };
        for unit in [0.85, 1.0, 1.25, 1.5, 2.0] {
            for side in [SIDE_HEIGHT, MIDDLE_HEIGHT] {
                let i = islands_with(FULL_HD, unit, widths, side);
                let glass = [i.left, i.middle, i.right];
                let strip = under(&glass, FULL_HD, DockEdge::Bottom).expect("a strip");
                assert_eq!(
                    strip,
                    Rect::new(i.left.left, i.middle.bottom, i.right.right, FULL_HD.bottom),
                    "{unit} {side}"
                );
                assert_eq!(strip.height(), px(MARGIN_BOTTOM, unit), "{unit} {side}");
                for g in between(&glass, DockEdge::Bottom) {
                    assert_eq!(
                        g.bottom, strip.top,
                        "nothing is left open between a gap and the strip: {unit} {side}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_button_held_from_elsewhere_lets_the_pointer_through_and_one_pressed_on_a_gap_does_not() {
        use Hold::*;
        // a drag that began elsewhere: through at the first look, for as long as the button is held, and taken again after
        assert_eq!(hold_next(Free, true, false, false), Through);
        assert_eq!(hold_next(Through, true, false, true), Through);
        assert_eq!(hold_next(Through, false, false, true), Free);
        // a press on a gap that the gap has told of: the gaps stay, whatever the pointer does, until the button is up
        assert_eq!(hold_next(Free, true, true, true), Ours);
        assert_eq!(hold_next(Ours, true, true, false), Ours);
        assert_eq!(hold_next(Ours, false, false, false), Free);
        // a look that comes before the gap was told: it waits one look, and the press is known by the next
        assert_eq!(hold_next(Free, true, false, true), Wait);
        assert_eq!(hold_next(Wait, true, true, true), Ours);
        // ... and a drag that reached a gap before the first look is let through at the second
        assert_eq!(hold_next(Wait, true, false, true), Through);
        assert_eq!(hold_next(Wait, false, false, true), Free);
        // nothing held: nothing changes
        assert_eq!(hold_next(Free, false, false, true), Free);
    }

    #[test]
    fn a_click_is_told_in_screen_coordinates() {
        let rect = Rect::new(342, 1028, 660, 1076);
        let lparam = |x: i16, y: i16| ((y as u16 as isize) << 16) | (x as u16 as isize);
        assert_eq!(screen_point(lparam(0, 0), rect), (342, 1028));
        assert_eq!(screen_point(lparam(100, 20), rect), (442, 1048));
        // a monitor left of and above the primary one
        assert_eq!(
            screen_point(lparam(5, 7), Rect::new(-2000, -300, -1800, -252)),
            (-1995, -293)
        );
        // (a pointer that is captured can be told outside the window: the halves are signed)
        assert_eq!(screen_point(lparam(-3, -2), rect), (339, 1026));
    }

    /// The real windows: a gap takes the pointer although nothing of it can be seen, stands behind the window it is told to stand
    /// behind, tells a right click in screen coordinates, is moved without being made again, and goes.
    #[test]
    #[ignore = "makes real windows near the top left corner of the screen it runs on; run by hand"]
    fn a_gap_window_takes_the_pointer_behind_its_island_and_tells_a_right_click() {
        use windows::Win32::Foundation::{POINT, RECT};
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowRect, IsWindow, SendMessageW, WINDOW_STYLE, WS_VISIBLE, WindowFromPoint,
        };

        static HEARD: Mutex<Option<(u32, i32, i32)>> = Mutex::new(None);
        let at = |x: i32, y: i32| unsafe { WindowFromPoint(POINT { x, y }) }.0 as isize;

        // An "island" over the right half of where the gap will be, made first, as the dock's islands are. `SS_NOTIFY`: a static
        // control without it answers the hit test with "transparent" and the pointer would be told to be on the window behind it.
        const SS_NOTIFY: WINDOW_STYLE = WINDOW_STYLE(0x0100);
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let island = unsafe {
            CreateWindowExW(
                ex,
                w!("STATIC"),
                w!(""),
                WS_POPUP | WS_VISIBLE | SS_NOTIFY,
                140,
                60,
                100,
                40,
                None,
                None,
                None,
                None,
            )
        }
        .expect("the island")
        .0 as isize;

        on_right_click(|mon, x, y| *HEARD.lock().unwrap() = Some((mon, x, y)));
        let rect = Rect::new(60, 60, 200, 100);
        sync(&[Gap {
            mon: 7,
            slot: 0,
            rect,
            behind: island,
        }]);
        let hwnd = list().first().expect("a gap window").hwnd;
        assert_eq!(list().len(), 1);

        assert!(
            super::island::is_above(island, hwnd),
            "the gap stands behind the island"
        );
        assert_eq!(
            at(80, 80),
            hwnd,
            "the gap takes the pointer where nothing of ours is in front of it"
        );
        assert_eq!(
            at(170, 80),
            island,
            "the island takes it where it lies over the gap"
        );

        unsafe {
            SendMessageW(
                hwnd_of(hwnd),
                WM_RBUTTONUP,
                None,
                Some(LPARAM((5 << 16) | 10)),
            )
        };
        assert_eq!(HEARD.lock().unwrap().take(), Some((7, 70, 65)));

        // the same gap somewhere else: the window is moved, not made again
        let moved = Rect::new(60, 110, 200, 150);
        sync(&[Gap {
            mon: 7,
            slot: 0,
            rect: moved,
            behind: island,
        }]);
        assert_eq!(
            list().first().map(|w| (w.hwnd, w.gap.rect)),
            Some((hwnd, moved))
        );
        let mut r = RECT::default();
        unsafe { GetWindowRect(hwnd_of(hwnd), &mut r) }.expect("the window's place");
        assert_eq!((r.left, r.top, r.right, r.bottom), (60, 110, 200, 150));
        assert_eq!(at(80, 130), hwnd);

        // let through (a drag from elsewhere is under way), the pointer is on whatever is behind; taken again, it is the gap's
        set_through(hwnd, true);
        assert_ne!(
            at(80, 130),
            hwnd,
            "a gap that lets the pointer through is not the window under it"
        );
        set_through(hwnd, false);
        assert_eq!(at(80, 130), hwnd);

        clear();
        clear_right_click();
        assert!(list().is_empty());
        assert!(!unsafe { IsWindow(Some(hwnd_of(hwnd))) }.as_bool());
        let _ = unsafe { DestroyWindow(hwnd_of(island)) };
    }
}
