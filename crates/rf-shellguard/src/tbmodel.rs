//! Hiding Explorer's taskbar (shell plan E1): the facts and the decisions, with no Windows in them.
//!
//! What is hidden: the taskbar windows of Explorer, `Shell_TrayWnd` (primary monitor) and every
//! `Shell_SecondaryTrayWnd` (one per other monitor), by making the windows invisible. Nothing else of Windows
//! is changed: not the taskbar's auto-hide state (`ABM_SETSTATE` writes the user's taskbar settings, and whether
//! that is undone on every path cannot be shown without running it), not a registry value, not a setting.
//!
//! The rules this file keeps, each with tests:
//! * A window is acted on only if it still is a window of the recorded class, owned by the recorded Explorer
//!   process (same process id AND same start time, because ids are reused) and that process runs `explorer.exe`
//!   from the Windows folder. A handle that fails any of these is "foreign" and is left alone, whatever the state
//!   file says.
//! * Only windows that were VISIBLE are hidden, and only those are ever shown again: a taskbar that something
//!   else hid before us stays as it was. (That is the rule while a record can be read; the guard's sweep, for a record that
//!   cannot be, shows every hidden taskbar window of Explorer's and so errs towards a visible taskbar.)
//! * The record of what is about to be hidden is written BEFORE the first window is hidden (see `tbctl`).
//! * Hiding is refused unless the guard is confirmed running (`may_hide`).
//! * While the hide is in force the host owns the bottom edge: the work area of a monitor whose taskbar we hid is set by the rules of
//!   `tbwork` (only where the geometry is unambiguous), at a limited rate. Nothing is set before the hide is confirmed.

use crate::statefile::WorkAreaRec;

pub const PRIMARY: &str = "Shell_TrayWnd";
pub const SECONDARY: &str = "Shell_SecondaryTrayWnd";

pub fn is_taskbar_class(class: &str) -> bool {
    class == PRIMARY || class == SECONDARY
}

/// A taskbar-class window as seen right now (read-only facts).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveWindow {
    pub handle: isize,
    pub class: String,
    /// Process id of the window's owner.
    pub pid: u32,
    /// Start time of that process (FILETIME ticks), 0 when it could not be read.
    pub start: u64,
    /// The owner runs `explorer.exe` from the Windows folder.
    pub explorer: bool,
    pub visible: bool,
    /// Left, top, right, bottom in screen pixels.
    pub rect: [i32; 4],
}

/// What a state file remembers about a window we hid: enough to tell it from any other window later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub handle: isize,
    pub class: String,
    pub pid: u32,
    pub start: u64,
}

impl Target {
    pub fn of(w: &LiveWindow) -> Target {
        Target {
            handle: w.handle,
            class: w.class.clone(),
            pid: w.pid,
            start: w.start,
        }
    }
}

/// `hidden_taskbar` in `shell-state.json`: written before the first window is hidden, removed after the last was shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HideRecord {
    /// The dock host that hid them, and when that process started.
    pub host_pid: u32,
    pub host_start: u64,
    /// Wall clock, milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub windows: Vec<Target>,
}

/// Why a recorded window is not acted on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    OtherClass,
    OtherOwner,
    /// Same process id, different start time: the id was reused.
    OtherStart,
    /// The owner is not Explorer.
    NotExplorer,
    /// The recorded process start time was unknown (0) or is now unknown: nothing proves it is the same process.
    Unproven,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Still the window we hid: safe to act on.
    Valid,
    /// No window with this handle exists any more.
    Gone,
    /// A window with this handle exists but is not the one we hid.
    Foreign(Why),
}

/// Is `t` still the window we recorded? `live` is the current list of taskbar-class windows; a handle that is not in it
/// is gone (or has another class, which is as good as gone for our purposes: the real `show` re-checks the class).
pub fn judge(t: &Target, live: &[LiveWindow]) -> Verdict {
    let Some(w) = live.iter().find(|w| w.handle == t.handle) else {
        return Verdict::Gone;
    };
    if w.class != t.class {
        return Verdict::Foreign(Why::OtherClass);
    }
    if w.pid != t.pid {
        return Verdict::Foreign(Why::OtherOwner);
    }
    if t.start == 0 || w.start == 0 {
        return Verdict::Foreign(Why::Unproven);
    }
    if w.start != t.start {
        return Verdict::Foreign(Why::OtherStart);
    }
    if !w.explorer {
        return Verdict::Foreign(Why::NotExplorer);
    }
    Verdict::Valid
}

