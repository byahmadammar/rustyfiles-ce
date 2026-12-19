//! A long-lived single-threaded-apartment "shell thread" with a message pump and a hidden
//! owner window. Context menus, property sheets and other modeless shell UI must live on a
//! thread that keeps pumping messages — and must never be the UI thread, so a slow shell
//! extension can't freeze rustyfiles.

use std::collections::VecDeque;
use std::sync::OnceLock;

use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::OleInitialize;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, PostMessageW,
    RegisterClassW, TranslateMessage, WM_APP, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::w;

type Job = Box<dyn FnOnce(HWND) + Send>;

struct ShellThread {
    hwnd: isize,
    queue: Mutex<VecDeque<Job>>,
    /// When the job running there began; `None` between jobs. Read by [`run_menu`] to tell a menu thread that is stuck.
    busy_since: Mutex<Option<std::time::Instant>>,
}

thread_local! {
    /// Set on the shell thread itself, so a [`call`] made from a job running there runs in place instead of waiting for itself.
    static ON_SHELL_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

static THREAD: OnceLock<ShellThread> = OnceLock::new();
/// The thread of [`run_drag`]: a second one of the same kind, for drags only.
static DRAG_THREAD: OnceLock<ShellThread> = OnceLock::new();
/// The thread of [`run_preview`]: a dedicated STA for `preview_host` (preview handlers and MFPlay).
static PREVIEW_THREAD: OnceLock<ShellThread> = OnceLock::new();
/// The thread of [`run_clipboard`]: copy, cut and paste only.
static CLIPBOARD_THREAD: OnceLock<ShellThread> = OnceLock::new();
/// The threads of [`run_menu`]: context menus' own STA, where their sessions live. The last one is the one in use; the ones before
/// it got stuck in a job and were left behind (they still finish their own queue if their job ever returns).
static MENU_THREADS: Mutex<Vec<&'static ShellThread>> = Mutex::new(Vec::new());
/// A menu thread busy with one job for longer than this is taken as stuck: the next menu job gets a new thread.
const MENU_STUCK_AFTER: std::time::Duration = std::time::Duration::from_secs(3);
const WM_RUN: u32 = WM_APP + 1;

thread_local! {
    /// Window-message hook installed while a context menu is open (IContextMenu2/3 forwarding).
    pub(crate) static MENU_HOOK: std::cell::RefCell<Option<Box<dyn Fn(u32, WPARAM, LPARAM) -> Option<LRESULT>>>> =
        const { std::cell::RefCell::new(None) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_RUN {
        drain(hwnd);
        return LRESULT(0);
    }
    let hooked = MENU_HOOK.with(|h| h.borrow().as_ref().and_then(|f| f(msg, wp, lp)));
    if let Some(r) = hooked {
        return r;
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn drain(hwnd: HWND) {
    // (all STA threads share this window procedure: the window says whose queue it is)
    let fixed = [
        THREAD.get(),
        DRAG_THREAD.get(),
        PREVIEW_THREAD.get(),
        CLIPBOARD_THREAD.get(),
    ]
    .into_iter()
    .flatten()
    .find(|t| t.hwnd == hwnd.0 as isize);
    let Some(t) = fixed.or_else(|| {
        MENU_THREADS
            .lock()
            .iter()
            .copied()
            .find(|t| t.hwnd == hwnd.0 as isize)
    }) else {
        return;
    };
    loop {
        let job = t.queue.lock().pop_front();
        match job {
            Some(j) => {
                *t.busy_since.lock() = Some(std::time::Instant::now());
                j(hwnd);
                *t.busy_since.lock() = None;
            }
            None => break,
        }
    }
}

fn start(name: &str, shell_thread: bool) -> ShellThread {
    let (tx, rx) = std::sync::mpsc::channel::<isize>();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || unsafe {
            ON_SHELL_THREAD.with(|c| c.set(shell_thread));
            let _ = OleInitialize(None);
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let class = w!("rustyfiles.ShellOwner");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: hinst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .unwrap_or_default();
            let _ = tx.send(hwnd.0 as isize);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .expect("spawn shell thread");
    let hwnd = rx.recv().unwrap_or(0);
    ShellThread {
        hwnd,
        queue: Mutex::new(VecDeque::new()),
        busy_since: Mutex::new(None),
    }
}

/// Runs `f` on the shell STA thread. `f` receives the hidden owner window.
pub fn run(f: impl FnOnce(HWND) + Send + 'static) {
    post(
        THREAD.get_or_init(|| start("rf-shell-sta", true)),
        Box::new(f),
    );
}

/// Runs `f` on the drag thread: a thread like the shell thread (OLE, a message pump, a hidden owner window that `f` receives) that
/// does nothing but drags out of our windows.
///
/// WHY: a drag used to be one more job in the shell thread's queue, behind whatever that thread was doing: building a context menu,
/// reading a file's properties for a column (a slow handler may take seconds), a preview. While it waited the press had already
/// selected the item and nothing else happened, and when its turn came the button was often up again, so no drag began at all
/// (a Discord report, 2026-11-24: "I cannot drag an item out of the app to another app. It only gets highlighted"). A drag is a
/// gesture the hand is in the middle of: it must begin at once, whatever else the shell is asked.
pub fn run_drag(f: impl FnOnce(HWND) + Send + 'static) {
    post(
        DRAG_THREAD.get_or_init(|| start("rf-drag-sta", false)),
        Box::new(f),
    );
}

/// Runs `f` on the preview STA thread: a dedicated OLE STA thread with its own message pump for
/// `preview_host` (Windows preview handlers and Media Foundation playback).
///
/// WHY (issue 471): `preview_host`'s popup window is owned by the app's UI window. Sharing
/// `rf-shell-sta` meant any slow shell job (context menus, property handlers) stalled the preview
/// window's message pump while Windows synchronously sent cross-thread activation/Z-order messages
/// from the UI window to its owned popup — and conversely a slow preview handler blocked unrelated
/// shell work.
pub fn run_preview(f: impl FnOnce(HWND) + Send + 'static) {
    post(
        PREVIEW_THREAD.get_or_init(|| start("rf-preview-sta", false)),
        Box::new(f),
    );
}

/// Runs `f` on the clipboard thread: a thread like the shell thread (OLE, a message pump, a hidden owner window that `f` receives,
/// which owns what is put on the clipboard) for copy, cut and paste only.
///
/// WHY (issue 2712): the clipboard's jobs queued on the shared shell thread, so one call into another program that never returned
/// there (a slow property handler, a hung server) left Ctrl+C, Ctrl+X and Ctrl+V doing nothing for the rest of the session, with
/// nothing in the log. Drags, previews and menus have their own threads for the same reason.
pub fn run_clipboard(f: impl FnOnce(HWND) + Send + 'static) {
    post(
        CLIPBOARD_THREAD.get_or_init(|| start("rf-clipboard-sta", false)),
        Box::new(f),
    );
}

/// Runs `f` on the menu thread: a thread like the shell thread that builds and runs the context menus' shell parts (their
/// sessions, "Open with", the packaged apps' commands) and nothing else.
///
/// WHY (issue 2115): the menu's job queued behind every other shell call (property columns of the Details view, a slow handler),
/// so "Open with" showed "Loading..." for up to a minute. A menu's sessions are kept per thread, so everything that uses a session
/// (build, fill, invoke) goes here together; a hung handler now holds the menus only, not the rest of the shell work.
///
/// A handler that never returns held the menus for the rest of the session (issue 2713: the packaged "Ask M365 Copilot" command's
/// server never answered its activation, and every later menu stood at "Loading..."; a cancel of the call did not free it). So a
/// thread busy with one job for longer than [`MENU_STUCK_AFTER`] is left behind and the next job starts a new menu thread.
pub fn run_menu(f: impl FnOnce(HWND) + Send + 'static) {
    let t = {
        let mut threads = MENU_THREADS.lock();
        match threads.last().copied() {
            Some(t)
                if !is_stuck(
                    *t.busy_since.lock(),
                    std::time::Instant::now(),
                    MENU_STUCK_AFTER,
                ) =>
            {
                t
            }
            last => {
                if last.is_some() {
                    log::warn!(
                        "menus: the menu thread has been busy with one job for over {} s; a new one takes the menus",
                        MENU_STUCK_AFTER.as_secs()
                    );
                }
                let fresh: &'static ShellThread = Box::leak(Box::new(start("rf-menu-sta", true)));
                threads.push(fresh);
                fresh
            }
        }
    };
    post(t, Box::new(f));
}

/// Whether a thread that began its current job at `since` (`None`: idle) is stuck by `now`.
fn is_stuck(
    since: Option<std::time::Instant>,
    now: std::time::Instant,
    limit: std::time::Duration,
) -> bool {
    since.is_some_and(|s| now.saturating_duration_since(s) > limit)
}

fn post(t: &ShellThread, job: Job) {
    post_at(t, job, false);
}

/// `first`: the job goes to the front of the queue, before every job that is waiting (not before the one that runs).
fn post_at(t: &ShellThread, job: Job, first: bool) {
    if first {
        t.queue.lock().push_front(job);
    } else {
        t.queue.lock().push_back(job);
    }
    unsafe {
        let _ = PostMessageW(Some(HWND(t.hwnd as *mut _)), WM_RUN, WPARAM(0), LPARAM(0));
    }
}

/// Runs `f` on the shell thread and waits for its answer, at most `limit`. `None` when the thread did not get to it or did not
/// finish in that time (the job still runs to its end there; its answer is dropped).
///
/// For shell work that must not run on worker threads. A worker that calls the shell becomes a single-threaded apartment that never
/// pumps messages (`shell::ensure_com`), and the shell does not survive several of those asking at once: in the dock's first live
/// runs, with eight workers extracting icons at the same moment, the logos of packaged apps never arrived (two to seven of them,
/// never the same ones). Windows' wait-chain view showed the asking thread waiting for an apartment on a thread the shell had made
/// itself, which was blocked, and workers waiting for each other's apartments. Sending only the packaged apps' requests here did
/// not help (the very first one still hung while the workers were busy with files' icons); sending every shell request of the dock
/// here did: 25 of 25 icons in each of four runs, and no worker apartment left in the process. The limit is there so that no shell
/// answer, whatever its cause, can hold the caller for ever.
pub fn call<R: Send + 'static>(
    limit: std::time::Duration,
    f: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
    if ON_SHELL_THREAD.with(|c| c.get()) {
        return Some(f());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    run(move |_| {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit).ok()
}

/// [`call`] for something the user just asked for (starting an app): the job goes before every job that waits on the shell thread.
///
/// WHY (Discord, 2026-12-16: "when i try to open an app with a missing icon, it takes about 1min or 2 to open"): Start's "All apps"
/// puts hundreds of icon jobs on this one thread at once, and a click on an app waited behind all of them.
pub fn call_first<R: Send + 'static>(
    limit: std::time::Duration,
    f: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
    if ON_SHELL_THREAD.with(|c| c.get()) {
        return Some(f());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    post_at(
        THREAD.get_or_init(|| start("rf-shell-sta", true)),
        Box::new(move |_| {
            let _ = tx.send(f());
        }),
        true,
    );
    rx.recv_timeout(limit).ok()
}

/// [`call`], with `limit` counted from the moment the job starts on the shell thread, not from when it was asked for: the time it
/// waits behind other jobs is no failure. A caller still gives up after `wait_cap` in all, and a job whose caller gave up before it
/// started is skipped rather than run for nobody.
///
/// WHY (Discord, 2026-12-16, "Start menu, some icons are missing", even after a restart): Start's "All apps" asks for hundreds of
/// icons at once, and they all go to this one thread. With the limit counted from the ask, every icon deeper in the queue than four
/// seconds of work failed before it was even tried, its answer (made later anyway) was dropped, and after a few such tries it stayed
/// a letter for the rest of the session. A shell call that hangs is still caught: once it starts, it has `limit`.
pub fn call_from_start<R: Send + 'static>(
    limit: std::time::Duration,
    wait_cap: std::time::Duration,
    f: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
    if ON_SHELL_THREAD.with(|c| c.get()) {
        return Some(f());
    }
    let given_up = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let job_given_up = given_up.clone();
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let asked = std::time::Instant::now();
    run(move |_| {
        if job_given_up.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let _ = started_tx.send(());
        let _ = tx.send(f());
    });
    if started_rx.recv_timeout(wait_cap).is_err() {
        given_up.store(true, std::sync::atomic::Ordering::Release);
        return None;
    }
    let left = wait_cap.saturating_sub(asked.elapsed());
    rx.recv_timeout(limit.min(left.max(std::time::Duration::from_millis(1))))
        .ok()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    #[test]
    fn a_job_asked_first_runs_before_the_jobs_that_wait() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        super::run(move |_| {
            let _ = held.recv_timeout(Duration::from_secs(5));
        });
        let order = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        for i in 0..20 {
            let o = order.clone();
            super::run(move |_| o.lock().push(i));
        }
        let o = order.clone();
        let urgent = std::thread::spawn(move || {
            super::call_first(Duration::from_secs(5), move || o.lock().push(99))
        });
        std::thread::sleep(Duration::from_millis(100));
        let _ = release.send(());
        assert_eq!(urgent.join().unwrap(), Some(()));
        assert_eq!(
            order.lock().first(),
            Some(&99),
            "the urgent job ran before the twenty that waited"
        );
    }

    #[test]
    fn a_job_that_waits_behind_others_is_not_timed_out_by_the_wait() {
        // Start's "All apps" asked for hundreds of icons at once: the ones deep in the queue failed before they were tried
        let (release, held) = std::sync::mpsc::channel::<()>();
        super::run(move |_| {
            let _ = held.recv_timeout(Duration::from_millis(900));
        });
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            let _ = release.send(());
        });
        assert_eq!(
            super::call_from_start(Duration::from_millis(300), Duration::from_secs(10), || 7),
            Some(7),
            "the wait in the queue is not the job's time"
        );
        releaser.join().unwrap();
        // a job that itself runs past its limit is still given up on
        assert_eq!(
            super::call_from_start(Duration::from_millis(100), Duration::from_secs(10), || {
                std::thread::sleep(Duration::from_millis(400));
                1
            }),
            None
        );
    }

    #[test]
    fn a_clipboard_job_does_not_wait_for_the_work_of_the_shell_thread() {
        // issue 2712: a call that hangs on the shell thread left copy, cut and paste dead
        let (release, held) = std::sync::mpsc::channel::<()>();
        super::run(move |_| {
            let _ = held.recv_timeout(Duration::from_secs(30));
        });
        let (tx, rx) = std::sync::mpsc::channel();
        super::run_clipboard(move |owner| {
            let _ = tx.send(!owner.0.is_null());
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "the clipboard's job ran, with an owner window, while the shell thread was held"
        );
        let _ = release.send(());
    }

    /// The menu thread is one for the whole process: its tests take turns.
    static MENU_TESTS: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    #[test]
    fn a_menu_job_that_never_returns_does_not_hold_the_next_menus() {
        let _menus = MENU_TESTS.lock();
        // issue 2713: one stuck handler left every later menu at "Loading..."
        let now = std::time::Instant::now();
        assert!(!super::is_stuck(None, now, super::MENU_STUCK_AFTER), "idle");
        assert!(
            !super::is_stuck(
                Some(now),
                now + Duration::from_secs(1),
                super::MENU_STUCK_AFTER
            ),
            "a slow job is not stuck yet"
        );
        assert!(super::is_stuck(
            Some(now),
            now + Duration::from_secs(4),
            super::MENU_STUCK_AFTER
        ));
        // a job that blocks the menu thread well past the limit, then a menu job: it still runs
        let (release, held) = std::sync::mpsc::channel::<()>();
        super::run_menu(move |_| {
            let _ = held.recv_timeout(Duration::from_secs(30));
        });
        std::thread::sleep(super::MENU_STUCK_AFTER + Duration::from_millis(400));
        let (tx, rx) = std::sync::mpsc::channel();
        super::run_menu(move |_| {
            let _ = tx.send(std::thread::current().id());
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "the next menu job ran on a new thread"
        );
        let _ = release.send(());
    }

    #[test]
    fn a_call_gives_its_answer_and_a_call_from_inside_a_call_does_not_wait_for_itself() {
        assert_eq!(super::call(Duration::from_secs(10), || 6 * 7), Some(42));
        let nested = super::call(Duration::from_secs(10), || {
            super::call(Duration::from_secs(10), || "inner")
        });
        assert_eq!(nested, Some(Some("inner")));
    }

    #[test]
    fn a_menu_job_does_not_wait_for_the_work_of_the_shell_thread() {
        let _menus = MENU_TESTS.lock();
        // issue 2115: the shell thread is busy (a property column's slow handler)
        super::run(|_| std::thread::sleep(Duration::from_millis(1500)));
        let (tx, rx) = std::sync::mpsc::channel();
        super::run_menu(move |_| {
            let _ = tx.send(std::thread::current().name().map(str::to_string));
        });
        let name = rx
            .recv_timeout(Duration::from_millis(700))
            .expect("the menu's job ran while the shell thread was busy");
        assert_eq!(name.as_deref(), Some("rf-menu-sta"));
    }

    #[test]
    fn a_drag_does_not_wait_for_the_work_of_the_shell_thread() {
        // the shell thread is busy for a long while (a slow property handler, a menu being built)
        super::run(|_| std::thread::sleep(Duration::from_millis(1500)));
        let (tx, rx) = std::sync::mpsc::channel();
        super::run_drag(move |owner| {
            let (mut kind, mut qualifier) = Default::default();
            let apartment = unsafe {
                windows::Win32::System::Com::CoGetApartmentType(&mut kind, &mut qualifier)
            }
            .map(|()| kind);
            let name = std::thread::current().name().map(str::to_string);
            let _ = tx.send((owner.0 as isize, apartment, name));
        });
        let (owner, apartment, name) = rx
            .recv_timeout(Duration::from_millis(700))
            .expect("the drag's job ran while the shell thread was busy");
        assert_ne!(owner, 0, "it has an owner window of its own");
        // (a single-threaded apartment, as OLE's drag needs. The first one made in a process is its "main" one: which thread that is
        // depends on the order the tests of a full run start in)
        let apartment = apartment.ok();
        use windows::Win32::System::Com::{APTTYPE_MAINSTA, APTTYPE_STA};
        assert!(
            apartment == Some(APTTYPE_STA) || apartment == Some(APTTYPE_MAINSTA),
            "{apartment:?}"
        );
        assert_eq!(name.as_deref(), Some("rf-drag-sta"));
        // a second job finds the same thread, and a job of the shell thread still runs on its own
        let (tx, rx) = std::sync::mpsc::channel();
        super::run_drag(move |_| {
            let _ = tx.send(std::thread::current().name().map(str::to_string));
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap().as_deref(),
            Some("rf-drag-sta")
        );
        assert_eq!(
            super::call(Duration::from_secs(10), || std::thread::current()
                .name()
                .map(str::to_string)),
            Some(Some("rf-shell-sta".to_string()))
        );
    }

    #[test]
    fn a_preview_job_does_not_wait_for_the_shell_thread() {
        super::run(|_| std::thread::sleep(Duration::from_millis(1200)));
        let (tx, rx) = std::sync::mpsc::channel();
        super::run_preview(move |owner| {
            let (mut kind, mut qualifier) = Default::default();
            let apartment = unsafe {
                windows::Win32::System::Com::CoGetApartmentType(&mut kind, &mut qualifier)
            }
            .map(|()| kind);
            let name = std::thread::current().name().map(str::to_string);
            let _ = tx.send((owner.0 as isize, apartment.ok(), name));
        });
        let (owner, apartment, name) = rx
            .recv_timeout(Duration::from_millis(700))
            .expect("preview job ran while shell thread was busy");
        assert_ne!(owner, 0);
        use windows::Win32::System::Com::{APTTYPE_MAINSTA, APTTYPE_STA};
        assert!(
            apartment == Some(APTTYPE_STA) || apartment == Some(APTTYPE_MAINSTA),
            "{apartment:?}"
        );
        assert_eq!(name.as_deref(), Some("rf-preview-sta"));
    }

    #[test]
    fn a_call_that_takes_too_long_gives_none_and_the_thread_lives_on() {
        let slow = super::call(Duration::from_millis(30), || {
            std::thread::sleep(Duration::from_millis(300))
        });
        assert_eq!(slow, None);
        // the slow job ends; the next call is answered
        assert_eq!(super::call(Duration::from_secs(10), || 1), Some(1));
    }
}
