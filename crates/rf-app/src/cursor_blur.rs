//! Pointer motion blur, rustyfiles' side: starts the helper `rustyfiles.exe --cursor-blur` (rf_win::cursor_blur, which does the
//! watching and drawing) while the switch is on, tells it the settings, and starts it again if it dies. The design:
//! notes/design/2026-12-13-imlec-bulanikligi.md.
//!
//! WHICH PROCESS. One helper for the session, started by the process that is there the longest: the Dock's (the shell host), which
//! lives while the Dock's switch is on; with the Dock off, the file manager's own process (the first one, not an Open/Save window's,
//! DirectLook's or a preview's). Both see the switch through `Settings::apply_side_effects`, so a change in Settings reaches the
//! helper wherever it is made.
//!
//! THE PIPE. The helper's stdin is ours: one line of settings each time they change, and closing it ends the helper (so it never
//! outlives this process). Its own crash or hang ends only the effect; it is started again after 1 s, 5 s and 30 s, and a fourth
//! crash leaves it off until the next start of rustyfiles.
//!
//! Nothing here runs on the interface thread: `sync` only hands the wish to the supervisor's thread.

use std::io::Write;
use std::process::ChildStdin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use rf_win::cursor_blur::Params;

use crate::settings::Settings;

pub use rf_win::cursor_blur::ARG;

pub fn is_arg(first: Option<&str>) -> bool {
    first == Some(ARG)
}

/// Runs the helper; the exit code of the process.
pub fn run() -> i32 {
    rf_win::cursor_blur::helper_main()
}

/// This process is the file manager's first one, which owns the helper while the Dock is off (set in `main` before the settings load).
pub static MAIN_OWNER: AtomicBool = AtomicBool::new(false);

/// Whether this process owns the helper, for these settings.
fn owner(s: &Settings) -> bool {
    if crate::background::DOCK_PROCESS.load(Ordering::Relaxed) {
        // (the shell's own Dock runs with its switch on whatever the file says: dock::parts::hold_on_as_shell)
        return s.dock_enabled || std::env::var_os(rf_win::shellhost::ready::VAR).is_some();
    }
    MAIN_OWNER.load(Ordering::Relaxed) && !s.dock_enabled
}

/// The settings of the helper, from rustyfiles' settings (clamped to what the helper takes).
pub fn params(s: &Settings) -> Params {
    Params::parse(
        &format!(
            "opacity={} length={} minspeed={} hide={} blur={} shake={}",
            s.cursor_blur_opacity,
            s.cursor_blur_length,
            s.cursor_blur_speed,
            u8::from(s.cursor_blur_hide),
            u8::from(s.cursor_blur),
            u8::from(s.cursor_shake)
        ),
        Params::default(),
    )
}

/// Settings changed (or were loaded): the helper runs with these settings exactly while the switch is on and this process owns it.
pub fn sync(s: &Settings) {
    // (the helper also draws the shaken pointer: it runs for either switch)
    let want = ((s.cursor_blur || s.cursor_shake) && owner(s)).then(|| params(s));
    // (called at every settings change, most of them about something else)
    static LAST: Mutex<Option<Params>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if *last == want {
            return;
        }
        *last = want;
    }
    static TX: OnceLock<Sender<Cmd>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let back = tx.clone();
        let _ = std::thread::Builder::new()
            .name("rf-cursor-blur".into())
            .spawn(move || supervise(rx, back));
        tx
    });
    let _ = tx.send(Cmd::Want(want));
}

enum Cmd {
    /// The helper should run with these settings, or not at all.
    Want(Option<Params>),
    /// Helper number `.0` ended.
    Ended(u64),
}

/// How long after a crash the helper is started again: 1 s, 5 s, 30 s, then never again this session (a helper that keeps dying is
/// broken on this machine; starting it forever would only burn the CPU).
#[derive(Default)]
struct Backoff {
    crashes: usize,
}

impl Backoff {
    const DELAYS: [Duration; 3] = [
        Duration::from_secs(1),
        Duration::from_secs(5),
        Duration::from_secs(30),
    ];

    /// One more crash: when to try again, `None` for never.
    fn crashed(&mut self) -> Option<Duration> {
        let d = Self::DELAYS.get(self.crashes).copied();
        self.crashes += 1;
        d
    }
}

