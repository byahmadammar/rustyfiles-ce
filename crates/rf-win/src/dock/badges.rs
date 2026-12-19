//! The badges programs put on their taskbar buttons (a chat's unread count): the dock shows them on the app's icon (issue 705).
//!
//! HOW THEY COME. A program calls `ITaskbarList3::SetOverlayIcon`. That interface runs in the program's own process: its `HrInit`
//! finds the first window of class `Shell_TrayWnd`, reads that window's `TaskbandHWND` property, and from then on sends its calls to
//! the window the property names, as plain messages: [`MSG_OVERLAY`] with the program's window in `wParam` and the badge in `lParam`
//! (none takes the badge away), `WM_USER+85` the badge's text, `WM_USER+64` / `+65` the progress bar, and more. Explorer's taskbar
//! buttons are that window. While the tray host runs, the first `Shell_TrayWnd` is ours; with the setting on, its `TaskbandHWND`
//! names a window of the tray host ([`taskband`]), which keeps the badge here and passes EVERY message on to Explorer's window, so
//! Explorer's taskbar shows what it always did. (Tried on Windows 10 22H2 with a test window's badge, text and progress, and with
//! Telegram's unread count. Cairo shell's `TasksService.cs` reads the same numbers.)
//!
//! NOT SEEN. The interface reads the property at `HrInit` and keeps the window while that window lives; it looks again only when the
//! window is gone (tried: a test program's badge, set while one dock ran, reached the next dock after a restart). So a program that
//! was running before the setting went on keeps sending to Explorer's window, which never goes away, and its badge shows here only
//! after the program is restarted. The other way round costs nothing: when the tray host stops, its window goes, and programs that
//! used it find Explorer's again with their next call.
//!
//! The badge is kept as a picture read at once (the icon handle belongs to the sender and is gone when its call returns), for the
//! window it was set on. Nothing of it is logged.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::trayhost::IconBitmap;

/// `ITaskbarList3::SetOverlayIcon`'s message to the taskbar buttons' window: `WM_USER + 79`.
pub const MSG_OVERLAY: u32 = 0x0400 + 79;

/// One window's badge. `generation` is new for every picture set, so a reader knows a changed one without comparing pixels.
#[derive(Clone, Debug)]
pub struct Badge {
    pub picture: Arc<IconBitmap>,
    pub generation: u64,
}

static ON: AtomicBool = AtomicBool::new(false);
static NEXT: AtomicU64 = AtomicU64::new(1);
static BADGES: Mutex<Option<HashMap<isize, Badge>>> = Mutex::new(None);
static NOTIFY: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

/// The window the tray host's `Shell_TrayWnd` names in its `TaskbandHWND` property: its own (`ours`) while badges are wanted and it
/// has one, Explorer's otherwise.
pub fn taskband(wanted: bool, ours: isize, explorers: isize) -> isize {
    if wanted && ours != 0 { ours } else { explorers }
}

/// What one overlay message does to the badges; `true` when something the dock shows changed. `picture` is `None` when the badge is
/// taken away. Windows that are gone (`alive` says no) lose theirs on the way, so a closed program's badge does not stay.
pub fn apply(
    badges: &mut HashMap<isize, Badge>,
    hwnd: isize,
    picture: Option<IconBitmap>,
    generation: u64,
    alive: impl Fn(isize) -> bool,
) -> bool {
    let before = badges.len();
    badges.retain(|h, _| alive(*h));
    let mut changed = badges.len() != before;
    if hwnd == 0 {
        return changed;
    }
    match picture {
        Some(p) => {
            badges.insert(
                hwnd,
                Badge {
                    picture: Arc::new(p),
                    generation,
                },
            );
            changed = true;
        }
        None => changed |= badges.remove(&hwnd).is_some(),
    }
    changed
}

/// Turns the badges on or off (the setting). Turning them off forgets every badge.
pub fn set_enabled(on: bool) {
    if ON.swap(on, Ordering::SeqCst) && !on {
        clear();
    }
}

