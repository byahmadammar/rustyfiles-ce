//! The shell-mode live wallpaper host (issues #1310, #961, #332): gives live wallpaper apps
//! (Wallpaper Engine, Lively Wallpaper, Welpeper Live, Sucrose, Rainmeter) the `Progman` / `WorkerW` window
//! hierarchy they expect when Explorer is not running, without calling `SetShellWindow`.
//!
//! WHY NOT `SetShellWindow`: rustyfiles' shell mode detection (`shellhost::mode`), `rf-shellguard`,
//! and Explorer recovery rely on `GetShellWindow()` staying null while no Explorer shell owns it.
//! Wallpaper apps discover the desktop layer through `FindWindowW("Progman", ...)` and the
//! `0x052C` ("spawn WorkerW") message rather than `GetShellWindow()`.
//!
//! TWO WINDOWS LAYOUTS:
//! - Windows 11 24H2+ (build >= 26100, Raised Desktop): `Progman` owns a `0x0` `SHELLDLL_DefView`
//!   (containing `0x0` `SysListView32` "FolderView") and, on `0x052C`, a full-virtual-screen child
//!   `WorkerW` placed below `SHELLDLL_DefView`.
//! - Windows 10 and Windows 11 <= 23H2 (build < 26100): `Progman` owns the `0x0` `SHELLDLL_DefView`
//!   and, on `0x052C`, a full-virtual-screen top-level sibling `WorkerW` placed directly behind
//!   `Progman` (with `Progman` using `WS_EX_NOREDIRECTIONBITMAP` so it draws no opaque pixels over
//!   the sibling `WorkerW`).
//!
//! SAFETY AND IDLE COST:
//! - Off by default; while off (or while Explorer already owns `GetShellWindow()` or any foreign
//!   `Progman` exists) no thread and no window exist.
//! - Touches only windows owned by this process; never modifies or messages Explorer's windows.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

use rf_core::desktop::geom::Rect;
use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumChildWindows,
    FindWindowExW, GWL_EXSTYLE, GetClassNameW, GetMessageW, GetShellWindow, GetSystemMetrics,
    GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HWND_BOTTOM, HWND_TOP,
    IsWindow, IsWindowVisible, MA_NOACTIVATE, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SMTO_ABORTIFHUNG,
    SMTO_BLOCK, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageTimeoutW, SetWindowPos, TranslateMessage,
    UnregisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WINDOWPOS, WM_APP, WM_CLOSE, WM_DISPLAYCHANGE,
    WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCDESTROY, WM_WINDOWPOSCHANGING, WNDCLASSEXW, WS_CHILD,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::{BOOL, PCWSTR, w};

/// Windows 11 24H2 (Raised Desktop): the first build where Explorer creates `WorkerW` as a child of
/// `Progman` instead of a top-level sibling behind it.
pub const WIN11_24H2_BUILD: u32 = 26_100;

/// Undocumented Explorer `Progman` message sent by live wallpaper apps to spawn the `WorkerW` layer.
pub const WM_SPAWN_WORKER: u32 = 0x052C;

const WM_RF_SYNC_ZORDER: u32 = WM_APP + 1;
const WM_RF_SYNC_GEOM: u32 = WM_APP + 2;
const WM_RF_SHUTDOWN: u32 = WM_APP + 3;

const CLASS_PROGMAN: PCWSTR = w!("Progman");
const CLASS_WORKERW: PCWSTR = w!("WorkerW");
const CLASS_DEFVIEW: PCWSTR = w!("SHELLDLL_DefView");
const CLASS_LISTVIEW: PCWSTR = w!("SysListView32");
const TITLE_PROGMAN: PCWSTR = w!("Program Manager");
const TITLE_LISTVIEW: PCWSTR = w!("FolderView");

/// Which `Progman` / `WorkerW` hierarchy the host exposes to wallpaper apps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostLayout {
    /// Windows 11 24H2+: `WorkerW` is a child of `Progman`, below `SHELLDLL_DefView`.
    ChildWorkerW,
    /// Windows 10 and Windows 11 <= 23H2: `WorkerW` is a top-level sibling directly behind `Progman`.
    SiblingWorkerW,
}

impl HostLayout {
    fn code(self) -> u8 {
        match self {
            HostLayout::SiblingWorkerW => 0,
            HostLayout::ChildWorkerW => 1,
        }
    }

    fn from_code(c: u8) -> HostLayout {
        if c == 1 {
            HostLayout::ChildWorkerW
        } else {
            HostLayout::SiblingWorkerW
        }
    }
}

/// Parses the major build number from `"26200.9974"` or `"22631"`.
pub fn parse_build_number(build: &str) -> Option<u32> {
    build.trim().split('.').next()?.parse::<u32>().ok()
}

/// Chooses the `WorkerW` layout matching this Windows build.
pub fn layout_for_build(build: Option<u32>) -> HostLayout {
    match build {
        Some(b) if b >= WIN11_24H2_BUILD => HostLayout::ChildWorkerW,
        _ => HostLayout::SiblingWorkerW,
    }
}

/// Whether the shell-mode wallpaper host should be running right now.
/// Never runs while the setting is off, while a shell owns `GetShellWindow()`, or while another
/// process already owns a top-level `Progman`.
pub fn should_run(enabled: bool, has_shell_window: bool, foreign_progman: bool) -> bool {
    enabled && !has_shell_window && !foreign_progman
}

/// Extended style of our `Progman`: tool window, never activates, and no GDI redirection bitmap
/// (matches Windows 11 24H2+ `Progman`, avoids a virtual-screen-sized bitmap, and keeps `Progman`
/// completely transparent over a sibling `WorkerW` on Windows 10 / 11 <= 23H2).
pub fn progman_ex_style() -> u32 {
    WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_NOREDIRECTIONBITMAP.0
}

/// Extended style of our top-level sibling `WorkerW` on Windows 10 / 11 <= 23H2.
pub fn worker_sibling_ex_style() -> u32 {
    WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0
}

/// Geometry of `WorkerW` for a given virtual-screen rectangle: client coordinates inside `Progman`
/// for `ChildWorkerW`, or screen coordinates for `SiblingWorkerW`.
pub fn worker_rect(layout: HostLayout, virtual_screen: Rect) -> Rect {
    match layout {
        HostLayout::ChildWorkerW => {
            Rect::new(0, 0, virtual_screen.width(), virtual_screen.height())
        }
        HostLayout::SiblingWorkerW => virtual_screen,
    }
}

