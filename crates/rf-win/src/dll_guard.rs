//! Process-wide DLL search order hardening against CWD and dynamic-load DLL hijacking.
//!
//! Restricts `/DELAYLOAD` (`crates/rf-app/build.rs` links `delayimp.lib` across 46 Windows system DLLs)
//! and bare-name dynamic `LoadLibrary*` / COM `InprocServer32` relative searches strictly to
//! `%SystemRoot%\System32` (`LOAD_LIBRARY_SEARCH_SYSTEM32`), and removes the current working directory
//! (`SetDllDirectoryW("")`) from legacy search paths.
//!
//! ## Scope & Pre-`main` Loader Limitation
//! - Calling [`harden_process_checked`] as the **first statement** of `main()` (before any helper
//!   argument dispatch, `fp_guard::install`, `ownfolder::leave`, or `installer::startup`) protects
//!   all `/DELAYLOAD` thunks (`__delayLoadHelper2`) and runtime dynamic DLL loads after `main()` starts,
//!   without ever altering any foreign host process's DLL search policy (our COM dialog DLL `rf-dialog`
//!   intentionally uses per-call `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` instead).
//! - Static PE Import Address Table (`IAT`) dependencies resolved by `ntdll` *before* `main()` executes are
//!   governed by the Windows image loader: `KnownDLLs` (`kernel32.dll`, `user32.dll`, `ole32.dll`, `shell32.dll`,
//!   `advapi32.dll`, etc.) always resolve from `System32`, whereas non-`KnownDLLs` static imports still check the
//!   executable's own directory before `System32` (never an unrelated CWD). Portable binaries should therefore
//!   reside in a dedicated folder rather than a shared untrusted drop folder (e.g. `Downloads`).

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{PCWSTR, Result};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetDefaultDllDirectories(directory_flags: u32) -> i32;
    fn SetDllDirectoryW(path_name: *const u16) -> i32;
}

/// Testable core for process DLL search-order hardening: requires BOTH `SetDllDirectoryW("")` and
/// `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` to succeed (return non-zero), surfacing
/// an explicit `std::io::Error` if either Win32 API fails.
pub fn harden_process_with(
    set_dll_dir: impl FnOnce(*const u16) -> i32,
    set_default_dirs: impl FnOnce(u32) -> i32,
) -> std::io::Result<()> {
    const EMPTY: [u16; 1] = [0];
    if set_dll_dir(EMPTY.as_ptr()) == 0 {
        let err = std::io::Error::last_os_error();
        return Err(std::io::Error::new(
            err.kind(),
            format!("SetDllDirectoryW(\"\") failed: {err}"),
        ));
    }
    if set_default_dirs(LOAD_LIBRARY_SEARCH_SYSTEM32.0) == 0 {
        let err = std::io::Error::last_os_error();
        return Err(std::io::Error::new(
            err.kind(),
            format!("SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) failed: {err}"),
        ));
    }
    Ok(())
}

/// Hardens the calling process's default DLL search order and returns an explicit `io::Error`
/// if either `SetDllDirectoryW("")` or `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` fails.
pub fn harden_process_checked() -> std::io::Result<()> {
    harden_process_with(
        |p| unsafe { SetDllDirectoryW(p) },
        |flags| unsafe { SetDefaultDllDirectories(flags) },
    )
}

/// Hardens the calling process's default DLL search order, returning `true` iff both policy calls succeed.
pub fn harden_process() -> bool {
    harden_process_checked().is_ok()
}

/// Alias matching the Stage 1.4 security contract (`harden_process_dll_search_order`).
pub fn harden_process_dll_search_order() -> std::io::Result<()> {
    harden_process_checked()
}