/// Whether a window with this rectangle belongs to one of the `wanted` monitors, all of `monitors` being the ones there are: the
/// monitor it overlaps most, and when it overlaps none (a taskbar parked below the edge) the one whose middle is nearest.
pub fn on_monitor_of(rect: [i32; 4], monitors: &[[i32; 4]], wanted: &[[i32; 4]]) -> bool {
    let overlap = |m: &[i32; 4]| -> i64 {
        let w = (rect[2].min(m[2]) - rect[0].max(m[0])).max(0) as i64;
        let h = (rect[3].min(m[3]) - rect[1].max(m[1])).max(0) as i64;
        w * h
    };
    let dist = |m: &[i32; 4]| -> i64 {
        let dx = ((rect[0] + rect[2]) / 2 - (m[0] + m[2]) / 2) as i64;
        let dy = ((rect[1] + rect[3]) / 2 - (m[1] + m[3]) / 2) as i64;
        dx * dx + dy * dy
    };
    let owner = monitors.iter().max_by_key(|m| (overlap(m), -dist(m)));
    owner.is_some_and(|o| wanted.contains(o))
}

/// The windows to hide: taskbar class, Explorer's, visible, with a provable owner.
pub fn windows_to_hide(live: &[LiveWindow]) -> Vec<Target> {
    live.iter()
        .filter(|w| {
            is_taskbar_class(&w.class) && w.explorer && w.visible && w.pid != 0 && w.start != 0
        })
        .map(Target::of)
        .collect()
}

/// What to do about a record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestorePlan {
    /// Windows to show (still ours, currently hidden).
    pub show: Vec<Target>,
    /// Still ours and already visible: nothing to do, counted as restored.
    pub visible: Vec<Target>,
    pub gone: Vec<Target>,
    pub foreign: Vec<(Target, Why)>,
}

impl RestorePlan {
    /// Windows that are visible after the plan is carried out.
    pub fn restored_count(&self) -> usize {
        self.show.len() + self.visible.len()
    }
}

pub fn plan_restore(rec: &HideRecord, live: &[LiveWindow]) -> RestorePlan {
    let mut p = RestorePlan {
        show: vec![],
        visible: vec![],
        gone: vec![],
        foreign: vec![],
    };
    for t in &rec.windows {
        match judge(t, live) {
            Verdict::Valid => {
                if live.iter().any(|w| w.handle == t.handle && w.visible) {
                    p.visible.push(t.clone());
                } else {
                    p.show.push(t.clone());
                }
            }
            Verdict::Gone => p.gone.push(t.clone()),
            Verdict::Foreign(why) => p.foreign.push((t.clone(), why)),
        }
    }
    p
}

/// The plan for the "no usable record" case: every taskbar window of Explorer that is hidden. Used when the state file is
/// missing or garbled while a restore is due (we cannot know what was hidden, so everything of Explorer's that is hidden is shown).
pub fn plan_sweep(live: &[LiveWindow]) -> Vec<Target> {
    live.iter()
        .filter(|w| {
            is_taskbar_class(&w.class) && w.explorer && !w.visible && w.pid != 0 && w.start != 0
        })
        .map(Target::of)
        .collect()
}

/// The record after hiding `new` as well: windows already in the record stay, a handle that comes again with another
/// owner replaces the old entry (Explorer restarted and the number was reused).
pub fn merge_record(
    existing: Option<&HideRecord>,
    new: &[Target],
    host_pid: u32,
    host_start: u64,
    now_ms: u64,
) -> HideRecord {
    let mut windows: Vec<Target> = existing.map(|r| r.windows.clone()).unwrap_or_default();
    for t in new {
        windows.retain(|o| o.handle != t.handle);
        windows.push(t.clone());
    }
    HideRecord {
        host_pid,
        host_start,
        at_ms: now_ms,
        windows,
    }
}