/// Whether the setting asks for badges.
pub fn enabled() -> bool {
    ON.load(Ordering::SeqCst)
}

/// `changed` is called (on the tray host's thread) whenever a badge comes, changes or goes. Only the first call counts.
pub fn on_change(changed: impl Fn() + Send + Sync + 'static) {
    let _ = NOTIFY.set(Box::new(changed));
}

/// A badge was set on window `hwnd` (`None`: taken away). Called by the tray host.
pub fn overlay(hwnd: isize, picture: Option<IconBitmap>, alive: impl Fn(isize) -> bool) {
    if !enabled() {
        return;
    }
    let generation = NEXT.fetch_add(1, Ordering::Relaxed);
    let set = picture.is_some();
    let changed = {
        let mut guard = BADGES.lock().unwrap_or_else(|e| e.into_inner());
        apply(
            guard.get_or_insert_with(HashMap::new),
            hwnd,
            picture,
            generation,
            alive,
        )
    };
    if changed {
        log::debug!(
            "dock: window {hwnd:#x} {} a badge",
            if set { "has" } else { "no longer has" }
        );
        notify();
    }
}

/// Forgets every badge (the setting went off, the tray host stopped: nothing would take them away any more).
pub fn clear() {
    let had = BADGES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .is_some_and(|b| !b.is_empty());
    if had {
        notify();
    }
}

/// The largest part of the icon's side a badge may cover. On the taskbar a 16 px badge sits on a 24 px button icon (two thirds);
/// a little more is allowed here so that a 16 px badge is drawn twice its size on a 44 px icon, the dock's at 100 %.
pub const MAX_SHARE: f32 = 0.75;

/// The part of the icon's side a badge is reduced to when its picture is larger than [`MAX_SHARE`] allows even at its own size.
pub const REDUCED_SHARE: f32 = 2.0 / 3.0;

/// The most a badge's pixels are repeated by. Twice reads well (a 16 px count on the 44 px icon); three and four times, on an icon
/// grown under the pointer, the digits turned into blocks that could not be read (seen on the user's screen), so a grown icon keeps
/// the badge at twice its pixels.
pub const MAX_FACTOR: u32 = 2;

/// How a badge whose picture is `src` px is drawn on an icon `icon_px` device px wide: `(factor, side)`. A program sends a small
/// picture (16 px at 100 %, the taskbar's size), and a picture stretched by a part of a pixel is blurred all over by the sampling,
/// the digits most of all; so its pixels are repeated a whole number of times, as many as fit into [`MAX_SHARE`] of the icon, and the
/// badge is drawn at exactly that many device px: sharp at any dock size. `factor` 0: the picture is larger than the room at its own
/// size and is reduced to `side` px (only a large badge on a small icon). `available` is the largest factor a picture was made for.
pub fn drawn(src: u32, icon_px: f32, available: u32) -> (u32, f32) {
    if src == 0 || !icon_px.is_finite() || icon_px <= 0.0 {
        return (1, src as f32);
    }
    let fits = (icon_px * MAX_SHARE / src as f32).floor() as u32;
    if fits == 0 {
        return (0, (icon_px * REDUCED_SHARE).round().max(1.0));
    }
    let k = fits.min(available.max(1));
    (k, (k * src) as f32)
}

/// The picture with every pixel repeated `k` times across and down (no new colours: the edges stay as sharp as the original's).
/// `None` when that would be larger than a kept picture may be.
pub fn repeated(p: &IconBitmap, k: u32) -> Option<IconBitmap> {
    let (w, h) = (p.width.checked_mul(k)?, p.height.checked_mul(k)?);
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let row = ((y / k) * p.width * 4) as usize;
        for x in 0..w {
            let o = row + ((x / k) * 4) as usize;
            out.extend_from_slice(p.bgra.get(o..o + 4)?);
        }
    }
    IconBitmap::new(w, h, out)
}

