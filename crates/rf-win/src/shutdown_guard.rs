//! Shutdown/logoff journal flush protection (`WM_QUERYENDSESSION` + `ShutdownBlockReasonCreate`).
//!
//! Checkpoint A-v2 / A17 Hardening:
//! - Maintains an active-job sync hook registry (`register_sync_hook` returning RAII [`ActiveSyncGuard`])
//!   so `WM_QUERYENDSESSION` pauses active copy/archive/rename workers before new commit steps and
//!   synchronously flushes every open `.jrn`, `.rnj`, and `.rfpart` handle via `FlushFileBuffers`
//!   (`sync_data()`), alongside `folder_history::flush_now()` and `Settings::save()`.
//! - Handles cancelled session-end (`WM_ENDSESSION` with `wparam == 0`) by clearing shutdown state
//!   and waking paused workers cleanly so transfers resume without hanging.
//! - Uses direct Win32 `user32.dll` declarations so `Cargo.lock` remains untouched under `--locked --offline`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// Bounded Windows shutdown flush budget (leaves headroom under Windows' 5s `WM_QUERYENDSESSION`).
pub const DEFAULT_SHUTDOWN_FLUSH_BUDGET: Duration = Duration::from_millis(3_500);

/// Structured durability report returned by [`flush_for_shutdown_with_deadline`] (A17).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShutdownFlushReport {
    pub active_hooks: usize,
    pub flushed_ok: usize,
    pub lock_timeouts: usize,
    pub sync_failures: usize,
    pub errors: Vec<String>,
}

impl ShutdownFlushReport {
    pub fn all_durable(&self) -> bool {
        self.lock_timeouts == 0 && self.sync_failures == 0 && self.errors.is_empty()
    }
}

type DurableHook = Arc<dyn Fn(Duration) -> Result<(), String> + Send + Sync>;

static FLUSHER: OnceLock<Mutex<Option<Box<dyn Fn() + Send + Sync>>>> = OnceLock::new();
static SYNC_HOOKS: OnceLock<Mutex<HashMap<u64, DurableHook>>> = OnceLock::new();
static NEXT_HOOK_ID: AtomicU64 = AtomicU64::new(1);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static HAS_UNRESOLVED_FLUSH_FAILURE: AtomicBool = AtomicBool::new(false);
static LAST_FLUSH_REPORT: OnceLock<Mutex<ShutdownFlushReport>> = OnceLock::new();
static FLUSH_GATE: OnceLock<(StdMutex<bool>, Condvar)> = OnceLock::new();
static LAST_MAIN_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

fn flush_gate() -> &'static (StdMutex<bool>, Condvar) {
    FLUSH_GATE.get_or_init(|| (StdMutex::new(false), Condvar::new()))
}

fn sync_hooks() -> &'static Mutex<HashMap<u64, DurableHook>> {
    SYNC_HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn last_report_slot() -> &'static Mutex<ShutdownFlushReport> {
    LAST_FLUSH_REPORT.get_or_init(|| Mutex::new(ShutdownFlushReport::default()))
}

/// RAII token removing a registered active-job sync hook when the job/file closes.
pub struct ActiveSyncGuard(u64);

impl Drop for ActiveSyncGuard {
    fn drop(&mut self) {
        sync_hooks().lock().remove(&self.0);
    }
}

/// Registers a durable active `.jrn`, `.rnj`, or `.rfaside` handle sync hook that accepts the
/// remaining bounded lock-wait budget and returns explicit `Result<(), String>` (A17).
pub fn register_durable_sync_hook(
    cb: impl Fn(Duration) -> Result<(), String> + Send + Sync + 'static,
) -> ActiveSyncGuard {
    let id = NEXT_HOOK_ID.fetch_add(1, Ordering::Relaxed);
    sync_hooks().lock().insert(id, Arc::new(cb));
    ActiveSyncGuard(id)
}

/// Legacy compatibility wrapper around [`register_durable_sync_hook`].
pub fn register_sync_hook(cb: impl Fn() + Send + Sync + 'static) -> ActiveSyncGuard {
    register_durable_sync_hook(move |_budget| {
        cb();
        Ok(())
    })
}

/// True when the most recent shutdown flush encountered a busy-lock timeout or sync error.
pub fn has_unresolved_flush_failure() -> bool {
    HAS_UNRESOLVED_FLUSH_FAILURE.load(Ordering::Acquire)
}

/// Returns the structured report from the most recent shutdown flush pass.
pub fn last_flush_report() -> ShutdownFlushReport {
    last_report_slot().lock().clone()
}

/// Returns the most recently hooked main window HWND (or `0` when none is registered).
pub fn last_window_hwnd() -> isize {
    LAST_MAIN_HWND.load(Ordering::Acquire)
}