/// Is a record left by another host? `current_start` is the start time of the process now running as `current_pid`
/// (None when it could not be read: then only the id is compared).
pub fn is_stale(rec: &HideRecord, current_pid: u32, current_start: Option<u64>) -> bool {
    if rec.host_pid != current_pid {
        return true;
    }
    match current_start {
        Some(s) if s != 0 && rec.host_start != 0 => s != rec.host_start,
        _ => false,
    }
}

// ---------------------------------------------------------------- the gate

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardStatus {
    /// Never started (or told to finish).
    Absent,
    /// Started and has said it is armed: the host's process handle is open, the state file read.
    Confirmed,
    /// Was confirmed and ended, or never answered.
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    SettingOff,
    /// Explorer does not own the shell window: there is no Explorer taskbar to hide (or we are the shell).
    NoExplorerShell,
    /// `rustyfiles-shellguard.exe` was not found next to the program.
    GuardMissing,
    /// It was started and did not confirm in time.
    GuardNotConfirmed,
    /// It confirmed and then ended.
    GuardLost,
    /// The record could not be written, so nothing may be hidden.
    RecordNotSaved,
    /// Explorer has no visible taskbar window right now.
    NothingToHide,
}

impl Refusal {
    pub fn describe(self) -> &'static str {
        match self {
            Refusal::SettingOff => "the setting is off",
            Refusal::NoExplorerShell => {
                "Explorer does not own the shell window, so there is no Windows taskbar to hide"
            }
            Refusal::GuardMissing => "rustyfiles-shellguard.exe was not found next to the program",
            Refusal::GuardNotConfirmed => "the guard did not confirm that it is running",
            Refusal::GuardLost => "the guard stopped, so the taskbar is shown again",
            Refusal::RecordNotSaved => {
                "the state file could not be written, so nothing may be hidden"
            }
            Refusal::NothingToHide => "Explorer has no visible taskbar window right now",
        }
    }
}

/// Everything that must be true before the first window is hidden.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate {
    pub setting_on: bool,
    pub explorer_shell: bool,
    pub guard: GuardStatus,
    pub record_saved: bool,
}

/// The order matters for the report (the first thing wrong is what the user is told), not for safety: all must hold.
pub fn may_hide(g: &Gate) -> Result<(), Refusal> {
    if !g.setting_on {
        return Err(Refusal::SettingOff);
    }
    if !g.explorer_shell {
        return Err(Refusal::NoExplorerShell);
    }
    match g.guard {
        GuardStatus::Confirmed => {}
        GuardStatus::Absent => return Err(Refusal::GuardNotConfirmed),
        GuardStatus::Lost => return Err(Refusal::GuardLost),
    }
    if !g.record_saved {
        return Err(Refusal::RecordNotSaved);
    }
    Ok(())
}

// ---------------------------------------------------------------- the work area

/// A monitor as the work-area rule needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorGeom {
    /// The device name (`\\.\DISPLAY1`).
    pub id: String,
    pub rect: [i32; 4],
    pub work: [i32; 4],
    /// The primary monitor: the one the dock sits on, and the only one that keeps a band of ours (see `tbwork`).
    pub primary: bool,
}