/// Whether another `Progman` window belongs to Windows' `ShellAppRuntime.exe` (started by
/// `rf-shellguard` in shell mode for Store apps, issue #771). Its bare `Progman` has no
/// `SHELLDLL_DefView` and ignores `0x052C`, so our shell-mode host sits directly above it rather
/// than treating it as Explorer.
pub fn is_shell_app_runtime(program: &str) -> bool {
    program.eq_ignore_ascii_case("ShellAppRuntime.exe")
}

/// Pure helper for "place directly above `floor`" (given the neighbour `GetWindow(floor, GW_HWNDPREV)`
/// and whether that neighbour is topmost). Returns `None` when `me` is already directly above `floor`.
pub fn insert_above_floor(floor_prev: Option<(isize, bool)>, me: isize) -> Option<isize> {
    match floor_prev {
        None => Some(HWND_TOP.0 as isize),
        Some((prev, false)) if prev == me => None,
        Some((_, true)) => Some(HWND_TOP.0 as isize),
        Some((prev, false)) => Some(prev),
    }
}

/// `hwndInsertAfter` verdict for our `Progman` in `WM_WINDOWPOSCHANGING`.
/// Returns `None` when `Progman` is already in place (`SWP_NOZORDER`).
///
/// `below_prev`: neighbour directly above the window our `Progman` must stay above (our sibling
/// `WorkerW` on Windows 10 / 11 <= 23H2, or `ShellAppRuntime.exe`'s bare `Progman` when present).
pub fn z_target_progman(
    raised: bool,
    lowest_cover: Option<isize>,
    below_exists: bool,
    below_prev: Option<(isize, bool)>,
    me: isize,
) -> Option<isize> {
    if raised && let Some(cover) = lowest_cover {
        return Some(cover);
    }
    if below_exists {
        return insert_above_floor(below_prev, me);
    }
    Some(HWND_BOTTOM.0 as isize)
}

/// `hwndInsertAfter` verdict for our top-level sibling `WorkerW` on Windows 10 / 11 <= 23H2.
/// Returns `None` when `WorkerW` is already directly above the floor window.
pub fn z_target_sibling_worker(
    raised: bool,
    progman: Option<isize>,
    floor_exists: bool,
    floor_prev: Option<(isize, bool)>,
    me: isize,
) -> Option<isize> {
    if raised && let Some(p) = progman {
        return Some(p);
    }
    if floor_exists {
        return insert_above_floor(floor_prev, me);
    }
    Some(HWND_BOTTOM.0 as isize)
}

/// Whether a monitor's rectangle has an active live wallpaper child window covering it.
/// Counts a visible child window when it overlaps at least half of the monitor's area so tiny 0x0
/// helper windows or borders never replace the user's static wallpaper with a black desktop.
pub fn monitor_has_live_wallpaper(monitor: Rect, child_rects: &[Rect]) -> bool {
    let mon_area = i64::from(monitor.width().max(0)) * i64::from(monitor.height().max(0));
    if mon_area <= 0 {
        return false;
    }
    child_rects.iter().any(|r| {
        let il = monitor.left.max(r.left);
        let it = monitor.top.max(r.top);
        let ir = monitor.right.min(r.right);
        let ib = monitor.bottom.min(r.bottom);
        let overlap = i64::from((ir - il).max(0)) * i64::from((ib - it).max(0));
        overlap * 2 >= mon_area
    })
}

// ---------------------------------------------------------------- runtime state

static PROGMAN_HWND: AtomicIsize = AtomicIsize::new(0);
static WORKER_HWND: AtomicIsize = AtomicIsize::new(0);
/// Incremented whenever a live wallpaper app sends `0x052C` to our shell-mode `Progman`.
static SPAWN_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Optional bare `Progman` owned by `ShellAppRuntime.exe` in shell mode; our host sits directly
/// above it so `FindWindowW("Progman", ...)` finds our `Progman` first and the bare window never
/// obscures the live wallpaper.
static FLOOR_HWND: AtomicIsize = AtomicIsize::new(0);
static LAYOUT_CODE: AtomicU8 = AtomicU8::new(0);
static RAISED: AtomicBool = AtomicBool::new(false);
static RAISED_AFTER: AtomicIsize = AtomicIsize::new(0);

struct HostHandle {
    join: Option<std::thread::JoinHandle<()>>,
}

static HOST: Mutex<Option<HostHandle>> = Mutex::new(None);

fn host_lock() -> std::sync::MutexGuard<'static, Option<HostHandle>> {
    HOST.lock().unwrap_or_else(|p| p.into_inner())
}

/// Our shell-mode `Progman` handle while the host is running, `None` otherwise. Lock-free.
pub fn anchor_hwnd() -> Option<isize> {
    let h = PROGMAN_HWND.load(Ordering::Acquire);
    (h != 0).then_some(h)
}

/// Whether the shell-mode wallpaper host is currently running.
pub fn is_running() -> bool {
    anchor_hwnd().is_some()
}

/// Monotonic counter bumped each time a live wallpaper app sends `0x052C` to our shell-mode `Progman`.
pub fn spawn_epoch() -> u64 {
    SPAWN_EPOCH.load(Ordering::Acquire)
}

/// Screen rectangles of visible live-wallpaper child windows currently hosted inside `WorkerW`
/// or `Progman` (either our shell-mode host, or Explorer's wallpaper `WorkerW` when running beside
/// Explorer). Read-only; returns empty when no live wallpaper window is actively attached.
pub fn active_wallpaper_rects() -> Vec<Rect> {
    if is_running() {
        let mut out = Vec::new();
        let w = WORKER_HWND.load(Ordering::Acquire);
        if w != 0 {
            let wh = HWND(w as *mut _);
            if unsafe { IsWindow(Some(wh)) }.as_bool() {
                collect_visible_child_rects(wh, &mut out);
            }
        }
        // Also scan Progman directly (covers apps that parent straight to Progman, and on Win11
        // 24H2+ covers ChildWorkerW descendants too even if WORKER_HWND wasn't stored yet).
        let p = PROGMAN_HWND.load(Ordering::Acquire);
        if p != 0 && out.is_empty() {
            let ph = HWND(p as *mut _);
            if unsafe { IsWindow(Some(ph)) }.as_bool() {
                collect_visible_child_rects(ph, &mut out);
            }
        }
        return out;
    }
    let mut out = Vec::new();
    if let Some(worker) = explorer_worker_hwnd() {
        collect_visible_child_rects(worker, &mut out);
    }
    // Some wallpaper apps on Windows 11 24H2+ parent their window straight to Explorer's `Progman`
    // instead of its `WorkerW`; without this the cover stays opaque and hides them.
    if out.is_empty() {
        let shell = unsafe { GetShellWindow() };
        if !shell.0.is_null()
            && !is_shell_app_runtime(&crate::shellhost::mode::owner_of(shell.0 as isize).program)
        {
            collect_visible_child_rects(shell, &mut out);
        }
    }
    out
}

