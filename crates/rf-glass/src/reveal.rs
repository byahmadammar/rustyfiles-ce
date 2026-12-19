//! Cross-process HyperGlass freeze-and-reveal handshake for Rustyfiles's own screen snip (`Win+Shift+S` / `--snip`) on Windows 10
//! (`CaptureMode::Affinity`).
//!
//! When `Windows.Graphics.Capture` `SetWindowExclusionList` is unavailable (Windows 10), HyperGlass uses DXGI Desktop Duplication with
//! `WDA_EXCLUDEFROMCAPTURE`, which hides glass windows (and registered popups) from GDI `BitBlt` too. Before `capture_screen` grabs
//! the desktop, [`reveal_for_capture`] signals active affinity glass processes via named Win32 events: each engine pauses drawing on
//! its command channel, clears `WDA_EXCLUDEFROMCAPTURE`, and signals its per-process ack event. Dropping [`RevealGuard`] signals the
//! done event so every engine immediately restores `WDA_EXCLUDEFROMCAPTURE`, flushes DWM, and resumes Desktop Duplication.
//!
//! When no snip is running, the watcher thread blocks on `WaitForMultipleObjects(..., INFINITE)` and the glass engine performs zero
//! polling or Win32 syscalls.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcessId, INFINITE, OpenEventW, ReleaseMutex,
    ResetEvent, SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::PCWSTR;

const REVEAL_EVENT: &str = "Local\\rustyfiles.glass.reveal.v1";
const REVEAL_DONE_EVENT: &str = "Local\\rustyfiles.glass.reveal.done.v1";
const REVEAL_LOCK: &str = "Local\\rustyfiles.glass.reveal.lock.v1";
const MAXIMUM_WAIT_OBJECTS: usize = 64;

/// Safety cap for how long an engine stays revealed if the snip process crashes before dropping [`RevealGuard`].
pub(super) const REVEAL_TIMEOUT: Duration = Duration::from_millis(500);

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn ack_event_name(pid: u32) -> Vec<u16> {
    wide_z(&format!("Local\\rustyfiles.glass.revealed.v1.{pid}"))
}

#[derive(Clone, Copy)]
struct RawHandle(isize);

// SAFETY: Win32 kernel event/mutex handles may be waited on, signaled, or closed from another thread while valid.
unsafe impl Send for RawHandle {}
unsafe impl Sync for RawHandle {}

impl RawHandle {
    fn from_handle(h: HANDLE) -> Self {
        Self(h.0 as isize)
    }

    fn as_handle(self) -> HANDLE {
        HANDLE(self.0 as *mut c_void)
    }

    fn close(self) {
        if self.0 != 0 {
            unsafe {
                let _ = CloseHandle(self.as_handle());
            }
        }
    }
}

/// Engine-side state while `CaptureMode::Affinity` is active.
///
/// A watcher thread blocks infinitely on `REVEAL_EVENT` (zero polling while idle) and translates start/done kernel events into
/// `Cmd::RevealStart` / `Cmd::RevealEnd` on the glass engine's command channel, keeping all waiting off the engine's drawing turn.
pub(super) struct AffinityReveal {
    reveal: RawHandle,
    done: RawHandle,
    ack: RawHandle,
    stop: RawHandle,
    watcher: Option<std::thread::JoinHandle<()>>,
}

impl AffinityReveal {
    pub(super) fn start() -> Option<Self> {
        let reveal_name = wide_z(REVEAL_EVENT);
        let done_name = wide_z(REVEAL_DONE_EVENT);
        let ack_name = ack_event_name(unsafe { GetCurrentProcessId() });
        Self::start_with_names(
            &reveal_name,
            &done_name,
            &ack_name,
            REVEAL_TIMEOUT,
            |start| {
                let cmd = if start {
                    super::Cmd::RevealStart
                } else {
                    super::Cmd::RevealEnd
                };
                super::send_if_running(cmd);
            },
        )
    }

