//! Shutdown/logoff journal flush protection (`WM_QUERYENDSESSION` + `ShutdownBlockReasonCreate`).
//!
//! Uses direct Win32 `user32.dll` declarations so `Cargo.lock` remains untouched under
//! `--locked --offline`.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

static FLUSHER: OnceLock<Mutex<Option<Box<dyn Fn() + Send + Sync>>>> = OnceLock::new();
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static LAST_MAIN_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Returns the most recently hooked main window HWND (or `0` when none is registered).
pub fn last_window_hwnd() -> isize {
    LAST_MAIN_HWND.load(Ordering::Acquire)
}

/// Registers a callback invoked during `WM_QUERYENDSESSION` / `WM_ENDSESSION` to flush
/// settings and active recovery journals cleanly before process termination.
pub fn set_flush_callback(cb: impl Fn() + Send + Sync + 'static) {
    let slot = FLUSHER.get_or_init(|| Mutex::new(None));
    *slot.lock() = Some(Box::new(cb));
}

/// Returns true once a session-end flush has begun.
pub fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::Acquire)
}

/// Flushes registered state/journal callbacks synchronously and records shutdown state.
pub fn flush_for_shutdown() {
    SHUTTING_DOWN.store(true, Ordering::Release);
    if let Some(slot) = FLUSHER.get() {
        let guard = slot.lock();
        if let Some(cb) = guard.as_ref() {
            cb();
        }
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

/// Installs a `WM_QUERYENDSESSION` / `WM_ENDSESSION` WndProc hook on `hwnd_raw` to flush active
/// recovery journals and settings synchronously before Windows ends the session.
pub fn install_window_hook(hwnd_raw: isize) {
    if hwnd_raw != 0 {
        LAST_MAIN_HWND.store(hwnd_raw, Ordering::Release);
    }
    #[cfg(windows)]
    win32::install_hook(hwnd_raw);
    #[cfg(not(windows))]
    let _ = hwnd_raw;
}

/// RAII guard that registers a Windows shutdown block reason while critical recovery journals or
/// active transfers are flushed, and clears it automatically on drop.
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
    use std::sync::Arc;

    #[test]
    fn flush_for_shutdown_invokes_registered_callback() {
        let hit = Arc::new(AtomicBool::new(false));
        let hit_cb = hit.clone();
        set_flush_callback(move || {
            hit_cb.store(true, Ordering::SeqCst);
        });
        flush_for_shutdown();
        assert!(hit.load(Ordering::SeqCst));
        assert!(is_shutting_down());
    }
}