fn explorer_worker_hwnd() -> Option<HWND> {
    let shell = unsafe { GetShellWindow() };
    if shell.0.is_null() {
        return None;
    }
    let owner = crate::shellhost::mode::owner_of(shell.0 as isize);
    if is_shell_app_runtime(&owner.program) {
        return None;
    }
    // Windows 11 24H2+: wallpaper WorkerW is a child of Explorer's Progman.
    if let Ok(child_w) = unsafe { FindWindowExW(Some(shell), None, CLASS_WORKERW, PCWSTR::null()) }
        && !child_w.0.is_null()
    {
        return Some(child_w);
    }
    // Windows 10 / 11 <= 23H2: wallpaper WorkerW is the top-level WorkerW directly behind the
    // top-level window carrying SHELLDLL_DefView.
    let anchor = HWND(explorer_desktop_anchor(shell.0 as isize) as *mut _);
    unsafe { FindWindowExW(None, Some(anchor), CLASS_WORKERW, PCWSTR::null()) }
        .ok()
        .filter(|h| !h.0.is_null())
}

fn collect_visible_child_rects(parent: HWND, out: &mut Vec<Rect>) {
    struct Ctx<'a> {
        my_pid: u32,
        parent_pid: u32,
        out: &'a mut Vec<Rect>,
    }
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        // SAFETY: `lp` points to `Ctx` for the duration of `EnumChildWindows`.
        // Do NOT filter with `GetParent(h) == parent`: wallpaper apps like Wallpaper Engine attach
        // `WS_POPUP` windows via `SetParent`, and Win32 `GetParent` returns NULL (the owner) for
        // `WS_POPUP` windows even when they are children of `WorkerW`. `EnumChildWindows` already
        // restricts enumeration strictly to descendants of `parent`.
        let ctx = unsafe { &mut *(lp.0 as *mut Ctx<'_>) };
        if !unsafe { IsWindowVisible(h) }.as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
        if pid == ctx.my_pid || (ctx.parent_pid != 0 && pid == ctx.parent_pid) {
            return BOOL(1);
        }
        let mut class = [0u16; 64];
        let n = unsafe { GetClassNameW(h, &mut class) };
        let cls = String::from_utf16_lossy(&class[..n.max(0) as usize]);
        if cls == "SHELLDLL_DefView" || cls == "SysListView32" {
            return BOOL(1);
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(h, &mut r) }.is_ok() && r.right > r.left && r.bottom > r.top {
            ctx.out.push(Rect::new(r.left, r.top, r.right, r.bottom));
        }
        BOOL(1)
    }
    let mut parent_pid = 0u32;
    unsafe { GetWindowThreadProcessId(parent, Some(&mut parent_pid)) };
    let mut ctx = Ctx {
        my_pid: unsafe { GetCurrentProcessId() },
        parent_pid,
        out,
    };
    unsafe {
        let _ = EnumChildWindows(
            Some(parent),
            Some(each),
            LPARAM(&mut ctx as *mut Ctx<'_> as isize),
        );
    }
}

/// Given Explorer's `GetShellWindow()` handle, returns the top-level desktop window that cover
/// windows must sit directly above. On Windows 11 24H2+ (and Windows 10 without a split desktop),
/// that is `shell_hwnd` itself; on Windows 10 / 11 <= 23H2 after a live wallpaper app splits
/// Explorer's desktop, `SHELLDLL_DefView` lives in a top-level `WorkerW` above the wallpaper's
/// `WorkerW`, so that `WorkerW` is returned instead. Read-only.
pub fn explorer_desktop_anchor(shell_hwnd: isize) -> isize {
    let shell = HWND(shell_hwnd as *mut _);
    if has_child_defview(shell) {
        return shell_hwnd;
    }
    let mut after: Option<HWND> = None;
    for _ in 0..64 {
        let Ok(w) = (unsafe { FindWindowExW(None, after, CLASS_WORKERW, PCWSTR::null()) }) else {
            break;
        };
        if w.0.is_null() {
            break;
        }
        if unsafe { IsWindowVisible(w) }.as_bool() && has_child_defview(w) {
            return w.0 as isize;
        }
        after = Some(w);
    }
    shell_hwnd
}

fn has_child_defview(parent: HWND) -> bool {
    unsafe { FindWindowExW(Some(parent), None, CLASS_DEFVIEW, PCWSTR::null()) }
        .is_ok_and(|h| !h.0.is_null())
}

struct ProgmanScan {
    /// Another real shell's `Progman` (e.g. `explorer.exe`) — blocks our host from starting.
    blocking: Option<(isize, u32, bool, String)>,
    /// `ShellAppRuntime.exe`'s bare `Progman` in shell mode — our host sits directly above it.
    shell_app_runtime: Option<isize>,
}

fn scan_other_progmans() -> ProgmanScan {
    let my_pid = unsafe { GetCurrentProcessId() };
    let mut after: Option<HWND> = None;
    let mut out = ProgmanScan {
        blocking: None,
        shell_app_runtime: None,
    };
    for _ in 0..32 {
        let Ok(w) = (unsafe { FindWindowExW(None, after, CLASS_PROGMAN, PCWSTR::null()) }) else {
            break;
        };
        if w.0.is_null() {
            break;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(w, Some(&mut pid)) };
        if pid != 0 && pid != my_pid {
            let owner = crate::shellhost::mode::owner_of(w.0 as isize);
            if is_shell_app_runtime(&owner.program) {
                if out.shell_app_runtime.is_none() {
                    out.shell_app_runtime = Some(w.0 as isize);
                }
            } else {
                let visible = unsafe { IsWindowVisible(w) }.as_bool();
                out.blocking = Some((w.0 as isize, pid, visible, owner.program));
                break;
            }
        }
        after = Some(w);
    }
    out
}

/// Brings the shell-mode wallpaper host in line with `enabled` and the current shell state.
/// Returns `true` when the host started or stopped during this call.
pub fn sync(enabled: bool) -> bool {
    // Use shellhost::appcmd::shell_now() rather than raw GetShellWindow(): in RustyFiles shell mode
    // rf-shellguard starts ShellAppRuntime.exe (issue #771), which owns GetShellWindow() without
    // being a desktop shell or providing Progman/WorkerW.
    let has_shell =
        crate::shellhost::appcmd::shell_now() != crate::shellhost::appcmd::Shell::Nobody;
    let scan = scan_other_progmans();
    let new_floor = scan.shell_app_runtime.unwrap_or(0);
    let prev_floor = FLOOR_HWND.swap(new_floor, Ordering::AcqRel);
    let want = should_run(enabled, has_shell, scan.blocking.is_some());
    let was = is_running();
    if want {
        ensure_started();
        if was && new_floor != 0 && new_floor != prev_floor {
            let raised = RAISED.load(Ordering::Acquire);
            let after = RAISED_AFTER.load(Ordering::Acquire);
            sync_zorder(raised, (after != 0).then_some(after));
        }
    } else {
        if enabled
            && !has_shell
            && let Some((hwnd, pid, visible, prog)) = scan.blocking
        {
            log::warn!(
                "wallhost: skipping shell-mode host: foreign Progman {hwnd:#x} owned by {prog} (pid {pid}, visible={visible})"
            );
        }
        stop();
    }
    is_running() != was
}

/// Stops the shell-mode wallpaper host and destroys its windows. Safe to call when already stopped.
pub fn stop() {
    let handle = host_lock().take();
    let h = PROGMAN_HWND.swap(0, Ordering::AcqRel);
    WORKER_HWND.store(0, Ordering::Release);
    FLOOR_HWND.store(0, Ordering::Release);
    RAISED.store(false, Ordering::Release);
    RAISED_AFTER.store(0, Ordering::Release);
    if h != 0 {
        let _ = unsafe {
            PostMessageW(
                Some(HWND(h as *mut _)),
                WM_RF_SHUTDOWN,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
    if let Some(mut hh) = handle
        && let Some(join) = hh.join.take()
    {
        let _ = join.join();
    }
}

/// Keeps our `Progman` (and sibling `WorkerW` on Windows 10) directly behind `lowest_cover` while
/// Show Desktop is active, and pinned to `HWND_BOTTOM` otherwise.
pub fn sync_zorder(raised: bool, lowest_cover: Option<isize>) {
    RAISED.store(raised, Ordering::Release);
    RAISED_AFTER.store(lowest_cover.unwrap_or(0), Ordering::Release);
    let h = PROGMAN_HWND.load(Ordering::Acquire);
    if h == 0 {
        return;
    }
    let hwnd = HWND(h as *mut _);
    if !raised {
        // Synchronous (short timeout) when leaving Show Desktop so Progman is already at HWND_BOTTOM
        // before cover windows re-anchor above it.
        let _ = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_RF_SYNC_ZORDER,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                100,
                None,
            )
        };
    } else {
        let _ = unsafe { PostMessageW(Some(hwnd), WM_RF_SYNC_ZORDER, WPARAM(0), LPARAM(0)) };
    }
}

/// Asks the wallpaper host to match the current virtual-screen rectangle after a monitor change.
pub fn sync_geometry() {
    let h = PROGMAN_HWND.load(Ordering::Acquire);
    if h != 0 {
        let _ = unsafe {
            PostMessageW(
                Some(HWND(h as *mut _)),
                WM_RF_SYNC_GEOM,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
}

fn ensure_started() {
    let mut g = host_lock();
    if g.is_some() && is_running() {
        return;
    }
    // Clean up any stale exited handle before starting a new one.
    if let Some(mut stale) = g.take()
        && let Some(join) = stale.join.take()
    {
        let _ = join.join();
    }
    let build = rf_shellguard::winro::build().and_then(|s| parse_build_number(&s));
    let layout = layout_for_build(build);
    LAYOUT_CODE.store(layout.code(), Ordering::Release);

    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<isize, String>>();
    let spawned = std::thread::Builder::new()
        .name("rf-wallhost".into())
        .spawn(move || {
            run_thread(layout, ready_tx);
        });
    match spawned {
        Ok(join) => match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(hwnd)) => {
                log::info!("wallhost: started ({layout:?}, build {build:?}, progman {hwnd:#x})");
                *g = Some(HostHandle { join: Some(join) });
            }
            Ok(Err(why)) => {
                log::warn!("wallhost: could not start: {why}");
                let _ = join.join();
            }
            Err(e) => {
                log::warn!("wallhost: timed out waiting for startup: {e}");
                *g = Some(HostHandle { join: Some(join) });
            }
        },
        Err(e) => {
            log::warn!("wallhost: could not spawn thread: {e}");
        }
    }
}

// ---------------------------------------------------------------- window thread

fn virtual_screen() -> Rect {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32;
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32;
        Rect::from_size(x, y, w, h)
    }
}

unsafe extern "system" fn def_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn current_hinstance() -> HINSTANCE {
    unsafe {
        GetModuleHandleW(None)
            .map(|m| HINSTANCE(m.0))
            .unwrap_or_default()
    }
}

unsafe fn register_class(
    hinst: HINSTANCE,
    name: PCWSTR,
    proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
) -> Result<(), String> {
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(proc),
        hInstance: hinst,
        lpszClassName: name,
        ..Default::default()
    };
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_CLASS_ALREADY_EXISTS {
            return Err(format!("RegisterClassExW failed ({err:?})"));
        }
    }
    Ok(())
}