    fn start_with_names(
        reveal_name: &[u16],
        done_name: &[u16],
        ack_name: &[u16],
        timeout: Duration,
        on_event: impl Fn(bool) + Send + 'static,
    ) -> Option<Self> {
        let reveal = match unsafe { CreateEventW(None, true, false, PCWSTR(reveal_name.as_ptr())) }
        {
            Ok(h) => RawHandle::from_handle(h),
            Err(e) => {
                log::warn!("glass: cannot create reveal event: {e}");
                return None;
            }
        };
        let done = match unsafe { CreateEventW(None, true, false, PCWSTR(done_name.as_ptr())) } {
            Ok(h) => RawHandle::from_handle(h),
            Err(e) => {
                log::warn!("glass: cannot create reveal done event: {e}");
                reveal.close();
                return None;
            }
        };
        let ack = match unsafe { CreateEventW(None, true, false, PCWSTR(ack_name.as_ptr())) } {
            Ok(h) => RawHandle::from_handle(h),
            Err(e) => {
                log::warn!("glass: cannot create reveal ack event: {e}");
                done.close();
                reveal.close();
                return None;
            }
        };
        let stop = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(h) => RawHandle::from_handle(h),
            Err(e) => {
                log::warn!("glass: cannot create reveal stop event: {e}");
                ack.close();
                done.close();
                reveal.close();
                return None;
            }
        };

        let timeout_ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        let watcher = std::thread::Builder::new()
            .name("rf-glass-reveal-watch".into())
            .spawn(move || {
                let wait_req = [stop.as_handle(), reveal.as_handle()];
                let wait_done = [stop.as_handle(), done.as_handle()];
                loop {
                    let r = unsafe { WaitForMultipleObjects(&wait_req, false, INFINITE) };
                    if r == WAIT_OBJECT_0 || r.0 != WAIT_OBJECT_0.0 + 1 {
                        break;
                    }
                    on_event(true);
                    let fin = unsafe { WaitForMultipleObjects(&wait_done, false, timeout_ms) };
                    if fin == WAIT_OBJECT_0 {
                        on_event(false);
                        break;
                    }
                    if fin.0 != WAIT_OBJECT_0.0 + 1 {
                        // Safety timeout (for example, the snip process crashed before dropping RevealGuard): clear the stuck request.
                        unsafe {
                            let _ = ResetEvent(reveal.as_handle());
                        }
                    }
                    on_event(false);
                }
            })
            .ok()?;

        Some(Self {
            reveal,
            done,
            ack,
            stop,
            watcher: Some(watcher),
        })
    }

    pub(super) fn set_acknowledged(&self, on: bool) {
        unsafe {
            let _ = if on {
                SetEvent(self.ack.as_handle())
            } else {
                ResetEvent(self.ack.as_handle())
            };
        }
    }
}

impl Drop for AffinityReveal {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop.as_handle());
        }
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        unsafe {
            let _ = ResetEvent(self.ack.as_handle());
        }
        self.stop.close();
        self.ack.close();
        self.done.close();
        self.reveal.close();
    }
}

/// Guard returned by [`reveal_for_capture`]. Dropping it ends the reveal and wakes every affinity glass engine to restore
/// `WDA_EXCLUDEFROMCAPTURE`.
pub struct RevealGuard {
    reveal: Option<RawHandle>,
    done: Option<RawHandle>,
    mutex: Option<RawHandle>,
}

impl RevealGuard {
    fn noop() -> Self {
        Self {
            reveal: None,
            done: None,
            mutex: None,
        }
    }
}

impl Drop for RevealGuard {
    fn drop(&mut self) {
        if let Some(reveal) = self.reveal.take() {
            unsafe {
                let _ = ResetEvent(reveal.as_handle());
            }
            reveal.close();
        }
        if let Some(done) = self.done.take() {
            unsafe {
                let _ = SetEvent(done.as_handle());
            }
            done.close();
            super::send_if_running(super::Cmd::RevealEnd);
        }
        if let Some(mutex) = self.mutex.take() {
            unsafe {
                let _ = ReleaseMutex(mutex.as_handle());
            }
            mutex.close();
        }
    }
}