/// The picture `k` times larger, drawn smoothly (Catmull-Rom), for a badge shown on an icon that has grown. Repeating pixels (`repeated`)
/// keeps a 16 px badge crisp only at its own size: twice or more, the digits were blocks, which a user called pixelated when the
/// pointer grew the icon (issue 3051). The colours are weighed with their alpha (premultiplied) so that a soft edge does not get a dark
/// or light rim, and the result is straight again. `None` when that would be larger than a kept picture may be.
pub fn enlarged(p: &IconBitmap, k: u32) -> Option<IconBitmap> {
    if k <= 1 {
        return repeated(p, 1);
    }
    let (w, h) = (p.width.checked_mul(k)?, p.height.checked_mul(k)?);
    let mut pre = p.bgra.clone();
    for px in pre.chunks_exact_mut(4) {
        let a = px[3] as u32;
        for c in &mut px[..3] {
            *c = ((*c as u32 * a + 127) / 255) as u8;
        }
    }
    let src = image::RgbaImage::from_raw(p.width, p.height, pre)?;
    let mut out =
        image::imageops::resize(&src, w, h, image::imageops::FilterType::CatmullRom).into_raw();
    for px in out.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a == 0 {
            px[..3].fill(0);
        } else {
            for c in &mut px[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    IconBitmap::new(w, h, out)
}

/// The badge of the first of `windows` that has one.
pub fn of(windows: &[isize]) -> Option<Badge> {
    let guard = BADGES.lock().unwrap_or_else(|e| e.into_inner());
    let badges = guard.as_ref()?;
    windows.iter().find_map(|h| badges.get(h).cloned())
}

fn notify() {
    if let Some(f) = NOTIFY.get() {
        f();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pic() -> IconBitmap {
        IconBitmap::new(1, 1, vec![0, 0, 255, 255]).unwrap()
    }

    #[test]
    fn the_taskband_is_ours_only_while_badges_are_wanted_and_we_have_a_window() {
        assert_eq!(taskband(true, 7, 9), 7);
        assert_eq!(taskband(false, 7, 9), 9, "off: Explorer's, as before");
        assert_eq!(taskband(true, 0, 9), 9, "no window of ours: Explorer's");
    }

    #[test]
    fn a_badge_comes_changes_and_goes_with_its_window() {
        let mut b = HashMap::new();
        let all = |_: isize| true;
        assert!(apply(&mut b, 10, Some(pic()), 1, all), "a badge comes");
        assert!(
            apply(&mut b, 10, Some(pic()), 2, all),
            "a new picture is news"
        );
        assert_eq!(b[&10].generation, 2);
        assert!(apply(&mut b, 10, None, 3, all), "taken away");
        assert!(
            !apply(&mut b, 10, None, 4, all),
            "taken away again: nothing new"
        );
        assert!(
            !apply(&mut b, 0, Some(pic()), 5, all),
            "no window, no badge"
        );
        assert!(b.is_empty());
    }

    #[test]
    fn a_badge_is_drawn_at_a_whole_multiple_of_its_pixels() {
        // a 16 px badge: once on the small dock's 37 px icon, twice on 44 px (100 %), more on a grown icon
        assert_eq!(drawn(16, 37.0, 4), (1, 16.0));
        assert_eq!(drawn(16, 44.0, 4), (2, 32.0));
        assert_eq!(drawn(16, 53.0, 4), (2, 32.0));
        assert_eq!(drawn(16, 88.0, 4), (4, 64.0));
        // never more than a picture was made for
        assert_eq!(drawn(16, 200.0, 4), (4, 64.0));
        assert_eq!(drawn(16, 88.0, 2), (2, 32.0));
        // at 200 % a program sends 32 px: once on the 88 px icon
        assert_eq!(drawn(32, 88.0, 2), (2, 64.0));
        assert_eq!(drawn(32, 60.0, 2), (1, 32.0));
        for icon in [37.0f32, 44.0, 61.6, 88.0, 123.0] {
            let (k, side) = drawn(16, icon, 4);
            assert!(
                k >= 1 && side == (16 * k) as f32 && side <= icon * MAX_SHARE + 0.001,
                "{icon}: {k} {side}"
            );
        }
    }

    #[test]
    fn a_badge_larger_than_the_room_is_reduced() {
        assert_eq!(drawn(32, 37.0, 1), (0, 25.0), "two thirds of the icon");
        assert_eq!(drawn(16, 0.0, 4), (1, 16.0), "no icon size: as it is");
        assert_eq!(drawn(0, 44.0, 4), (1, 0.0));
    }

    #[test]
    fn an_enlarged_badge_is_smooth_not_blocks_and_keeps_its_colour_and_see_through_corners() {
        // a red disc's edge: opaque red on the left, nothing on the right
        let (red, none) = ([0u8, 0, 255, 255], [0u8, 0, 0, 0]);
        let p = IconBitmap::new(4, 1, [red, red, none, none].concat()).unwrap();
        let e = enlarged(&p, 2).unwrap();
        assert_eq!((e.width, e.height), (8, 2));
        let px = |x: usize| e.bgra[x * 4..x * 4 + 4].to_vec();
        assert_eq!(px(0), red.to_vec(), "deep inside: as it was");
        assert_eq!(px(7)[3], 0, "far outside: still see-through");
        // across the edge the alpha goes down by steps smaller than the whole drop, where repeating pixels dropped it at once
        let alphas: Vec<u8> = (0..8).map(|x| px(x)[3]).collect();
        assert!(alphas.windows(2).all(|w| w[0] >= w[1]), "{alphas:?}");
        assert!(alphas.iter().any(|a| *a > 0 && *a < 255), "{alphas:?}");
        // where it is partly see-through it is still red, not darkened by the nothing next to it
        for x in 0..8 {
            if px(x)[3] > 40 {
                assert!(px(x)[2] > 200 && px(x)[0] < 40, "x {x}: {:?}", px(x));
            }
        }
        assert_eq!(
            enlarged(&p, 1).unwrap().bgra,
            p.bgra,
            "once: the same picture"
        );
        let big = IconBitmap::new(16, 16, vec![0; 16 * 16 * 4]).unwrap();
        assert!(enlarged(&big, 5).is_none(), "80 px is beyond what is kept");
    }

    #[test]
    fn repeating_pixels_keeps_their_colours_and_places() {
        let (a, b, c, d) = (
            [1, 2, 3, 255],
            [4, 5, 6, 128],
            [7, 8, 9, 0],
            [10, 11, 12, 255],
        );
        let p = IconBitmap::new(2, 2, [a, b, c, d].concat()).unwrap();
        let r = repeated(&p, 2).unwrap();
        assert_eq!((r.width, r.height), (4, 4));
        let px = |x: usize, y: usize| r.bgra[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4].to_vec();
        assert_eq!(
            (px(0, 0), px(1, 1), px(2, 0), px(3, 1)),
            (a.to_vec(), a.to_vec(), b.to_vec(), b.to_vec())
        );
        assert_eq!(
            (px(0, 2), px(1, 3), px(2, 2), px(3, 3)),
            (c.to_vec(), c.to_vec(), d.to_vec(), d.to_vec())
        );
        assert_eq!(
            repeated(&p, 1).unwrap().bgra,
            p.bgra,
            "once: the same picture"
        );
        let big = IconBitmap::new(16, 16, vec![0; 16 * 16 * 4]).unwrap();
        assert!(repeated(&big, 4).is_some(), "64 px is kept");
        assert!(repeated(&big, 5).is_none(), "80 px is beyond what is kept");
    }

    #[test]
    fn a_closed_windows_badge_goes_with_the_next_message() {
        let mut b = HashMap::new();
        apply(&mut b, 10, Some(pic()), 1, |_| true);
        assert!(
            apply(&mut b, 20, None, 2, |h| h != 10),
            "10 is gone: its badge too, though 20 had none"
        );
        assert!(b.is_empty());
    }
}
