//! AutoPlay with rustyfiles as the Windows shell (issue 1285): Explorer's prompt for a removable drive does not come without Explorer,
//! so the user's own AutoPlay choice is followed here (`rf_win::autoplay`): nothing when it is off or "Take no action", else the drive
//! opens in a rustyfiles window.
//!
//! Called by the dock for a removable drive that came while it ran (`dock::right`'s look at the drives, every few seconds). Acts only
//! in a host the guard started as the shell, while no Explorer owns the shell window: beside Explorer, Explorer prompts itself.

use rf_win::autoplay::Arrival;
use rf_win::shellhost::ShellMode;

pub fn arrived(letter: char) {
    if std::env::var_os(rf_win::shellhost::ready::VAR).is_none()
        || super::live::current() != Some(ShellMode::Shell)
    {
        return;
    }
    std::thread::spawn(move || match rf_win::autoplay::on_removable_arrival() {
        Arrival::Nothing => {
            log::info!("shell: a removable drive came; AutoPlay says to do nothing")
        }
        Arrival::OpenDrive => {
            log::info!("shell: a removable drive came; it opens (AutoPlay)");
            crate::dock::actions::run_rustyfiles(vec![format!("{letter}:\\")]);
        }
    });
}