/// Registers a global callback invoked during `WM_QUERYENDSESSION` / `WM_ENDSESSION` to flush
/// settings and folder history cleanly before process termination.
pub fn set_flush_callback(cb: impl Fn() + Send + Sync + 'static) {
    let slot = FLUSHER.get_or_init(|| Mutex::new(None));
    *slot.lock() = Some(Box::new(cb));
}

/// Returns true once a session-end flush has begun.
pub fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::Acquire)
}

/// Blocks active worker threads from beginning a new file replace/rename step while a
/// `WM_QUERYENDSESSION` flush barrier is active. Returns immediately once flushing completes
/// or if Windows cancels the shutdown (`WM_ENDSESSION(wparam=0)`).
pub fn wait_if_flushing() {
    let (mu, cv) = flush_gate();
    let Ok(mut flushing) = mu.lock() else { return };
    while *flushing {
        flushing = cv.wait(flushing).unwrap_or_else(|e| e.into_inner());
    }
}

/// Flushes every active `.jrn`/`.rnj`/`.rfaside` sync hook and global state callback under a
/// bounded `total_budget` deadline, recording lock timeouts and `FlushFileBuffers` failures honestly
/// instead of silently skipping busy journals (A17).
pub fn flush_for_shutdown_with_deadline(total_budget: Duration) -> ShutdownFlushReport {
    SHUTTING_DOWN.store(true, Ordering::Release);
    struct FlushReset;
    impl Drop for FlushReset {
        fn drop(&mut self) {
            let (mu, cv) = flush_gate();
            if let Ok(mut flushing) = mu.lock() {
                *flushing = false;
                cv.notify_all();
            }
        }
    }
    {
        let (mu, _) = flush_gate();
        if let Ok(mut flushing) = mu.lock() {
            *flushing = true;
        }
    }
    let _reset = FlushReset;
    let deadline = Instant::now() + total_budget;
    let hooks: Vec<DurableHook> = sync_hooks().lock().values().cloned().collect();
    let mut report = ShutdownFlushReport {
        active_hooks: hooks.len(),
        ..Default::default()
    };
    for hook in hooks {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(remaining))) {
            Ok(Ok(())) => report.flushed_ok += 1,
            Ok(Err(msg)) => {
                if msg.to_ascii_lowercase().contains("busy")
                    || msg.to_ascii_lowercase().contains("timeout")
                {
                    report.lock_timeouts += 1;
                } else {
                    report.sync_failures += 1;
                }
                report.errors.push(msg);
            }
            Err(_) => {
                report.sync_failures += 1;
                report
                    .errors
                    .push("shutdown sync hook panicked".to_string());
            }
        }
    }
    if let Some(slot) = FLUSHER.get() {
        let guard = slot.lock();
        if let Some(cb) = guard.as_ref() {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb())).is_err() {
                report.sync_failures += 1;
                report
                    .errors
                    .push("global shutdown flusher panicked".to_string());
            }
        }
    }
    HAS_UNRESOLVED_FLUSH_FAILURE.store(!report.all_durable(), Ordering::Release);
    if !report.all_durable() {
        log::error!(
            "shutdown_guard: incomplete durable flush ({} ok, {} timeouts, {} errors): {:?}",
            report.flushed_ok,
            report.lock_timeouts,
            report.sync_failures,
            report.errors
        );
    }
    *last_report_slot().lock() = report.clone();
    report
}

/// Flushes registered global state callbacks AND every active `.jrn`/`.rnj`/`.rfpart` sync hook
/// synchronously under [`DEFAULT_SHUTDOWN_FLUSH_BUDGET`]. Never panics inside `WndProc`.
pub fn flush_for_shutdown() {
    let _ = flush_for_shutdown_with_deadline(DEFAULT_SHUTDOWN_FLUSH_BUDGET);
}

/// Clears shutdown state when Windows cancels logoff/shutdown (`WM_ENDSESSION` with `wparam == 0`),
/// waking any paused transfer/rename workers cleanly.
pub fn cancel_shutdown_state() {
    SHUTTING_DOWN.store(false, Ordering::Release);
    let (mu, cv) = flush_gate();
    if let Ok(mut flushing) = mu.lock() {
        *flushing = false;
        cv.notify_all();
    }
}

#[cfg(windows)]
mod win32 {
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::OnceLock;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::core::PCWSTR;

    const GWLP_WNDPROC: i32 = -4;
    const WM_QUERYENDSESSION: u32 = 0x0011;
    const WM_ENDSESSION: u32 = 0x0016;
    const WM_NCDESTROY: u32 = 0x0082;

    type WndProc = Option<unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn ShutdownBlockReasonCreate(hwnd: HWND, pwsz_reason: PCWSTR) -> i32;
        fn ShutdownBlockReasonDestroy(hwnd: HWND) -> i32;
        fn SetWindowLongPtrW(hwnd: HWND, index: i32, new_long: isize) -> isize;
        fn CallWindowProcW(
            prev: WndProc,
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT;
    }

