//! rustyfiles is this session's shell, yet no guard runs: the guard is started again.
//!
//! WHY (the user's PC, 2026-12-11, rustyfiles as the shell): applying an update ends every process that runs from the install
//! folder. That is Velopack's rule, and it ends rf-shellguard too, which is the session's shell. Velopack then starts only
//! rustyfiles.exe again, with no argument. The session was left with no shell. The main app saw no dock and started its own
//! beside-Explorer dock. A guard started by hand afterwards had its shell host meet that dock, leave to it twice, and fall back to
//! Explorer with the Shell value deleted. So the process Velopack starts last (this one, the main app) starts the guard again,
//! before it does anything else, and the dock is left to the guard's host (`dock::control::sync_process`).
//! The same holds for any start of the main app while the session has lost its guard.

/// Whether the guard is to be started: the Shell value names this installation's guard, neither Explorer's desktop nor its taskbar
/// runs, and no guard watches the session.
pub fn decide(switch_on: bool, explorer_up: bool, guard_running: bool) -> bool {
    switch_on && !explorer_up && !guard_running
}

/// Checks and, when the session lost its guard, starts it (off the interface thread; a few registry and window reads).
pub fn restart_if_lost() {
    let Some(guard) = std::env::current_exe()
        .ok()
        .and_then(|e| rf_win::shell_switch::guard_next_to(&e))
    else {
        return;
    };
    let switch_on = rf_win::shell_switch::is_on(&guard);
    if !switch_on {
        // the switch was turned off (or the guard fell back to Explorer): the user's own bare-desktop colour goes back
        if let Some(dir) = crate::settings::app_dir()
            && rf_win::desktop_colour::give_back(&dir)
        {
            log::info!(
                "shell: the user's own desktop colour was written back (rustyfiles is not the shell any more)"
            );
        }
        return;
    }
    let explorer_up =
        rf_win::shell_switch::explorer_is_shell() || rf_win::explorer_age_ms().is_some();
    if !decide(
        switch_on,
        explorer_up,
        rf_win::shell_switch::guard_running(),
    ) {
        return;
    }
    match rf_win::shell_switch::start_guard(&guard) {
        Ok(()) => log::warn!(
            "shell: rustyfiles is this session's shell but no guard ran (an update ends it): the guard was started again"
        ),
        Err(e) => log::error!(
            "shell: rustyfiles is this session's shell but no guard runs, and it could not be started: {e}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::decide;

    #[test]
    fn the_guard_is_started_again_only_when_the_session_lost_it() {
        assert!(
            decide(true, false, false),
            "shell mode, no Explorer, no guard: the update ended it"
        );
        assert!(!decide(true, false, true), "the guard runs");
        assert!(
            !decide(true, true, false),
            "the switch is only set for the next sign-in, Explorer is the shell"
        );
        assert!(!decide(false, false, false), "not shell mode");
    }
}
