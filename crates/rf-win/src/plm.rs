//! Waking a packaged (Store) app that Windows left suspended, when no Explorer is the shell.
//!
//! WHY (issue 2279: with no Explorer, Windows Settings opened on its splash screen with the gear and stayed there). Windows starts
//! some packaged apps ahead of time and keeps them suspended (prelaunch); Settings is one. Opening such an app hands it to the
//! running, suspended copy, and the process lifetime manager lets it run only once the shell says its window is in use: that is
//! Explorer's part (its window manager tells the lifetime manager). Measured here with no Explorer, Windows 11 26300: Settings'
//! window thread waited in `twinapi_appcore!PsmWaitForAppResume` for good, the activation manager's call never returned (see
//! `activate`), and `IPackageDebugSettings::Resume` on its package made it draw at once.
//!
//! WHAT. After rustyfiles opens a packaged app while Explorer is not the shell, the app's package is resumed a few times over the
//! next seconds (a resume of a package that runs does nothing). With Explorer as the shell nothing is done: Explorer does it.

use std::time::Duration;

/// The package family of Windows Settings (the `ms-settings:` links).
pub const SETTINGS_FAMILY: &str = "windows.immersivecontrolpanel_cw5n1h2txyewy";

/// When the package is resumed after a launch: soon, and again in case the app was only being started at the first time.
const NUDGES: [Duration; 3] = [
    Duration::from_millis(400),
    Duration::from_millis(1200),
    Duration::from_millis(3000),
];

/// The package family of an AppUserModelID (`Family!App`), `None` for an id of an app that is not packaged.
pub fn family_of_aumid(aumid: &str) -> Option<&str> {
    let (family, app) = aumid.split_once('!')?;
    (!family.is_empty() && !app.is_empty() && family.contains('_')).then_some(family)
}

/// The package family a link opens, for the links whose app is known to start suspended.
pub fn family_of_link(link: &str) -> Option<&'static str> {
    let scheme = link.split_once(':')?.0;
    scheme
        .eq_ignore_ascii_case("ms-settings")
        .then_some(SETTINGS_FAMILY)
}

/// After a launch of the app of package `family`: with no Explorer as the shell, its package is resumed on a thread of its own over
/// the next seconds.
pub fn after_launch(family: &str) {
    if crate::shell_switch::explorer_is_shell() {
        return;
    }
    let family = family.to_string();
    let _ = std::thread::Builder::new()
        .name("resume package".into())
        .spawn(move || {
            crate::shell::ensure_com();
            let mut waited = Duration::ZERO;
            for at in NUDGES {
                std::thread::sleep(at.saturating_sub(waited));
                waited = at;
                let n = resume_family(&family);
                log::debug!(
                    "plm: {family} resumed ({n} package(s)) {} ms after its launch",
                    at.as_millis()
                );
            }
        });
}

/// Resumes every installed package of `family`. The number that were resumed.
pub fn resume_family(family: &str) -> usize {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Shell::{IPackageDebugSettings, PackageDebugSettings};
    let Ok(settings) = (unsafe {
        CoCreateInstance::<_, IPackageDebugSettings>(
            &PackageDebugSettings,
            None,
            CLSCTX_INPROC_SERVER,
        )
    }) else {
        return 0;
    };
    crate::dock::iconload::package_full_names(family)
        .iter()
        .filter(|full| {
            let w = crate::wide::wide(full);
            unsafe { settings.Resume(windows::core::PCWSTR(w.as_ptr())) }.is_ok()
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_apps_id_names_its_family_and_a_plain_programs_does_not() {
        assert_eq!(
            family_of_aumid(
                "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel"
            ),
            Some(SETTINGS_FAMILY)
        );
        assert_eq!(
            family_of_aumid("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
            Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe")
        );
        // a desktop program's id (Chrome, a path) has no family
        assert_eq!(family_of_aumid("Chrome"), None);
        assert_eq!(
            family_of_aumid(r"{6D809377-6AF0-444B-8957-A3773F02200E}\app.exe"),
            None
        );
        assert_eq!(family_of_aumid("!App"), None);
    }

    #[test]
    fn only_settings_links_are_known_to_start_suspended() {
        assert_eq!(family_of_link("ms-settings:"), Some(SETTINGS_FAMILY));
        assert_eq!(
            family_of_link("MS-Settings:dateandtime"),
            Some(SETTINGS_FAMILY)
        );
        assert_eq!(family_of_link("ms-photos:viewer"), None);
        assert_eq!(family_of_link(r"C:\Windows\notepad.exe"), None);
        assert_eq!(family_of_link("https://example.com"), None);
    }
}