fn run_thread(layout: HostLayout, ready_tx: std::sync::mpsc::Sender<Result<isize, String>>) {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let hinst = current_hinstance();
    if let Err(e) = unsafe {
        register_class(hinst, CLASS_PROGMAN, progman_proc)
            .and_then(|()| register_class(hinst, CLASS_WORKERW, worker_proc))
            .and_then(|()| register_class(hinst, CLASS_DEFVIEW, def_proc))
    } {
        let _ = ready_tx.send(Err(e));
        return;
    }

    let vs = virtual_screen();
    let progman = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(progman_ex_style()),
            CLASS_PROGMAN,
            TITLE_PROGMAN,
            WINDOW_STYLE(WS_POPUP.0 | WS_CLIPSIBLINGS.0 | WS_CLIPCHILDREN.0),
            vs.left,
            vs.top,
            vs.width().max(1),
            vs.height().max(1),
            None,
            None,
            Some(hinst),
            None,
        )
    };
    let progman = match progman {
        Ok(h) if !h.0.is_null() => h,
        Ok(_) => {
            let _ = ready_tx.send(Err("CreateWindowExW(Progman) returned null".into()));
            return;
        }
        Err(e) => {
            let _ = ready_tx.send(Err(format!("CreateWindowExW(Progman): {e}")));
            return;
        }
    };

    // 0x0 SHELLDLL_DefView -> 0x0 SysListView32 ("FolderView") matches Explorer's discovery tree
    // without blocking any pixels or showing duplicate icons.
    let defview = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_DEFVIEW,
            PCWSTR::null(),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0),
            0,
            0,
            0,
            0,
            Some(progman),
            None,
            Some(hinst),
            None,
        )
    };
    if let Ok(dv) = defview
        && !dv.0.is_null()
    {
        let lv = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CLASS_LISTVIEW,
                TITLE_LISTVIEW,
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0),
                0,
                0,
                0,
                0,
                Some(dv),
                None,
                Some(hinst),
                None,
            )
        };
        if lv.is_err() {
            // If comctl32 has not registered SysListView32 in this process yet, register a
            // process-local placeholder class so wallpaper apps still find the expected child.
            let _ = unsafe { register_class(hinst, CLASS_LISTVIEW, def_proc) };
            let _ = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    CLASS_LISTVIEW,
                    TITLE_LISTVIEW,
                    WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0),
                    0,
                    0,
                    0,
                    0,
                    Some(dv),
                    None,
                    Some(hinst),
                    None,
                )
            };
        }
    }

    PROGMAN_HWND.store(progman.0 as isize, Ordering::Release);
    unsafe {
        // HWND_TOP is rewritten by progman_proc's WM_WINDOWPOSCHANGING into either directly above
        // ShellAppRuntime.exe's bare Progman (so FindWindowW("Progman") finds ours first) or HWND_BOTTOM.
        let _ = SetWindowPos(
            progman,
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        );
    }
    let _ = ready_tx.send(Ok(progman.0 as isize));
    // Announce the new Progman to already-running live wallpaper apps (Wallpaper Engine, Lively,
    // Sucrose, Rainmeter) on a separate thread so this thread enters GetMessageW immediately and
    // answers incoming 0x052C messages without delay.
    #[cfg(not(test))]
    let _ = std::thread::Builder::new()
        .name("rf-wallhost-announce".into())
        .spawn(announce_desktop_ready);

    let mut msg = MSG::default();
    loop {
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if r.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    PROGMAN_HWND.store(0, Ordering::Release);
    let w = WORKER_HWND.swap(0, Ordering::AcqRel);
    unsafe {
        if layout == HostLayout::SiblingWorkerW
            && w != 0
            && IsWindow(Some(HWND(w as *mut _))).as_bool()
        {
            let _ = DestroyWindow(HWND(w as *mut _));
        }
        if IsWindow(Some(progman)).as_bool() {
            let _ = DestroyWindow(progman);
        }
        let _ = UnregisterClassW(CLASS_DEFVIEW, Some(hinst));
        let _ = UnregisterClassW(CLASS_WORKERW, Some(hinst));
        let _ = UnregisterClassW(CLASS_PROGMAN, Some(hinst));
    }
    log::info!("wallhost: stopped");
}