struct Running {
    id: u64,
    stdin: ChildStdin,
}

fn supervise(rx: Receiver<Cmd>, tx: Sender<Cmd>) {
    let mut want: Option<Params> = None;
    let mut running: Option<Running> = None;
    let mut next_id = 0u64;
    let mut backoff = Backoff::default();
    let mut retry_at: Option<Instant> = None;
    loop {
        let cmd = match retry_at {
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            },
            None => match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            },
        };
        match cmd {
            Some(Cmd::Want(w)) => {
                want = w;
                match (want, running.as_mut()) {
                    // off: closing its input ends the helper (its end is not counted as a crash: it is no longer the running one)
                    (None, _) => {
                        running = None;
                        retry_at = None;
                    }
                    // (a write that fails means the helper is gone; its end comes as `Ended`)
                    (Some(p), Some(r)) => {
                        let _ = writeln!(r.stdin, "{}", p.line()).and_then(|_| r.stdin.flush());
                    }
                    (Some(_), None) => {}
                }
            }
            Some(Cmd::Ended(id)) => {
                if running.as_ref().is_some_and(|r| r.id == id) {
                    running = None;
                    if want.is_some() {
                        match backoff.crashed() {
                            Some(d) => {
                                log::warn!(
                                    "cursor blur: the helper ended; starting it again in {} s",
                                    d.as_secs()
                                );
                                retry_at = Some(Instant::now() + d);
                            }
                            None => log::warn!(
                                "cursor blur: the helper keeps ending; it stays off until rustyfiles starts again"
                            ),
                        }
                    }
                }
                continue;
            }
            // the wait after a crash is over
            None => retry_at = None,
        }
        if let Some(p) = want
            && running.is_none()
            && retry_at.is_none()
            && backoff.crashes <= Backoff::DELAYS.len()
        {
            next_id += 1;
            match start(next_id, p, tx.clone()) {
                Ok(r) => running = Some(r),
                Err(e) => {
                    log::warn!("cursor blur: the helper could not start: {e}");
                    if let Some(d) = backoff.crashed() {
                        retry_at = Some(Instant::now() + d);
                    }
                }
            }
        }
    }
}

/// Starts the helper with the settings as its first line; a thread of its own waits for its end.
fn start(id: u64, p: Params, tx: Sender<Cmd>) -> std::io::Result<Running> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = Command::new(std::env::current_exe()?)
        .arg(ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(std::io::Error::other("no pipe"));
    };
    let _ = writeln!(stdin, "{}", p.line()).and_then(|_| stdin.flush());
    std::thread::Builder::new()
        .name("rf-cursor-blur-wait".into())
        .spawn(move || {
            let _ = child.wait();
            // However it ended (killed, crashed, closed), the user's pointers must not stay invisible: the helper's marker says whether it
            // was hiding them (rf_win::cursor_blur::restore_if_hidden).
            rf_win::cursor_blur::restore_if_hidden();
            let _ = tx.send(Cmd::Ended(id));
        })?;
    Ok(Running { id, stdin })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_tries_three_times_then_gives_up() {
        let mut b = Backoff::default();
        assert_eq!(b.crashed(), Some(Duration::from_secs(1)));
        assert_eq!(b.crashed(), Some(Duration::from_secs(5)));
        assert_eq!(b.crashed(), Some(Duration::from_secs(30)));
        assert_eq!(b.crashed(), None);
        assert_eq!(b.crashed(), None);
    }

    #[test]
    fn settings_become_the_helpers_line() {
        let mut s = Settings::default();
        assert!(!s.cursor_blur, "off by default");
        assert_eq!(
            params(&s),
            Params {
                blur: false,
                ..Params::default()
            },
            "the switch off, the rest as the helper's own"
        );
        s.cursor_blur_opacity = 250;
        s.cursor_blur_length = 120;
        s.cursor_blur_speed = 40;
        assert_eq!(
            params(&s).line(),
            "opacity=100 length=120 minspeed=40 hide=1 hidespeed=30 blur=0 shake=0"
        );
        s.cursor_shake = true;
        assert!(params(&s).shake && !params(&s).blur);
        s.cursor_blur_hide = false;
        assert!(!params(&s).hide);
    }
}
