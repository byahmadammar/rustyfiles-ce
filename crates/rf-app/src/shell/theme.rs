//! A theme chosen while rustyfiles is the Windows shell gets its wallpaper (issue 905). Windows' theme engine writes `CurrentTheme`
//! and then asks Explorer for the picture; with no Explorer the picture never changed. Here `CurrentTheme` is watched (one registry
//! notification, no polling) and the theme's wallpaper is put on the desktop with `rf_win::desktop::themewall`.
//!
//! Only in a host the guard started as the shell, and only while no Explorer owns the shell window (Explorer does it itself then).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rf_win::desktop::regnotify::{RegWatch, watch_keys_with};
use rf_win::desktop::themewall;
use rf_win::shellhost::ShellMode;

const THEMES: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes";

static WATCH: Mutex<Option<RegWatch>> = Mutex::new(None);

/// Starts the watch for the rest of the process. Call once, in a host the guard started as the shell.
pub fn watch() {
    let last: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(themewall::current_theme()));
    let w = watch_keys_with(
        &[THEMES],
        false,
        Arc::new(move |_| {
            let now = themewall::current_theme();
            {
                let mut seen = last.lock().unwrap_or_else(|e| e.into_inner());
                if now.is_none() || *seen == now {
                    return;
                }
                seen.clone_from(&now);
            }
            if super::live::current() != Some(ShellMode::Shell) {
                return;
            }
            let Some(theme) = now else { return };
            match themewall::apply(&theme) {
                Ok(_) => log::info!("shell: a theme was chosen, its wallpaper is on the desktop"),
                Err(why) => {
                    log::info!("shell: a theme was chosen, its wallpaper was left as it is: {why}")
                }
            }
        }),
    );
    *WATCH.lock().unwrap_or_else(|e| e.into_inner()) = Some(w);
}