#[cfg(not(test))]
fn announce_desktop_ready() {
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, HWND_MESSAGE, RegisterWindowMessageW, SendNotifyMessageW,
    };
    let tc = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    if tc == 0 {
        return;
    }
    unsafe {
        let _ = SendNotifyMessageW(HWND_BROADCAST, tc, WPARAM(0), LPARAM(0));
    }
    // Some background wallpaper hosts listen for TaskbarCreated on a message-only window
    // (HWND_MESSAGE), which HWND_BROADCAST does not reach (same pattern as trayhost/win.rs).
    let my_pid = unsafe { GetCurrentProcessId() };
    let mut after: Option<HWND> = None;
    for _ in 0..4096 {
        let Ok(h) =
            (unsafe { FindWindowExW(Some(HWND_MESSAGE), after, PCWSTR::null(), PCWSTR::null()) })
        else {
            break;
        };
        if h.0.is_null() {
            break;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
        if pid != 0 && pid != my_pid {
            let _ = unsafe { SendNotifyMessageW(h, tc, WPARAM(0), LPARAM(0)) };
        }
        after = Some(h);
    }
}

fn ensure_worker(progman: HWND, layout: HostLayout) {
    SPAWN_EPOCH.fetch_add(1, Ordering::AcqRel);
    let existing = WORKER_HWND.load(Ordering::Acquire);
    if existing != 0 && unsafe { IsWindow(Some(HWND(existing as *mut _))) }.as_bool() {
        apply_geometry(layout);
        apply_zorder(layout);
        return;
    }
    let hinst = current_hinstance();
    let wr = worker_rect(layout, virtual_screen());
    let created = match layout {
        HostLayout::ChildWorkerW => unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CLASS_WORKERW,
                PCWSTR::null(),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_CLIPSIBLINGS.0 | WS_CLIPCHILDREN.0),
                wr.left,
                wr.top,
                wr.width().max(1),
                wr.height().max(1),
                Some(progman),
                None,
                Some(hinst),
                None,
            )
        },
        HostLayout::SiblingWorkerW => unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(worker_sibling_ex_style()),
                CLASS_WORKERW,
                PCWSTR::null(),
                WINDOW_STYLE(WS_POPUP.0 | WS_CLIPSIBLINGS.0 | WS_CLIPCHILDREN.0),
                wr.left,
                wr.top,
                wr.width().max(1),
                wr.height().max(1),
                None,
                None,
                Some(hinst),
                None,
            )
        },
    };
    let Ok(worker) = created else {
        log::warn!("wallhost: failed to create WorkerW ({layout:?})");
        return;
    };
    if worker.0.is_null() {
        return;
    }
    WORKER_HWND.store(worker.0 as isize, Ordering::Release);
    match layout {
        HostLayout::ChildWorkerW => unsafe {
            // Keep child WorkerW below SHELLDLL_DefView inside Progman, matching Win11 24H2+.
            let _ = SetWindowPos(
                worker,
                Some(HWND_BOTTOM),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        },
        HostLayout::SiblingWorkerW => unsafe {
            let _ = SetWindowPos(
                worker,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            );
            apply_zorder(layout);
        },
    }
    log::info!(
        "wallhost: spawned WorkerW {:#x} ({layout:?}, {}x{})",
        worker.0 as isize,
        wr.width(),
        wr.height()
    );
}

