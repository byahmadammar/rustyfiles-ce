//! The portable copy keeps its settings strictly next to itself.
//!
//! When `<root>\.portable` exists beside `<root>\current\rustyfiles.exe`, all runtime state
//! (`settings.toml`, logs, index, thumbnails, recovery journals) lives inside `<root>\data`.
//!
//! Strict Portable Privacy (RustyFiles Community Enhanced):
//! On first launch and subsequent launches, Portable Mode NEVER reads, imports, or copies files
//! from `%APPDATA%\rustyfiles`, `%LOCALAPPDATA%\rustyfiles`, or adjacent sibling `.portable`
//! directories without explicit user action (`Settings › Import`).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The data folder of a portable copy started from `exe`: `<root>\data` when `exe` is in `<root>\current` and `<root>\.portable`
/// exists (`is_file` says whether a path is a file).
pub fn data_dir_for(exe: &Path, is_file: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let current = exe.parent()?;
    if !current
        .file_name()?
        .to_string_lossy()
        .eq_ignore_ascii_case("current")
    {
        return None;
    }
    let root = current.parent()?;
    is_file(&root.join(".portable")).then(|| root.join("data"))
}

/// Initializes `<root>\data` for a portable executable without reading, importing, or modifying
/// `%APPDATA%`, `%LOCALAPPDATA%`, or sibling directories.
pub fn init_data_dir_for(exe: &Path, is_file: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let dir = data_dir_for(exe, is_file)?;
    let _ = std::fs::create_dir_all(&dir);
    Some(dir)
}

/// This program's data folder when it runs as the portable copy (created empty on first launch with zero cross-profile imports),
/// else `None`.
pub fn data_dir() -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        init_data_dir_for(&exe, &|p| p.is_file())
    })
    .clone()
}

/// The portable copy's own launcher: prefers `<root>\rustyfiles.exe` (Velopack stub) and falls
/// back to `<root>\current\rustyfiles-launcher.exe` (CE Portable Beta layout with
/// `Launch_RustyFiles_Portable.cmd`). `None` for an installed copy.
pub fn launcher() -> Option<PathBuf> {
    data_dir()?;
    let exe = std::env::current_exe().ok()?;
    let current = exe.parent()?;
    let stub = current.parent()?.join(exe.file_name()?);
    if stub.is_file() {
        return Some(stub);
    }
    let ce_launcher = current.join("rustyfiles-launcher.exe");
    ce_launcher.is_file().then_some(ce_launcher)
}

