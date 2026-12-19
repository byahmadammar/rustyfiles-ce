//! Shutdown/logoff journal flush protection (`WM_QUERYENDSESSION` + `ShutdownBlockReasonCreate`).
//!
//! Uses direct Win32 `user32.dll` declarations so `Cargo.lock` remains untouched under
//! `--locked --offline`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use parking_lot::Mutex;

static FLUSHER: OnceLock<Mutex<Option<Box<dyn Fn() + Send + Sync>>>> = OnceLock::new();
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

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
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn ShutdownBlockReasonCreate(hwnd: HWND, pwsz_reason: PCWSTR) -> i32;
        fn ShutdownBlockReasonDestroy(hwnd: HWND) -> i32;
    }

    pub fn block(hwnd_raw: isize, reason: &str) -> bool {
        let wide: Vec<u16> = reason.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { ShutdownBlockReasonCreate(HWND(hwnd_raw as *mut core::ffi::c_void), PCWSTR(wide.as_ptr())) != 0 }
    }

    pub fn unblock(hwnd_raw: isize) -> bool {
        unsafe { ShutdownBlockReasonDestroy(HWND(hwnd_raw as *mut core::ffi::c_void)) != 0 }
    }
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