fn apply_geometry(layout: HostLayout) {
    let vs = virtual_screen();
    let p = PROGMAN_HWND.load(Ordering::Acquire);
    if p != 0 {
        unsafe {
            let _ = SetWindowPos(
                HWND(p as *mut _),
                None,
                vs.left,
                vs.top,
                vs.width().max(1),
                vs.height().max(1),
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }
    let w = WORKER_HWND.load(Ordering::Acquire);
    if w != 0 {
        let wr = worker_rect(layout, vs);
        unsafe {
            let _ = SetWindowPos(
                HWND(w as *mut _),
                None,
                wr.left,
                wr.top,
                wr.width().max(1),
                wr.height().max(1),
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }
}

fn live_floor() -> Option<isize> {
    let f = FLOOR_HWND.load(Ordering::Acquire);
    (f != 0 && unsafe { IsWindow(Some(HWND(f as *mut _))) }.as_bool()).then_some(f)
}

fn prev_of(target: isize) -> Option<(isize, bool)> {
    let prev = unsafe {
        GetWindow(
            HWND(target as *mut _),
            windows::Win32::UI::WindowsAndMessaging::GW_HWNDPREV,
        )
    }
    .ok()
    .filter(|h| !h.0.is_null())?;
    let topmost = unsafe { GetWindowLongPtrW(prev, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 };
    Some((prev.0 as isize, topmost))
}

fn apply_zorder(layout: HostLayout) {
    let p = PROGMAN_HWND.load(Ordering::Acquire);
    if p == 0 {
        return;
    }
    let progman = HWND(p as *mut _);
    let raised = RAISED.load(Ordering::Acquire);
    let w = WORKER_HWND.load(Ordering::Acquire);
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;

    if raised {
        let after = RAISED_AFTER.load(Ordering::Acquire);
        if after != 0 {
            unsafe {
                let _ = SetWindowPos(progman, Some(HWND(after as *mut _)), 0, 0, 0, 0, flags);
                if layout == HostLayout::SiblingWorkerW && w != 0 {
                    let _ = SetWindowPos(HWND(w as *mut _), Some(progman), 0, 0, 0, 0, flags);
                }
            }
        }
    } else if layout == HostLayout::SiblingWorkerW && w != 0 {
        unsafe {
            // worker_proc rewrites HWND_TOP into directly above FLOOR_HWND (or HWND_BOTTOM),
            // and progman_proc puts Progman directly above sibling WorkerW.
            let _ = SetWindowPos(HWND(w as *mut _), Some(HWND_TOP), 0, 0, 0, 0, flags);
            let _ = SetWindowPos(progman, Some(HWND_TOP), 0, 0, 0, 0, flags);
        }
    } else {
        unsafe {
            // progman_proc rewrites HWND_TOP into directly above FLOOR_HWND (or HWND_BOTTOM).
            let _ = SetWindowPos(progman, Some(HWND_TOP), 0, 0, 0, 0, flags);
        }
    }
}

unsafe extern "system" fn progman_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let layout = HostLayout::from_code(LAYOUT_CODE.load(Ordering::Acquire));
    match msg {
        WM_SPAWN_WORKER => {
            ensure_worker(hwnd, layout);
            return LRESULT(0);
        }
        WM_DISPLAYCHANGE | WM_RF_SYNC_GEOM => {
            apply_geometry(layout);
            return LRESULT(0);
        }
        WM_RF_SYNC_ZORDER => {
            apply_zorder(layout);
            return LRESULT(0);
        }
        WM_RF_SHUTDOWN => {
            PROGMAN_HWND.store(0, Ordering::Release);
            let w = WORKER_HWND.swap(0, Ordering::AcqRel);
            unsafe {
                if layout == HostLayout::SiblingWorkerW
                    && w != 0
                    && IsWindow(Some(HWND(w as *mut _))).as_bool()
                {
                    let _ = DestroyWindow(HWND(w as *mut _));
                }
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        WM_WINDOWPOSCHANGING => {
            let pos = lp.0 as *mut WINDOWPOS;
            if !pos.is_null() {
                // SAFETY: Windows passes a valid WINDOWPOS pointer for WM_WINDOWPOSCHANGING.
                let pos = unsafe { &mut *pos };
                if pos.flags.0 & (SWP_NOZORDER.0 | SWP_HIDEWINDOW.0) == 0 {
                    let raised = RAISED.load(Ordering::Acquire);
                    let after = RAISED_AFTER.load(Ordering::Acquire);
                    let lowest_cover = (after != 0).then_some(after);
                    let below = if layout == HostLayout::SiblingWorkerW {
                        let w = WORKER_HWND.load(Ordering::Acquire);
                        (w != 0 && unsafe { IsWindow(Some(HWND(w as *mut _))) }.as_bool())
                            .then_some(w)
                            .or_else(live_floor)
                    } else {
                        live_floor()
                    };
                    let below_prev = below.and_then(prev_of);
                    match z_target_progman(
                        raised,
                        lowest_cover,
                        below.is_some(),
                        below_prev,
                        hwnd.0 as isize,
                    ) {
                        None => {
                            pos.flags =
                                windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS(
                                    pos.flags.0 | SWP_NOZORDER.0,
                                )
                        }
                        Some(target) => pos.hwndInsertAfter = HWND(target as *mut _),
                    }
                }
            }
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => return LRESULT(1),
        WM_CLOSE => return LRESULT(0),
        WM_NCDESTROY => {
            PROGMAN_HWND
                .compare_exchange(hwnd.0 as isize, 0, Ordering::AcqRel, Ordering::Acquire)
                .ok();
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

unsafe extern "system" fn worker_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let layout = HostLayout::from_code(LAYOUT_CODE.load(Ordering::Acquire));
    match msg {
        WM_WINDOWPOSCHANGING if layout == HostLayout::SiblingWorkerW => {
            let pos = lp.0 as *mut WINDOWPOS;
            if !pos.is_null() {
                // SAFETY: Windows passes a valid WINDOWPOS pointer for WM_WINDOWPOSCHANGING.
                let pos = unsafe { &mut *pos };
                if pos.flags.0 & (SWP_NOZORDER.0 | SWP_HIDEWINDOW.0) == 0 {
                    let raised = RAISED.load(Ordering::Acquire);
                    let p = PROGMAN_HWND.load(Ordering::Acquire);
                    let floor = live_floor();
                    let floor_prev = floor.and_then(prev_of);
                    match z_target_sibling_worker(
                        raised,
                        (p != 0).then_some(p),
                        floor.is_some(),
                        floor_prev,
                        hwnd.0 as isize,
                    ) {
                        None => {
                            pos.flags =
                                windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS(
                                    pos.flags.0 | SWP_NOZORDER.0,
                                )
                        }
                        Some(target) => pos.hwndInsertAfter = HWND(target as *mut _),
                    }
                }
            }
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => return LRESULT(1),
        WM_CLOSE => return LRESULT(0),
        WM_NCDESTROY => {
            WORKER_HWND
                .compare_exchange(hwnd.0 as isize, 0, Ordering::AcqRel, Ordering::Acquire)
                .ok();
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// The program a running process file belongs to, when it is one of the live wallpaper programs that look for the desktop's `WorkerW`:
/// Wallpaper Engine's player (`wallpaper32.exe`, `wallpaper64.exe`), Lively (its main program and its players all begin with
/// `lively`) and Welpeper Live (its program and its variants begin with `welpeper`). Compared without case; anything else is `None`.
pub fn wallpaper_app_of(exe_name: &str) -> Option<&'static str> {
    let e = exe_name.to_ascii_lowercase();
    if e == "wallpaper32.exe" || e == "wallpaper64.exe" {
        Some("Wallpaper Engine")
    } else if e.starts_with("lively") && e.ends_with(".exe") {
        Some("Lively")
    } else if e.starts_with("welpeper") && e.ends_with(".exe") {
        Some("Welpeper Live")
    } else {
        None
    }
}

/// The first live wallpaper program (see [`wallpaper_app_of`]) running in this session, by a process snapshot (a few ms; not for the
/// UI thread).
pub fn wallpaper_app_running() -> Option<&'static str> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let session = |pid: u32| {
        let mut s = 0u32;
        // SAFETY: `s` is a valid out-pointer.
        unsafe { ProcessIdToSessionId(pid, &mut s) }
            .is_ok()
            .then_some(s)
    };
    let ours = session(unsafe { GetCurrentProcessId() })?;
    let mut found = None;
    // SAFETY: the snapshot handle is used and closed here; `e.dwSize` is set as the API asks.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snap, &mut e).is_ok();
        while more && found.is_none() {
            let len = e
                .szExeFile
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(e.szExeFile.len());
            if let Some(app) = wallpaper_app_of(&String::from_utf16_lossy(&e.szExeFile[..len]))
                && session(e.th32ProcessID) == Some(ours)
            {
                found = Some(app);
            }
            more = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    found
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_live_wallpaper_programs_are_known_by_their_files() {
        assert_eq!(
            super::wallpaper_app_of("wallpaper64.exe"),
            Some("Wallpaper Engine")
        );
        assert_eq!(
            super::wallpaper_app_of("Wallpaper32.EXE"),
            Some("Wallpaper Engine")
        );
        assert_eq!(super::wallpaper_app_of("Lively.exe"), Some("Lively"));
        assert_eq!(
            super::wallpaper_app_of("Lively.PlayerWebView2.exe"),
            Some("Lively")
        );
        assert_eq!(
            super::wallpaper_app_of("WelpeperLive.exe"),
            Some("Welpeper Live")
        );
        assert_eq!(
            super::wallpaper_app_of("welpeper-live.EXE"),
            Some("Welpeper Live")
        );
        // the Steam UI of Wallpaper Engine and unrelated names are not players
        assert_eq!(super::wallpaper_app_of("wallpaperui.exe"), None);
        assert_eq!(super::wallpaper_app_of("wallpaper64.dll"), None);
        assert_eq!(super::wallpaper_app_of("explorer.exe"), None);
    }

    use super::*;

    #[test]
    fn build_number_selects_win11_24h2_child_workerw_or_classic_sibling() {
        assert_eq!(parse_build_number("26200.9974"), Some(26_200));
        assert_eq!(parse_build_number("26100"), Some(26_100));
        assert_eq!(parse_build_number("22631.4602"), Some(22_631));
        assert_eq!(parse_build_number("19045.5011"), Some(19_045));
        assert_eq!(parse_build_number("bad"), None);

        assert_eq!(layout_for_build(Some(26_200)), HostLayout::ChildWorkerW);
        assert_eq!(layout_for_build(Some(26_100)), HostLayout::ChildWorkerW);
        assert_eq!(layout_for_build(Some(26_099)), HostLayout::SiblingWorkerW);
        assert_eq!(layout_for_build(Some(22_631)), HostLayout::SiblingWorkerW);
        assert_eq!(layout_for_build(Some(19_045)), HostLayout::SiblingWorkerW);
        assert_eq!(layout_for_build(None), HostLayout::SiblingWorkerW);
    }

    #[test]
    fn host_runs_only_when_enabled_without_explorer_or_foreign_progman() {
        assert!(should_run(true, false, false));
        assert!(!should_run(false, false, false), "off by default");
        assert!(
            !should_run(true, true, false),
            "Explorer owns GetShellWindow()"
        );
        assert!(
            !should_run(true, false, true),
            "another process owns Progman"
        );
        assert!(!should_run(true, true, true));
    }

    #[test]
    fn worker_geometry_uses_client_coords_for_child_and_screen_coords_for_sibling() {
        let vs = Rect::from_size(-5760, 0, 8320, 2160);
        assert_eq!(
            worker_rect(HostLayout::ChildWorkerW, vs),
            Rect::new(0, 0, 8320, 2160)
        );
        assert_eq!(worker_rect(HostLayout::SiblingWorkerW, vs), vs);
    }

    #[test]
    fn progman_and_sibling_worker_styles_never_activate_and_stay_out_of_alt_tab() {
        let p = progman_ex_style();
        assert_ne!(p & WS_EX_TOOLWINDOW.0, 0);
        assert_ne!(p & WS_EX_NOACTIVATE.0, 0);
        assert_ne!(p & WS_EX_NOREDIRECTIONBITMAP.0, 0);
        let w = worker_sibling_ex_style();
        assert_ne!(w & WS_EX_TOOLWINDOW.0, 0);
        assert_ne!(w & WS_EX_NOACTIVATE.0, 0);
    }

    #[test]
    fn zorder_rules_pin_bottom_normally_and_follow_covers_during_show_desktop() {
        let bottom = HWND_BOTTOM.0 as isize;
        let top = HWND_TOP.0 as isize;
        // Without a floor (bare shell): HWND_BOTTOM normally, behind lowest cover when raised
        assert_eq!(
            z_target_progman(false, Some(99), false, None, 10),
            Some(bottom)
        );
        assert_eq!(z_target_progman(true, Some(99), false, None, 10), Some(99));
        assert_eq!(z_target_progman(true, None, false, None, 10), Some(bottom));

        // Directly above a floor (sibling WorkerW on Win10, or ShellAppRuntime.exe's bare Progman):
        assert_eq!(
            z_target_progman(false, None, true, Some((10, false)), 10),
            None,
            "already right above floor"
        );
        assert_eq!(
            z_target_progman(false, None, true, Some((50, false)), 10),
            Some(50)
        );
        assert_eq!(
            z_target_progman(false, None, true, Some((50, true)), 10),
            Some(top)
        );
        assert_eq!(z_target_progman(false, None, true, None, 10), Some(top));
        assert_eq!(
            z_target_progman(true, Some(99), true, Some((50, false)), 10),
            Some(99)
        );

        assert_eq!(
            z_target_sibling_worker(false, Some(10), false, None, 20),
            Some(bottom)
        );
        assert_eq!(
            z_target_sibling_worker(false, Some(10), true, Some((20, false)), 20),
            None
        );
        assert_eq!(
            z_target_sibling_worker(false, Some(10), true, Some((10, false)), 20),
            Some(10)
        );
        assert_eq!(
            z_target_sibling_worker(true, Some(10), true, Some((50, false)), 20),
            Some(10)
        );
        assert_eq!(
            z_target_sibling_worker(true, None, false, None, 20),
            Some(bottom)
        );

        assert!(is_shell_app_runtime("ShellAppRuntime.exe"));
        assert!(is_shell_app_runtime("shellappruntime.exe"));
        assert!(!is_shell_app_runtime("explorer.exe"));
    }

    #[test]
    fn wallhost_never_calls_set_shell_window_or_modifies_foreign_windows() {
        let src = include_str!("wallhost.rs");
        let code: String = src[..src.find("#[cfg(test)]").expect("tests follow code")]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            "SetShellWindow",
            "SetTaskmanWindow",
            "SetParent",
            "RegSetValue",
            "SystemParametersInfo",
            "TerminateProcess",
        ] {
            assert!(
                !code.contains(forbidden),
                "wallhost.rs must not call {forbidden}"
            );
        }
    }

    #[test]
    fn idle_by_default_and_stop_is_safe_when_not_running() {
        assert!(!is_running());
        assert_eq!(anchor_hwnd(), None);
        stop();
        assert!(!is_running());
    }

    #[test]
    fn monitor_coverage_requires_a_real_live_wallpaper_not_tiny_helpers() {
        let m0 = Rect::new(0, 0, 2560, 1440);
        let m1 = Rect::new(-1920, 0, 0, 1200);
        let m2 = Rect::new(-5760, 0, -1920, 2160);
        assert!(
            !monitor_has_live_wallpaper(m0, &[]),
            "no wallpaper child -> keep static wallpaper"
        );
        assert!(
            !monitor_has_live_wallpaper(m0, &[Rect::new(0, 0, 0, 0)]),
            "0x0 helper ignored"
        );
        assert!(
            !monitor_has_live_wallpaper(m0, &[Rect::new(0, 0, 300, 300)]),
            "small overlay ignored"
        );
        // Wallpaper Engine child on m0 and m1 only: m2 falls back to static wallpaper
        let children = [m0, m1];
        assert!(monitor_has_live_wallpaper(m0, &children));
        assert!(monitor_has_live_wallpaper(m1, &children));
        assert!(!monitor_has_live_wallpaper(m2, &children));
        // Single spanning live wallpaper across all three monitors
        let span = [Rect::new(-5760, 0, 2560, 2160)];
        assert!(monitor_has_live_wallpaper(m0, &span));
        assert!(monitor_has_live_wallpaper(m1, &span));
        assert!(monitor_has_live_wallpaper(m2, &span));
    }

    #[test]
    fn sync_respects_shell_state_and_spawns_workerw_on_0x052c_when_shell_free() {
        let has_shell =
            crate::shellhost::appcmd::shell_now() != crate::shellhost::appcmd::Shell::Nobody;
        let blocking = scan_other_progmans().blocking.is_some();
        if has_shell || blocking {
            // Beside Explorer (or another real shell): must never create a second Progman.
            assert!(!sync(true));
            assert!(!is_running());
            return;
        }
        assert!(
            sync(true),
            "should start when no shell or foreign Progman exists"
        );
        assert!(is_running());
        let progman = anchor_hwnd().expect("Progman handle");
        let ph = HWND(progman as *mut _);
        assert!(has_child_defview(ph), "SHELLDLL_DefView child created");
        let before_epoch = spawn_epoch();
        // Simulate a live wallpaper app sending 0x052C to Progman.
        let _ = unsafe {
            SendMessageTimeoutW(
                ph,
                WM_SPAWN_WORKER,
                WPARAM(0xD),
                LPARAM(0x1),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                1000,
                None,
            )
        };
        assert!(spawn_epoch() > before_epoch, "0x052C bumps spawn_epoch");
        let worker = WORKER_HWND.load(Ordering::Acquire);
        assert_ne!(worker, 0, "WorkerW spawned on 0x052C");
        assert!(unsafe { IsWindow(Some(HWND(worker as *mut _))) }.as_bool());
        assert!(
            active_wallpaper_rects().is_empty(),
            "empty WorkerW reports no live wallpaper yet"
        );
        // Verify reparented WS_POPUP child detection (Wallpaper Engine's WPEDesktopDX11Window uses WS_POPUP + SetParent).
        let prev_dpi =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let popup = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0),
                w!("STATIC"),
                PCWSTR::null(),
                WINDOW_STYLE(WS_POPUP.0 | WS_VISIBLE.0),
                0,
                0,
                800,
                600,
                None,
                None,
                None,
                None,
            )
        }
        .expect("test WS_POPUP window");
        let sp = unsafe {
            windows::Win32::UI::WindowsAndMessaging::SetParent(popup, Some(HWND(worker as *mut _)))
        };
        assert!(
            sp.is_ok(),
            "SetParent of WS_POPUP into WorkerW failed: {sp:?}"
        );
        let mut rects = Vec::new();
        unsafe extern "system" fn collect_all(h: HWND, lp: LPARAM) -> BOOL {
            let out = unsafe { &mut *(lp.0 as *mut Vec<Rect>) };
            if unsafe { IsWindowVisible(h) }.as_bool() {
                let mut r = RECT::default();
                if unsafe { GetWindowRect(h, &mut r) }.is_ok()
                    && r.right > r.left
                    && r.bottom > r.top
                {
                    out.push(Rect::new(r.left, r.top, r.right, r.bottom));
                }
            }
            BOOL(1)
        }
        let _ = unsafe {
            EnumChildWindows(
                Some(HWND(worker as *mut _)),
                Some(collect_all),
                LPARAM(&mut rects as *mut Vec<Rect> as isize),
            )
        };
        assert!(
            !rects.is_empty(),
            "EnumChildWindows must see WS_POPUP reparented into WorkerW"
        );
        let _ = unsafe { DestroyWindow(popup) };
        unsafe {
            let _ = SetThreadDpiAwarenessContext(prev_dpi);
        }
        stop();
        assert!(!is_running());
        assert_eq!(anchor_hwnd(), None);
        assert!(
            !unsafe { IsWindow(Some(ph)) }.as_bool(),
            "Progman destroyed on stop"
        );
    }
}
