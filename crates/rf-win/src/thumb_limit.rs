//! The shell picture calls that never come back (issue 2193).
//!
//! The shell's picture call has no time limit of its own, and a thumbnail provider that never answers (OneDrive's under a sync
//! root, a share that does not answer) holds the worker thread that called it for good: once every worker is held, no tile and no
//! shortcut icon is made any more. Here the call is made on a thread of its own, so the worker can walk away from it after
//! [`LIMIT`]. The thread itself cannot be stopped, so a root (a drive or a share) with [`STUCK_LIMIT`] calls that were given up on
//! and are still out is not asked again: that keeps the threads that never end few.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a shell picture call may take before the worker gives up waiting for it. Eight seconds: a big picture on a slow share
/// is seconds, a provider that does not answer is forever, and the pool has only a few workers.
pub const LIMIT: Duration = Duration::from_secs(8);

/// How many calls under one root that were given up on may still be out before that root is left alone. Two: one is a slow file,
/// two are a provider that does not answer, and each holds a thread that cannot be stopped. A call that is only running does not
/// count: the workers make several pictures of one drive at once.
pub const STUCK_LIMIT: usize = 2;

/// Why a call gave no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoAnswer {
    /// The call did not come back within the limit; its thread is still out there.
    TooSlow,
    /// The root already had [`STUCK_LIMIT`] calls given up on and still out: this one was not made at all.
    RootLeft,
}

/// The calls that were given up on and have not come back yet, by root.
static STUCK: Mutex<Option<HashMap<PathBuf, usize>>> = Mutex::new(None);

/// Where a call stands. Changed under `STUCK`'s lock only, so a call is counted exactly while it is given up on and still out.
const RUNNING: u8 = 0;
const GIVEN_UP: u8 = 1;
const BACK: u8 = 2;