/// Where a maximized window belongs after its monitor's work area went from `from` to `to` (all left, top, right, bottom), or `None`
/// to leave it alone. A work area held without the change broadcast is not followed by the system's own fitting of maximized
/// windows (see `win::workarea::hold_work_area`), so the host does it.
///
/// A maximized window overhangs the work area by its frame on every side (8 px for most, 0 for some): each edge keeps its overhang.
/// A window that was not fitted to `from` (an earlier quiet change it missed) takes the overhang of its left and top edges for the
/// right and bottom. Left alone: a window that is exactly the monitor (a borderless full-screen program that calls itself
/// maximized), one whose edges fit neither reading, and one that is already where it belongs.
pub fn refit_maximized(
    win: [i32; 4],
    monitor: [i32; 4],
    from: [i32; 4],
    to: [i32; 4],
) -> Option<[i32; 4]> {
    const FRAME: std::ops::RangeInclusive<i32> = 0..=32;
    if win == monitor {
        return None;
    }
    let over = [
        from[0] - win[0],
        from[1] - win[1],
        win[2] - from[2],
        win[3] - from[3],
    ];
    let new = if over.iter().all(|o| FRAME.contains(o)) {
        [
            to[0] - over[0],
            to[1] - over[1],
            to[2] + over[2],
            to[3] + over[3],
        ]
    } else {
        let (ox, oy) = (to[0] - win[0], to[1] - win[1]);
        if !FRAME.contains(&ox) || !FRAME.contains(&oy) {
            return None;
        }
        [win[0], win[1], to[2] + ox, to[3] + oy]
    };
    (new != win && new[2] > new[0] && new[3] > new[1]).then_some(new)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkChange {
    pub id: String,
    pub from: [i32; 4],
    pub to: [i32; 4],
}

/// The rectangles to write to the state file before a work area is changed. A rectangle already saved by an earlier, unfinished
/// run is kept: it is the user's real one, the monitor's current rectangle may already be ours.
pub fn originals_to_save(already: &[WorkAreaRec], changes: &[WorkChange]) -> Vec<WorkAreaRec> {
    let mut out = already.to_vec();
    for c in changes {
        if !out.iter().any(|o| o.monitor == c.id) {
            out.push(WorkAreaRec {
                monitor: c.id.clone(),
                rect: c.from,
            });
        }
    }
    out
}

/// Answers to a work area taken back: the first at once, each next one only after a pause twice as long as the one before
/// (`first_gap_ms` up to `max_gap_ms`), and the pauses start over when nobody asked for `max_gap_ms`. A work area that Explorer
/// recomputes now and then (a program starting, Steam did it twice within seconds) is set again within seconds; one that it keeps
/// taking back is answered at most once per `max_gap_ms` after a few tries, so the two never fight. A plain "once a minute" left
/// maximised windows under the dock for up to a minute after the second recompute (issues 883, 888).
///
/// A fight is Explorer taking the work area back right after it was set. One that held for [`HELD_MS`] was taken back by something
/// new (the dock reloading after a setting, a click on an island, a program starting): that is answered at once and the pauses start
/// over. Counting those as a fight let the pauses grow to a minute in ordinary use, and maximised windows stayed under the dock
/// ("the work area was set too often lately", issue 888).
#[derive(Clone, Debug)]
pub struct Backoff {
    first_gap_ms: u64,
    max_gap_ms: u64,
    /// When the last answer was allowed, and the pause before the next one.
    last_allowed: Option<(u64, u64)>,
    /// When anyone last asked, allowed or not: a fight that goes on keeps the pauses long.
    last_asked: u64,
    /// Someone asked since the last answer was allowed (the first ask after it tells how long that answer held).
    asked_since_allow: bool,
}

/// How long a work area must have held to make taking it back a new event rather than a fight (see [`Backoff`]).
pub const HELD_MS: u64 = 5_000;

impl Backoff {
    pub fn new(first_gap_ms: u64, max_gap_ms: u64) -> Backoff {
        Backoff {
            first_gap_ms,
            max_gap_ms,
            last_allowed: None,
            last_asked: 0,
            asked_since_allow: false,
        }
    }

    pub fn allow(&mut self, now_ms: u64) -> bool {
        let held = !self.asked_since_allow
            && self
                .last_allowed
                .is_some_and(|(at, _)| now_ms.saturating_sub(at) >= HELD_MS);
        self.asked_since_allow = true;
        let quiet = held || now_ms.saturating_sub(self.last_asked) >= self.max_gap_ms;
        self.last_asked = now_ms;
        let gap = match self.last_allowed {
            Some((at, gap)) if !quiet => {
                if now_ms.saturating_sub(at) < gap {
                    return false;
                }
                (gap * 2).min(self.max_gap_ms)
            }
            _ => self.first_gap_ms,
        };
        self.last_allowed = Some((now_ms, gap));
        self.asked_since_allow = false;
        true
    }

    pub fn reset(&mut self) {
        self.last_allowed = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_maximized_window_follows_its_work_area_and_a_full_screen_one_is_left_alone() {
        let mon = [0, 0, 2560, 1440];
        let (old, new) = ([0, 0, 2560, 1392], [0, 0, 2560, 1362]);
        // the usual 8 px frame: every edge keeps its overhang (measured: a browser at -8,-8 2576x1408 on the 1392 work area)
        assert_eq!(
            refit_maximized([-8, -8, 2568, 1400], mon, old, new),
            Some([-8, -8, 2568, 1370])
        );
        // a window without overhang
        assert_eq!(
            refit_maximized([0, 0, 2560, 1392], mon, old, new),
            Some([0, 0, 2560, 1362])
        );
        // the work area grows to the whole monitor (a second monitor whose taskbar strip is given back) and shrinks again
        let side = [2560, -618, 4000, 1942];
        let side_old = [2560, -618, 4000, 1894];
        assert_eq!(
            refit_maximized([2552, -626, 4008, 1902], side, side_old, side),
            Some([2552, -626, 4008, 1950])
        );
        assert_eq!(
            refit_maximized([2552, -626, 4008, 1950], side, side, side_old),
            Some([2552, -626, 4008, 1902])
        );
        // it missed an earlier change (still fitted to an older, larger area): the left and top overhang decide
        assert_eq!(
            refit_maximized([-8, -8, 2568, 1448], mon, old, new),
            Some([-8, -8, 2568, 1370])
        );
        // exactly the monitor: a full-screen program, not ours to move
        assert_eq!(refit_maximized(mon, mon, old, new), None);
        // already there, or placed by its own rules
        assert_eq!(refit_maximized([-8, -8, 2568, 1370], mon, new, new), None);
        assert_eq!(refit_maximized([300, 200, 1500, 900], mon, old, new), None);
    }

    fn live(handle: isize, class: &str, pid: u32, start: u64, visible: bool) -> LiveWindow {
        LiveWindow {
            handle,
            class: class.into(),
            pid,
            start,
            explorer: true,
            visible,
            rect: [0, 1392, 2560, 1440],
        }
    }

    fn t(handle: isize, class: &str, pid: u32, start: u64) -> Target {
        Target {
            handle,
            class: class.into(),
            pid,
            start,
        }
    }

    #[test]
    fn only_visible_explorer_taskbars_with_a_provable_owner_are_hidden() {
        let mut other = live(5, PRIMARY, 100, 7, true);
        other.explorer = false;
        let list = vec![
            live(1, PRIMARY, 100, 7, true),
            live(2, SECONDARY, 100, 7, true),
            live(3, SECONDARY, 100, 7, false), // already hidden by something else: not ours to show later
            live(4, "Other_Class", 100, 7, true),
            other,
            live(6, PRIMARY, 100, 0, true), // start time unreadable: unprovable
        ];
        let got: Vec<isize> = windows_to_hide(&list).iter().map(|t| t.handle).collect();
        assert_eq!(got, vec![1, 2]);
    }

    #[test]
    fn a_recorded_window_is_acted_on_only_if_it_is_still_the_same_window() {
        let rec = t(1, SECONDARY, 100, 7);
        assert_eq!(
            judge(&rec, &[live(1, SECONDARY, 100, 7, false)]),
            Verdict::Valid
        );
        assert_eq!(judge(&rec, &[]), Verdict::Gone);
        assert_eq!(
            judge(&rec, &[live(2, SECONDARY, 100, 7, false)]),
            Verdict::Gone
        );
        assert_eq!(
            judge(&rec, &[live(1, PRIMARY, 100, 7, false)]),
            Verdict::Foreign(Why::OtherClass)
        );
        assert_eq!(
            judge(&rec, &[live(1, SECONDARY, 101, 7, false)]),
            Verdict::Foreign(Why::OtherOwner)
        );
        assert_eq!(
            judge(&rec, &[live(1, SECONDARY, 100, 8, false)]),
            Verdict::Foreign(Why::OtherStart)
        );
        let mut not = live(1, SECONDARY, 100, 7, false);
        not.explorer = false;
        assert_eq!(judge(&rec, &[not]), Verdict::Foreign(Why::NotExplorer));
        // a record from a file that did not carry the start time proves nothing
        assert_eq!(
            judge(
                &t(1, SECONDARY, 100, 0),
                &[live(1, SECONDARY, 100, 7, false)]
            ),
            Verdict::Foreign(Why::Unproven)
        );
    }

    #[test]
    fn a_restore_plan_shows_the_hidden_counts_the_visible_and_leaves_foreign_windows_alone() {
        let rec = HideRecord {
            host_pid: 9,
            host_start: 1,
            at_ms: 5,
            windows: vec![
                t(1, PRIMARY, 100, 7),
                t(2, SECONDARY, 100, 7),
                t(3, SECONDARY, 100, 7),
                t(4, SECONDARY, 55, 7),
            ],
        };
        let list = vec![
            live(1, PRIMARY, 100, 7, false),
            live(2, SECONDARY, 100, 7, true),
            live(4, SECONDARY, 66, 7, false),
        ];
        let p = plan_restore(&rec, &list);
        assert_eq!(p.show, vec![t(1, PRIMARY, 100, 7)]);
        assert_eq!(p.visible, vec![t(2, SECONDARY, 100, 7)]);
        assert_eq!(p.gone, vec![t(3, SECONDARY, 100, 7)]);
        assert_eq!(p.foreign, vec![(t(4, SECONDARY, 55, 7), Why::OtherOwner)]);
        assert_eq!(p.restored_count(), 2);
    }

    #[test]
    fn the_sweep_shows_only_hidden_taskbars_of_explorer() {
        let mut other = live(3, SECONDARY, 100, 7, false);
        other.explorer = false;
        let got = plan_sweep(&[
            live(1, PRIMARY, 100, 7, false),
            live(2, SECONDARY, 100, 7, true),
            other,
            live(4, "X", 1, 1, false),
        ]);
        assert_eq!(got, vec![t(1, PRIMARY, 100, 7)]);
    }

    #[test]
    fn merging_keeps_old_entries_and_replaces_a_reused_handle() {
        let old = HideRecord {
            host_pid: 9,
            host_start: 1,
            at_ms: 5,
            windows: vec![t(1, PRIMARY, 100, 7), t(2, SECONDARY, 100, 7)],
        };
        let r = merge_record(
            Some(&old),
            &[t(2, SECONDARY, 200, 9), t(3, SECONDARY, 200, 9)],
            9,
            1,
            50,
        );
        assert_eq!(
            r.windows,
            vec![
                t(1, PRIMARY, 100, 7),
                t(2, SECONDARY, 200, 9),
                t(3, SECONDARY, 200, 9)
            ]
        );
        assert_eq!(r.at_ms, 50);
        assert_eq!(merge_record(None, &[], 9, 1, 3).windows, vec![]);
    }

    #[test]
    fn a_record_of_another_host_or_of_a_reused_process_id_is_stale() {
        let rec = HideRecord {
            host_pid: 9,
            host_start: 100,
            at_ms: 5,
            windows: vec![],
        };
        assert!(!is_stale(&rec, 9, Some(100)));
        assert!(is_stale(&rec, 10, Some(100)));
        assert!(
            is_stale(&rec, 9, Some(101)),
            "same id, different start: the id was reused"
        );
        assert!(
            !is_stale(&rec, 9, None),
            "the id matches and the start could not be read"
        );
    }

    #[test]
    fn the_gate_refuses_in_order_and_opens_only_when_everything_holds() {
        let ok = Gate {
            setting_on: true,
            explorer_shell: true,
            guard: GuardStatus::Confirmed,
            record_saved: true,
        };
        assert_eq!(may_hide(&ok), Ok(()));
        assert_eq!(
            may_hide(&Gate {
                setting_on: false,
                ..ok
            }),
            Err(Refusal::SettingOff)
        );
        assert_eq!(
            may_hide(&Gate {
                explorer_shell: false,
                ..ok
            }),
            Err(Refusal::NoExplorerShell)
        );
        assert_eq!(
            may_hide(&Gate {
                guard: GuardStatus::Absent,
                ..ok
            }),
            Err(Refusal::GuardNotConfirmed)
        );
        assert_eq!(
            may_hide(&Gate {
                guard: GuardStatus::Lost,
                ..ok
            }),
            Err(Refusal::GuardLost)
        );
        assert_eq!(
            may_hide(&Gate {
                record_saved: false,
                ..ok
            }),
            Err(Refusal::RecordNotSaved)
        );
    }

    #[test]
    fn saved_originals_keep_the_first_rectangle_of_an_unfinished_run() {
        let already = vec![WorkAreaRec {
            monitor: "A".into(),
            rect: [0, 0, 2560, 1392],
        }];
        let ch = vec![
            WorkChange {
                id: "A".into(),
                from: [0, 0, 2560, 1440],
                to: [0, 0, 2560, 1440],
            },
            WorkChange {
                id: "B".into(),
                from: [1, 2, 3, 4],
                to: [1, 2, 3, 5],
            },
        ];
        let got = originals_to_save(&already, &ch);
        assert_eq!(
            got,
            vec![
                WorkAreaRec {
                    monitor: "A".into(),
                    rect: [0, 0, 2560, 1392]
                },
                WorkAreaRec {
                    monitor: "B".into(),
                    rect: [1, 2, 3, 4]
                }
            ]
        );
    }

    #[test]
    fn the_backoff_answers_at_once_then_with_growing_pauses_and_starts_over_after_quiet() {
        let mut b = Backoff::new(2_000, 60_000);
        assert!(b.allow(0), "the first answer is at once");
        assert!(!b.allow(1_000));
        assert!(b.allow(2_000), "after the first pause");
        assert!(!b.allow(5_000));
        assert!(b.allow(6_000), "after a pause twice as long");
        // asked every second for ten minutes: the pauses grow to the longest and stay there
        let allowed: Vec<u64> = (7..600)
            .map(|s| s * 1_000)
            .filter(|&t| b.allow(t))
            .collect();
        assert_eq!(allowed[..4], [14_000, 30_000, 62_000, 122_000]);
        assert!(
            allowed[2..].windows(2).all(|w| w[1] - w[0] >= 60_000),
            "{allowed:?}"
        );
        // a minute of quiet: the next one is at once again, and so is its pause short
        assert!(b.allow(700_000));
        assert!(b.allow(702_000));
    }

    #[test]
    fn a_work_area_that_held_a_while_is_set_again_at_once_a_fight_still_backs_off() {
        let mut b = Backoff::new(2_000, 60_000);
        // a fight: taken back a second after every set, asked again every second until it is answered
        assert!(b.allow(0));
        let mut fight = Vec::new();
        let mut t = 1_000;
        while fight.len() < 3 {
            if b.allow(t) {
                fight.push(t);
            }
            t += 1_000;
        }
        assert_eq!(fight, [2_000, 6_000, 14_000], "the pauses grow");
        // then the last set holds, and the dock reloads (or an island is clicked) every half minute: each is answered at once
        let last = 14_000;
        for k in 1..6 {
            let t = last + k * 30_000;
            assert!(
                b.allow(t),
                "taken back 30 s after it was set: answered at once"
            );
            assert!(
                !b.allow(t + 500),
                "taken back half a second later: that is a fight again"
            );
        }
    }

    #[test]
    fn a_reset_backoff_answers_at_once() {
        let mut b = Backoff::new(2_000, 60_000);
        assert!(b.allow(0) && b.allow(2_000) && !b.allow(3_000));
        b.reset();
        assert!(b.allow(3_100));
    }
}

#[cfg(test)]
mod on_monitor_tests {
    use super::on_monitor_of;

    const A: [i32; 4] = [0, 0, 2560, 1440];
    const B: [i32; 4] = [-1440, -200, 0, 2359];

    #[test]
    fn a_window_belongs_to_the_monitor_it_overlaps_most_or_is_nearest_to() {
        let all = [A, B];
        assert!(on_monitor_of([0, 1392, 2560, 1440], &all, &[A]));
        assert!(!on_monitor_of([0, 1392, 2560, 1440], &all, &[B]));
        // parked a few pixels over B's bottom edge, and wholly below it
        assert!(on_monitor_of([-1440, 2357, 0, 2405], &all, &[B]));
        assert!(on_monitor_of([-1440, 2400, 0, 2448], &all, &[B]));
        assert!(!on_monitor_of([-1440, 2400, 0, 2448], &all, &[A]));
        assert!(!on_monitor_of([0, 0, 10, 10], &[], &[A]));
    }
}
