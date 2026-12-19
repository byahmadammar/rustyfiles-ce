//! The order the user last used the windows in, as the switcher lists them (issue 2152). The z-order that `source::gather` reads is
//! close to it only for windows that are neither minimized nor always-on-top: a minimized window sits at the bottom where Windows put
//! it when it was minimized, so a quick Alt+Tab from the browser went to another window instead of the minimized chat the user had
//! just left. The dock's system thread hears every activation (`EVENT_SYSTEM_FOREGROUND`, `dock::system`) and tells [`used`]; the
//! listing is sorted by that record, newest first, with the windows not activated since the host started after them in z-order.

use std::sync::Mutex;

use super::rules::WindowFacts;

/// At most this many windows are remembered (a closed window's handle simply never matches again).
const KEPT: usize = 256;

static RECENT: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// A window came to the front: it goes first.
pub fn used(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let mut r = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    record(&mut r, hwnd);
}

fn record(r: &mut Vec<isize>, hwnd: isize) {
    r.retain(|&h| h != hwnd);
    r.insert(0, hwnd);
    r.truncate(KEPT);
}

/// The facts sorted by last use: windows in the record first, newest first (a window counts by itself or by its root owner, since an
/// app's dialog stands for it), then the others in the z-order they came in. Stable, so the rules after this see the same windows.
pub fn order(facts: Vec<WindowFacts>) -> Vec<WindowFacts> {
    let r = RECENT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    sorted(facts, &r)
}

fn sorted(mut facts: Vec<WindowFacts>, recent: &[isize]) -> Vec<WindowFacts> {
    if recent.is_empty() {
        return facts;
    }
    let rank = |f: &WindowFacts| {
        let own = recent
            .iter()
            .position(|&h| h == f.hwnd || (f.last_popup != 0 && h == f.last_popup));
        let root = if f.root_owner != 0 && f.root_owner != f.hwnd {
            recent.iter().position(|&h| h == f.root_owner)
        } else {
            None
        };
        match (own, root) {
            (Some(a), Some(b)) => a.min(b),
            (a, b) => a.or(b).unwrap_or(usize::MAX),
        }
    };
    facts.sort_by_key(|f| rank(f));
    facts
}

#[cfg(test)]
mod tests {
    use super::{WindowFacts, record, sorted};

    fn w(hwnd: isize, minimized: bool) -> WindowFacts {
        WindowFacts {
            hwnd,
            root_owner: hwnd,
            minimized,
            visible: true,
            ..Default::default()
        }
    }

    /// Issue 2152: the chat was used, then minimized, then the browser was used; the z-order has Steam above the minimized chat, the
    /// record puts the chat right after the browser, so one Alt+Tab goes back to it.
    #[test]
    fn the_last_used_windows_come_first_whatever_the_z_order_says() {
        let (browser, steam, chat) = (1, 2, 3);
        let z = vec![w(browser, false), w(steam, false), w(chat, true)];
        let mut r = Vec::new();
        record(&mut r, steam);
        record(&mut r, chat);
        record(&mut r, browser);
        let order: Vec<isize> = sorted(z.clone(), &r).iter().map(|f| f.hwnd).collect();
        assert_eq!(order, [browser, chat, steam]);
        // nothing recorded yet: the z-order as it was
        assert_eq!(
            sorted(z, &[]).iter().map(|f| f.hwnd).collect::<Vec<_>>(),
            [browser, steam, chat]
        );
    }

    /// Windows never activated since the host started keep their z-order after the recorded ones; a dialog counts for its owner.
    #[test]
    fn unrecorded_windows_follow_in_z_order_and_an_owner_counts_by_its_dialog() {
        let mut owned = w(10, false);
        owned.last_popup = 11;
        let z = vec![w(1, false), w(2, false), owned, w(3, false)];
        let mut r = Vec::new();
        record(&mut r, 11);
        let order: Vec<isize> = sorted(z, &r).iter().map(|f| f.hwnd).collect();
        assert_eq!(order, [10, 1, 2, 3]);
        // the record keeps one entry per window
        record(&mut r, 11);
        assert_eq!(r, [11]);
    }
}