/// Gives a window of the portable copy what the taskbar pins: the launcher ([`launcher`]), not the running program.
///
/// WHY (issue 184: "with each update the pinning goes away", on the portable copy). A pinned window is pinned as its program,
/// `current\rustyfiles.exe`; an update replaces `current\`, and Windows drops a pin whose file went away. The installed copy has
/// Velopack's Start menu shortcut, which the taskbar pins instead (same AppUserModelID); the portable copy has none. With the
/// window's relaunch command set to the launcher, the pin is a shortcut to the launcher, which every update keeps.
pub fn mark_window(hwnd: isize, app_id: &str) {
    let Some(stub) = launcher() else { return };
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Storage::EnhancedStorage::{
        PKEY_AppUserModel_ID, PKEY_AppUserModel_RelaunchCommand,
        PKEY_AppUserModel_RelaunchDisplayNameResource, PKEY_AppUserModel_RelaunchIconResource,
    };
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::UI::Shell::PropertiesSystem::{
        IPropertyStore, SHGetPropertyStoreForWindow,
    };
    let command = format!("\"{}\"", stub.display());
    let icon = format!("{},0", exe.display());
    let set = || -> windows::core::Result<()> {
        let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(HWND(hwnd as *mut _))? };
        unsafe {
            store.SetValue(&PKEY_AppUserModel_ID, &PROPVARIANT::from(app_id))?;
            store.SetValue(
                &PKEY_AppUserModel_RelaunchCommand,
                &PROPVARIANT::from(command.as_str()),
            )?;
            store.SetValue(
                &PKEY_AppUserModel_RelaunchDisplayNameResource,
                &PROPVARIANT::from("RustyFiles CE"),
            )?;
            store.SetValue(
                &PKEY_AppUserModel_RelaunchIconResource,
                &PROPVARIANT::from(icon.as_str()),
            )?;
            store.Commit()
        }
    };
    if let Err(e) = set() {
        log::warn!("portable: the window's relaunch command could not be set: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_copy_in_a_portable_folder_has_a_data_folder_of_its_own() {
        let marker = |root: &'static str| move |p: &Path| p == Path::new(root).join(".portable");
        let exe = Path::new(r"E:\Tools\rustyfiles\current\rustyfiles.exe");
        assert_eq!(
            data_dir_for(exe, &marker(r"E:\Tools\rustyfiles")),
            Some(PathBuf::from(r"E:\Tools\rustyfiles\data"))
        );
        assert_eq!(
            data_dir_for(exe, &|_| false),
            None,
            "an installed copy has no .portable beside current"
        );
        assert_eq!(
            data_dir_for(Path::new(r"E:\build\rustyfiles.exe"), &|_| true),
            None,
            "a build is not in current"
        );
    }

    #[test]
    fn first_and_subsequent_launches_never_import_from_appdata_localappdata_or_sibling_portable() {
        let sandbox =
            std::env::temp_dir().join(format!("rf-portable-privacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&sandbox);

        // Synthetic Roaming AppData & LocalAppData profiles with distinctive canary files
        let roaming = sandbox.join("Roaming");
        let local = sandbox.join("Local");
        std::fs::create_dir_all(roaming.join("rustyfiles")).unwrap();
        std::fs::create_dir_all(local.join("rustyfiles")).unwrap();
        std::fs::create_dir_all(local.join("RustyFilesCE").join("dialog")).unwrap();
        std::fs::write(
            roaming.join("rustyfiles").join("settings.toml"),
            b"theme = \"canary_roaming\"\n",
        )
        .unwrap();
        std::fs::write(
            roaming.join("rustyfiles").join("tags.json"),
            b"{\"canary\":\"roaming_tags\"}",
        )
        .unwrap();
        std::fs::write(
            local.join("rustyfiles").join("folder_history.json"),
            b"[\"C:\\\\Canary\\\\Local\"]",
        )
        .unwrap();
        std::fs::write(
            local.join("RustyFilesCE").join("dialog").join("canary.txt"),
            b"canary_dialog",
        )
        .unwrap();

        // Sibling portable copy with canary settings (Scoop-style adjacent directory)
        let parent = sandbox.join("portable_parent");
        let sibling = parent.join("1.2.9-sibling");
        std::fs::create_dir_all(sibling.join("current")).unwrap();
        std::fs::create_dir_all(sibling.join("data")).unwrap();
        std::fs::write(sibling.join(".portable"), b"marker").unwrap();
        std::fs::write(
            sibling.join("data").join("settings.toml"),
            b"theme = \"canary_sibling\"\n",
        )
        .unwrap();

        // Target clean portable copy (first launch: empty/missing data\)
        let app_root = parent.join("1.3.0-clean");
        let exe = app_root.join("current").join("rustyfiles.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(app_root.join(".portable"), b"marker").unwrap();
        std::fs::write(&exe, b"").unwrap();

        let prev_appdata = std::env::var_os("APPDATA");
        let prev_local = std::env::var_os("LOCALAPPDATA");
        // SAFETY: isolated single-threaded portable unit test runner (`--test-threads=1`).
        unsafe {
            std::env::set_var("APPDATA", &roaming);
            std::env::set_var("LOCALAPPDATA", &local);
        }

        // First launch: data\ does not exist yet
        let data1 = init_data_dir_for(&exe, &|p| p.is_file()).expect("portable data dir created");
        assert_eq!(data1, app_root.join("data"));
        assert!(data1.is_dir());
        let first_entries: Vec<_> = std::fs::read_dir(&data1).unwrap().collect();
        assert!(
            first_entries.is_empty(),
            "first launch must never auto-import files into data\\: {first_entries:?}"
        );

        // Write portable-owned settings and simulate subsequent launch
        std::fs::write(data1.join("settings.toml"), b"theme = \"dark\"\n").unwrap();
        let data2 =
            init_data_dir_for(&exe, &|p| p.is_file()).expect("subsequent launch portable data dir");
        assert_eq!(data2, data1);
        assert_eq!(
            std::fs::read_to_string(data2.join("settings.toml")).unwrap(),
            "theme = \"dark\"\n"
        );
        assert!(!data2.join("tags.json").exists());
        assert!(!data2.join("folder_history.json").exists());

        // Verify synthetic Roaming & LocalAppData profiles remain 100% untouched
        assert_eq!(
            std::fs::read_to_string(roaming.join("rustyfiles").join("settings.toml")).unwrap(),
            "theme = \"canary_roaming\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(local.join("rustyfiles").join("folder_history.json")).unwrap(),
            "[\"C:\\\\Canary\\\\Local\"]"
        );
        assert_eq!(
            std::fs::read_to_string(local.join("RustyFilesCE").join("dialog").join("canary.txt"))
                .unwrap(),
            "canary_dialog"
        );

        unsafe {
            match prev_appdata {
                Some(v) => std::env::set_var("APPDATA", v),
                None => std::env::remove_var("APPDATA"),
            }
            match prev_local {
                Some(v) => std::env::set_var("LOCALAPPDATA", v),
                None => std::env::remove_var("LOCALAPPDATA"),
            }
        }
        let _ = std::fs::remove_dir_all(&sandbox);
    }
}