thread_local! {
    /// Whether the calling thread is in background mode (a pool worker, see `thumbs.rs`). Windows does not hand that to a thread
    /// the thread creates, so the call's own thread has to be told, or the shell's decode (the costly part) ran at normal CPU and
    /// disk priority beside the user's work, whatever the worker was.
    static BACKGROUND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The calling thread is (or is no longer) in background mode: the shell calls it makes through [`run`] follow.
pub fn set_background(on: bool) {
    BACKGROUND.with(|b| b.set(on));
}

fn with_stuck<R>(f: impl FnOnce(&mut HashMap<PathBuf, usize>) -> R) -> R {
    let mut stuck = STUCK.lock().unwrap_or_else(|e| e.into_inner());
    f(stuck.get_or_insert_with(HashMap::new))
}

/// The root a path belongs to: its drive or share (`C:\`, `\\server\share\`).
fn root_of(path: &Path) -> PathBuf {
    path.ancestors().last().unwrap_or(path).to_path_buf()
}

/// Runs `job` (`path`'s shell call) on a thread of its own and waits [`LIMIT`] for it: its answer when it came back in time,
/// [`NoAnswer::TooSlow`] when it did not, [`NoAnswer::RootLeft`] when `path`'s root already has [`STUCK_LIMIT`] calls given up on
/// and still out (then `job` is not run at all).
pub fn run<T: Send + 'static>(
    path: &Path,
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, NoAnswer> {
    run_with(LIMIT, &root_of(path), job)
}

/// [`run`] with a wait of the caller's own.
pub fn run_within<T: Send + 'static>(
    wait: Duration,
    path: &Path,
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, NoAnswer> {
    run_with(wait, &root_of(path), job)
}

fn run_with<T: Send + 'static>(
    wait: Duration,
    root: &Path,
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, NoAnswer> {
    if with_stuck(|stuck| stuck.get(root).is_some_and(|&out| out >= STUCK_LIMIT)) {
        return Err(NoAnswer::RootLeft);
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let state = Arc::new(AtomicU8::new(RUNNING));
    let (thread_root, thread_state) = (root.to_path_buf(), state.clone());
    let background = BACKGROUND.with(|b| b.get());
    let spawned = std::thread::Builder::new()
        .name("rf-thumb-shell".into())
        .spawn(move || {
            if background {
                use windows::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
                    THREAD_PRIORITY_BELOW_NORMAL,
                };
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
            }
            let answer = job();
            // (a call that was given up on frees its root for the next try once it comes back)
            with_stuck(|stuck| {
                if thread_state.swap(BACK, Ordering::SeqCst) == GIVEN_UP
                    && let Some(out) = stuck.get_mut(&thread_root)
                {
                    *out = out.saturating_sub(1);
                }
            });
            let _ = tx.send(answer);
        });
    if spawned.is_err() {
        return Err(NoAnswer::TooSlow);
    }
    match rx.recv_timeout(wait) {
        Ok(answer) => Ok(answer),
        // (the job panicked: its thread is gone, nothing of it is left out)
        Err(RecvTimeoutError::Disconnected) => Err(NoAnswer::TooSlow),
        Err(RecvTimeoutError::Timeout) => {
            let given_up = with_stuck(|stuck| {
                let given_up = state
                    .compare_exchange(RUNNING, GIVEN_UP, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok();
                if given_up {
                    *stuck.entry(root.to_path_buf()).or_insert(0) += 1;
                }
                given_up
            });
            if given_up {
                return Err(NoAnswer::TooSlow);
            }
            // it came back just as the wait ran out: its answer is on its way
            rx.recv().map_err(|_| NoAnswer::TooSlow)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    /// A root of this test's own: the map is shared by every test in this file.
    fn root(name: &str) -> PathBuf {
        PathBuf::from(format!("{}-{name}", std::process::id()))
    }

    /// A provider that never answers must not hold the caller for good, and another root is still answered while it is out
    /// (issue 2193).
    #[test]
    fn a_call_that_never_answers_is_given_up_on_and_another_root_is_answered() {
        let hung = root("never");
        let started = Instant::now();
        let answer = run_with(Duration::from_millis(100), &hung, || {
            std::thread::sleep(Duration::from_secs(3))
        });
        assert_eq!(answer, Err(NoAnswer::TooSlow), "the call was given up on");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "and not waited out: {:?}",
            started.elapsed()
        );
        assert_eq!(
            run_with(Duration::from_millis(100), &root("other"), || 7),
            Ok(7),
            "another root is still asked"
        );
    }

    /// Two calls under one root that never came back: the root is not asked again (each would hold a thread for good).
    #[test]
    fn a_root_with_two_calls_still_out_is_not_asked_again() {
        let stuck = root("two-out");
        for _ in 0..STUCK_LIMIT {
            assert_eq!(
                run_with(Duration::from_millis(100), &stuck, || std::thread::sleep(
                    Duration::from_secs(3)
                )),
                Err(NoAnswer::TooSlow)
            );
        }
        let asked = Arc::new(AtomicBool::new(false));
        let a = asked.clone();
        assert_eq!(
            run_with(Duration::from_millis(100), &stuck, move || a
                .store(true, Ordering::SeqCst)),
            Err(NoAnswer::RootLeft)
        );
        assert!(!asked.load(Ordering::SeqCst), "the root was left alone");
    }

    /// A call that comes back frees its root: three quick calls in a row all run.
    #[test]
    fn a_call_that_answers_frees_its_root() {
        let root = root("answers");
        for i in 0..3 {
            assert_eq!(
                run_with(Duration::from_secs(5), &root, move || i),
                Ok(i),
                "call {i}"
            );
        }
    }

    /// The workers make several pictures of one drive at once: calls that are only running are all made, none is refused.
    #[test]
    fn calls_running_at_once_under_one_root_are_all_made() {
        let root = root("busy");
        let n = 6;
        let barrier = Arc::new(std::sync::Barrier::new(n));
        let calls: Vec<_> = (0..n)
            .map(|i| {
                let (root, barrier) = (root.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    run_with(Duration::from_secs(20), &root, move || {
                        std::thread::sleep(Duration::from_millis(300));
                        i
                    })
                })
            })
            .collect();
        let answers: Vec<_> = calls.into_iter().map(|c| c.join().unwrap()).collect();
        assert_eq!(answers, (0..n).map(Ok).collect::<Vec<_>>());
    }

    /// Calls given up on keep their root from being asked only until they come back.
    #[test]
    fn a_root_is_asked_again_once_its_calls_given_up_on_come_back() {
        let root = root("back");
        for _ in 0..STUCK_LIMIT {
            assert_eq!(
                run_with(Duration::from_millis(50), &root, || std::thread::sleep(
                    Duration::from_secs(2)
                )),
                Err(NoAnswer::TooSlow)
            );
        }
        assert_eq!(
            run_with(Duration::from_millis(50), &root, || ()),
            Err(NoAnswer::RootLeft)
        );
        let started = Instant::now();
        loop {
            match run_with(Duration::from_secs(5), &root, || 7) {
                Ok(v) => break assert_eq!(v, 7),
                Err(NoAnswer::RootLeft) if started.elapsed() < Duration::from_secs(15) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                other => panic!("the root was not asked again: {other:?}"),
            }
        }
    }
}