    fn prev_procs() -> &'static Mutex<HashMap<isize, isize>> {
        static MAP: OnceLock<Mutex<HashMap<isize, isize>>> = OnceLock::new();
        MAP.get_or_init(|| Mutex::new(HashMap::new()))
    }

    unsafe extern "system" fn hook_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let key = hwnd.0 as isize;
        if msg == WM_QUERYENDSESSION || (msg == WM_ENDSESSION && wparam.0 != 0) {
            let guard =
                super::ShutdownBlockGuard::acquire(key, "Flushing active recovery journals");
            super::flush_for_shutdown();
            drop(guard);
        } else if msg == WM_ENDSESSION && wparam.0 == 0 {
            super::cancel_shutdown_state();
        }
        let prev = prev_procs().lock().get(&key).copied().unwrap_or(0);
        if msg == WM_NCDESTROY {
            prev_procs().lock().remove(&key);
        }
        if prev != 0 {
            let prev_fn: WndProc = unsafe { core::mem::transmute(prev) };
            unsafe { CallWindowProcW(prev_fn, hwnd, msg, wparam, lparam) }
        } else {
            LRESULT(0)
        }
    }

    pub fn install_hook(hwnd_raw: isize) {
        if hwnd_raw == 0 {
            return;
        }
        let mut map = prev_procs().lock();
        if map.contains_key(&hwnd_raw) {
            return;
        }
        let old = unsafe {
            SetWindowLongPtrW(
                HWND(hwnd_raw as *mut core::ffi::c_void),
                GWLP_WNDPROC,
                hook_proc as *const () as isize,
            )
        };
        if old != 0 {
            map.insert(hwnd_raw, old);
        }
    }

    pub fn block(hwnd_raw: isize, reason: &str) -> bool {
        let wide: Vec<u16> = reason.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            ShutdownBlockReasonCreate(
                HWND(hwnd_raw as *mut core::ffi::c_void),
                PCWSTR(wide.as_ptr()),
            ) != 0
        }
    }

    pub fn unblock(hwnd_raw: isize) -> bool {
        unsafe { ShutdownBlockReasonDestroy(HWND(hwnd_raw as *mut core::ffi::c_void)) != 0 }
    }
}

/// Installs a `WM_QUERYENDSESSION` / `WM_ENDSESSION` WndProc hook on `hwnd_raw`.
pub fn install_window_hook(hwnd_raw: isize) {
    if hwnd_raw != 0 {
        LAST_MAIN_HWND.store(hwnd_raw, Ordering::Release);
    }
    #[cfg(windows)]
    win32::install_hook(hwnd_raw);
    #[cfg(not(windows))]
    let _ = hwnd_raw;
}

/// RAII guard registering a Windows shutdown block reason while critical recovery journals flush.
pub struct ShutdownBlockGuard {
    hwnd_raw: isize,
    active: bool,
}

impl ShutdownBlockGuard {
    pub fn acquire(hwnd_raw: isize, reason: &str) -> Self {
        #[cfg(windows)]
        let active = hwnd_raw != 0 && win32::block(hwnd_raw, reason);
        #[cfg(not(windows))]
        let active = {
            let _ = (hwnd_raw, reason);
            false
        };
        Self { hwnd_raw, active }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }
}

impl Drop for ShutdownBlockGuard {
    fn drop(&mut self) {
        if self.active {
            #[cfg(windows)]
            let _ = win32::unblock(self.hwnd_raw);
            self.active = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a17_flush_barrier_runs_active_hooks_handles_panics_and_cancels_cleanly() {
        let global_hit = Arc::new(AtomicBool::new(false));
        let gcb = global_hit.clone();
        set_flush_callback(move || {
            gcb.store(true, Ordering::SeqCst);
        });

        let hook_hit = Arc::new(AtomicBool::new(false));
        let hcb = hook_hit.clone();
        let guard = register_sync_hook(move || {
            hcb.store(true, Ordering::SeqCst);
        });
        let _panic_guard = register_sync_hook(|| {
            panic!("simulated transient handle flush error");
        });

        flush_for_shutdown();
        assert!(global_hit.load(Ordering::SeqCst));
        assert!(
            hook_hit.load(Ordering::SeqCst),
            "active handle sync hook must run synchronously"
        );
        assert!(is_shutting_down());

        // Simulated WM_ENDSESSION(wparam = 0) cancels shutdown cleanly so workers resume.
        cancel_shutdown_state();
        assert!(!is_shutting_down());
        wait_if_flushing();

        // Dropping RAII guard unregisters the sync hook.
        hook_hit.store(false, Ordering::SeqCst);
        drop(guard);
        flush_for_shutdown();
        assert!(!hook_hit.load(Ordering::SeqCst));
        cancel_shutdown_state();
    }
}