fn open_ack_handles(pids: impl IntoIterator<Item = u32>) -> Vec<RawHandle> {
    let mut out = Vec::new();
    for pid in pids {
        if out.len() >= MAXIMUM_WAIT_OBJECTS {
            break;
        }
        let name = ack_event_name(pid);
        if let Ok(h) =
            unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) }
        {
            out.push(RawHandle::from_handle(h));
        }
    }
    out
}

fn close_handles(handles: Vec<RawHandle>) {
    for h in handles {
        h.close();
    }
}

/// Temporarily freezes active `CaptureMode::Affinity` HyperGlass windows across Rustyfiles processes and lifts
/// `WDA_EXCLUDEFROMCAPTURE` until the returned guard is dropped.
///
/// Returns an immediate no-op guard on Windows 11 (`CaptureMode::Session`) or when no affinity glass windows exist.
pub fn reveal_for_capture() -> RevealGuard {
    let initial_pids = super::crossproc::marked_pids();
    if initial_pids.is_empty() {
        return RevealGuard::noop();
    }
    let probe = open_ack_handles(initial_pids);
    let any_affinity = !probe.is_empty();
    close_handles(probe);
    if !any_affinity {
        return RevealGuard::noop();
    }

    let lock_name = wide_z(REVEAL_LOCK);
    let Ok(mutex_h) = (unsafe { CreateMutexW(None, false, PCWSTR(lock_name.as_ptr())) }) else {
        return RevealGuard::noop();
    };
    let mutex = RawHandle::from_handle(mutex_h);
    let lock_wait = unsafe { WaitForSingleObject(mutex.as_handle(), 500) };
    if lock_wait != WAIT_OBJECT_0 && lock_wait != WAIT_ABANDONED {
        mutex.close();
        return RevealGuard::noop();
    }

    let ack_handles = open_ack_handles(super::crossproc::marked_pids());
    if ack_handles.is_empty() {
        unsafe {
            let _ = ReleaseMutex(mutex.as_handle());
        }
        mutex.close();
        return RevealGuard::noop();
    }

    // Wait briefly only if an ack event is still clearing from a capture milliseconds earlier.
    let settle_start = Instant::now();
    while settle_start.elapsed() < Duration::from_millis(100) {
        let still_set = ack_handles
            .iter()
            .any(|h| unsafe { WaitForSingleObject(h.as_handle(), 0) == WAIT_OBJECT_0 });
        if !still_set {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let done_name = wide_z(REVEAL_DONE_EVENT);
    let Ok(done_h) = (unsafe { CreateEventW(None, true, false, PCWSTR(done_name.as_ptr())) })
    else {
        close_handles(ack_handles);
        unsafe {
            let _ = ReleaseMutex(mutex.as_handle());
        }
        mutex.close();
        return RevealGuard::noop();
    };
    let done = RawHandle::from_handle(done_h);

    let reveal_name = wide_z(REVEAL_EVENT);
    let Ok(reveal_h) = (unsafe { CreateEventW(None, true, false, PCWSTR(reveal_name.as_ptr())) })
    else {
        close_handles(ack_handles);
        done.close();
        unsafe {
            let _ = ReleaseMutex(mutex.as_handle());
        }
        mutex.close();
        return RevealGuard::noop();
    };
    let reveal = RawHandle::from_handle(reveal_h);

    unsafe {
        let _ = ResetEvent(done.as_handle());
    }
    if unsafe { SetEvent(reveal.as_handle()) }.is_err() {
        close_handles(ack_handles);
        reveal.close();
        done.close();
        unsafe {
            let _ = ReleaseMutex(mutex.as_handle());
        }
        mutex.close();
        return RevealGuard::noop();
    }
    super::send_if_running(super::Cmd::RevealStart);

    let raw_acks: Vec<HANDLE> = ack_handles.iter().map(|h| h.as_handle()).collect();
    let _ = unsafe { WaitForMultipleObjects(&raw_acks, true, 250) };
    close_handles(ack_handles);

    unsafe {
        let _ = DwmFlush();
        let _ = DwmFlush();
    }

    RevealGuard {
        reveal: Some(reveal),
        done: Some(done),
        mutex: Some(mutex),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn unique_names(tag: &str) -> (Vec<u16>, Vec<u16>, Vec<u16>) {
        let pid = unsafe { GetCurrentProcessId() };
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(1);
        (
            wide_z(&format!(
                "Local\\rustyfiles.glass.test.{tag}.reveal.{pid}.{suffix}"
            )),
            wide_z(&format!(
                "Local\\rustyfiles.glass.test.{tag}.done.{pid}.{suffix}"
            )),
            wide_z(&format!(
                "Local\\rustyfiles.glass.test.{tag}.ack.{pid}.{suffix}"
            )),
        )
    }

    #[test]
    fn watcher_wakes_on_reveal_and_ends_immediately_on_done() {
        let (reveal_name, done_name, ack_name) = unique_names("ok");
        let (tx, rx) = mpsc::channel();
        let state = AffinityReveal::start_with_names(
            &reveal_name,
            &done_name,
            &ack_name,
            Duration::from_secs(2),
            move |start| {
                let _ = tx.send(start);
            },
        )
        .expect("start affinity reveal");

        // Idle: nothing fires without a reveal event.
        assert!(rx.recv_timeout(Duration::from_millis(40)).is_err());

        let req = RawHandle::from_handle(
            unsafe { CreateEventW(None, true, false, PCWSTR(reveal_name.as_ptr())) }
                .expect("reveal"),
        );
        let done = RawHandle::from_handle(
            unsafe { CreateEventW(None, true, false, PCWSTR(done_name.as_ptr())) }.expect("done"),
        );
        let ack = RawHandle::from_handle(
            unsafe {
                OpenEventW(
                    SYNCHRONIZATION_SYNCHRONIZE,
                    false,
                    PCWSTR(ack_name.as_ptr()),
                )
            }
            .expect("ack"),
        );

        unsafe {
            let _ = ResetEvent(done.as_handle());
            SetEvent(req.as_handle()).expect("signal reveal");
        }
        assert_eq!(rx.recv_timeout(Duration::from_millis(200)), Ok(true));

        state.set_acknowledged(true);
        assert_eq!(
            unsafe { WaitForSingleObject(ack.as_handle(), 100) },
            WAIT_OBJECT_0
        );

        let t0 = Instant::now();
        unsafe {
            ResetEvent(req.as_handle()).expect("reset reveal");
            SetEvent(done.as_handle()).expect("signal done");
        }
        assert_eq!(rx.recv_timeout(Duration::from_millis(200)), Ok(false));
        assert!(
            t0.elapsed() < Duration::from_millis(150),
            "end notification must wake immediately, not wait for timeout"
        );

        state.set_acknowledged(false);
        assert_ne!(
            unsafe { WaitForSingleObject(ack.as_handle(), 0) },
            WAIT_OBJECT_0
        );

        ack.close();
        done.close();
        req.close();
    }

    #[test]
    fn watcher_times_out_and_clears_stuck_request() {
        let (reveal_name, done_name, ack_name) = unique_names("timeout");
        let (tx, rx) = mpsc::channel();
        let _state = AffinityReveal::start_with_names(
            &reveal_name,
            &done_name,
            &ack_name,
            Duration::from_millis(80),
            move |start| {
                let _ = tx.send(start);
            },
        )
        .expect("start affinity reveal");

        let req = RawHandle::from_handle(
            unsafe { CreateEventW(None, true, false, PCWSTR(reveal_name.as_ptr())) }
                .expect("reveal"),
        );
        unsafe {
            SetEvent(req.as_handle()).expect("signal reveal");
        }
        assert_eq!(rx.recv_timeout(Duration::from_millis(200)), Ok(true));
        assert_eq!(rx.recv_timeout(Duration::from_millis(300)), Ok(false));
        assert_ne!(
            unsafe { WaitForSingleObject(req.as_handle(), 0) },
            WAIT_OBJECT_0,
            "timed-out reveal event must be cleared"
        );
        // No second spurious start after timeout cleared the request.
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());

        req.close();
    }

    #[test]
    fn reveal_for_capture_completes_without_blocking() {
        let guard = reveal_for_capture();
        drop(guard);
    }
}