/// Loads a Windows system DLL strictly from `%SystemRoot%\System32`.
pub fn load_system(name: PCWSTR) -> Result<HMODULE> {
    unsafe { LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
}

/// Checks once whether all required Windows Media Foundation DLLs (`mfplat.dll`, `mf.dll`,
/// `mfreadwrite.dll`) are available under `%SystemRoot%\System32` (Codex A13).
/// Returns `false` on Windows N/KN editions lacking the Media Feature Pack so playback degrades gracefully.
pub fn media_foundation_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        for dll in [
            windows::core::w!("mfplat.dll"),
            windows::core::w!("mf.dll"),
            windows::core::w!("mfreadwrite.dll"),
        ] {
            match load_system(dll) {
                Ok(h) if !h.is_invalid() => {
                    let _ = unsafe { windows::Win32::Foundation::FreeLibrary(h) };
                }
                _ => return false,
            }
        }
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::FreeLibrary;
    use windows::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleW, LoadLibraryW,
    };
    use windows::core::w;

    #[test]
    fn policy_failure_is_explicitly_surfaced_when_either_win32_call_fails() {
        let mut second_called = false;
        let err1 = harden_process_with(
            |_| 0,
            |_| {
                second_called = true;
                1
            },
        )
        .expect_err("SetDllDirectoryW failure must return Err");
        assert!(err1.to_string().contains("SetDllDirectoryW"), "{err1}");
        assert!(!second_called, "must fail fast when SetDllDirectoryW fails");

        let err2 = harden_process_with(|_| 1, |_| 0)
            .expect_err("SetDefaultDllDirectories failure must return Err");
        assert!(
            err2.to_string().contains("SetDefaultDllDirectories"),
            "{err2}"
        );

        assert!(harden_process_with(|_| 1, |_| 1).is_ok());
    }

    #[test]
    fn real_cwd_decoy_dll_is_never_loaded_while_legitimate_system_and_media_dlls_work() {
        harden_process_checked().expect("process DLL hardening must succeed on Windows 10/11");

        let dir = std::env::temp_dir().join(format!("rf-dll-decoy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Place TWO real valid PE DLL binaries inside the scratch directory:
        // 1. `rf_cwd_decoy_probe.dll` (a genuine PE DLL copied from System32 under a decoy name)
        // 2. `mscms.dll` (a genuine PE DLL shadowing a real System32 library name)
        // 3. `version.dll` (a genuine PE DLL shadowing one of v1.3.0's 46 `/DELAYLOAD` DLLs)
        let sys_mscms = std::path::Path::new(r"C:\Windows\System32\mscms.dll");
        assert!(
            sys_mscms.is_file(),
            "System32\\mscms.dll fixture source must exist"
        );
        let decoy_unique = dir.join("rf_cwd_decoy_probe.dll");
        let decoy_shadow = dir.join("mscms.dll");
        let decoy_delayload = dir.join("version.dll");
        std::fs::copy(sys_mscms, &decoy_unique).unwrap();
        std::fs::copy(sys_mscms, &decoy_shadow).unwrap();
        std::fs::copy(sys_mscms, &decoy_delayload).unwrap();

        struct CwdRestore(std::path::PathBuf);
        impl Drop for CwdRestore {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let orig_cwd = std::env::current_dir().unwrap();
        let _restore = CwdRestore(orig_cwd);
        std::env::set_current_dir(&dir).unwrap();

        // Prove the benign PE DLL exists right in the current working directory, yet NEITHER
        // `load_system` NOR bare `LoadLibraryW` (nor MSVC `__delayLoadHelper2` `LoadLibraryExW(dll, NULL, 0)`)
        // loads it under the hardened process policy!
        assert!(std::path::Path::new("rf_cwd_decoy_probe.dll").is_file());
        assert!(load_system(w!("rf_cwd_decoy_probe.dll")).is_err());
        assert!(unsafe { LoadLibraryW(w!("rf_cwd_decoy_probe.dll")) }.is_err());
        assert!(
            unsafe { LoadLibraryExW(w!("rf_cwd_decoy_probe.dll"), None, Default::default()) }
                .is_err(),
            "delayload-equivalent LoadLibraryExW(..., 0) must reject CWD decoy DLL"
        );
        assert!(
            unsafe { GetModuleHandleW(w!("rf_cwd_decoy_probe.dll")) }.is_err(),
            "decoy DLL in CWD must never enter the process module list"
        );

        // Shadowed system & `/DELAYLOAD` DLLs (`mscms.dll`, `version.dll` present in CWD) resolve strictly from `C:\Windows\System32\`!
        for (name, expected) in [
            (w!("mscms.dll"), r"C:\Windows\System32\mscms.dll"),
            (w!("version.dll"), r"C:\Windows\System32\version.dll"),
        ] {
            let loaded = unsafe { LoadLibraryExW(name, None, Default::default()) }
                .expect("delayload-equivalent LoadLibraryExW must load System32 DLL");
            let mut path_buf = [0u16; 512];
            let n = unsafe { GetModuleFileNameW(Some(loaded), &mut path_buf) } as usize;
            assert!(n > 0);
            let loaded_path = String::from_utf16_lossy(&path_buf[..n]);
            assert!(
                loaded_path.eq_ignore_ascii_case(expected),
                "expected {expected}, got {loaded_path}"
            );
            let _ = unsafe { FreeLibrary(loaded) };
        }

        // Legitimate COM dialog, shell, and theme system DLLs continue to load cleanly:
        for sys_dll in [w!("comdlg32.dll"), w!("shell32.dll"), w!("uxtheme.dll")] {
            let h = load_system(sys_dll).expect("legitimate System32 feature DLL must load");
            assert!(!h.is_invalid());
            let _ = unsafe { FreeLibrary(h) };
        }
        // Media Foundation is optional on Windows N/KN editions without Media Feature Pack.
        let mf_ok = media_foundation_available();
        if mf_ok {
            let h = load_system(w!("mfplat.dll")).expect("mfplat.dll reported available");
            assert!(!h.is_invalid());
            let _ = unsafe { FreeLibrary(h) };
        }

        drop(_restore);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
