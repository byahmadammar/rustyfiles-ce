//! rustyfiles-launcher: put at the root of the install folder and of the portable zip as `rustyfiles.exe`, in place of Velopack's
//! execution stub. Defender (Trojan:Win32/Wacatac !ml, issues 1200 and 1507) and other engines flag that stub: it is Velopack's
//! prebuilt binary with the app's icon and version written into it while packing, a new unsigned file every release. This one is
//! built from our source and says what it is.
//!
//! It does exactly what Velopack's stub does: start `Update.exe start -- <the arguments it was given>` next to itself, which starts
//! the current version (`current\rustyfiles.exe`), finishing a pending update first. Shortcuts, the Run entry and the folder
//! association point at `current\rustyfiles.exe` itself; this only serves whoever starts the root file (the portable zip, the folder).
//!
//! The release workflow swaps it in through `vpk pack --signTemplate` (scripts/vpk-sign.ps1): every file Velopack would sign passes
//! through that script, and what the script leaves there is what goes into the packages.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::os::windows::process::CommandExt;
use std::process::{Command, ExitCode};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetDefaultDllDirectories(directory_flags: u32) -> i32;
    fn SetDllDirectoryW(path_name: *const u16) -> i32;
}

fn main() -> ExitCode {
    unsafe {
        const EMPTY: [u16; 1] = [0];
        if SetDllDirectoryW(EMPTY.as_ptr()) == 0 || SetDefaultDllDirectories(0x0000_0800) == 0 {
            eprintln!("rustyfiles-launcher: fatal DLL search-order hardening failure");
            return ExitCode::FAILURE;
        }
    }
    let Ok(me) = std::env::current_exe() else {
        return ExitCode::FAILURE;
    };
    let update = me.with_file_name("Update.exe");
    // (no console window for Update.exe: it is a console program)
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let child = if update.is_file() {
        Command::new(&update)
            .arg("start")
            .arg("--")
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
    } else {
        // Portable / Inno Setup CE layouts ship without Velopack Update.exe:
        // prefer `<root>\current\rustyfiles.exe`, then sibling `rustyfiles.exe` (never self-exec).
        let current_target = me
            .parent()
            .map(|d| d.join("current").join("rustyfiles.exe"));
        let sibling_target = me.with_file_name("rustyfiles.exe");
        let target = current_target
            .filter(|p| p.is_file() && p != &me)
            .or_else(|| {
                (sibling_target.is_file() && sibling_target != me).then_some(sibling_target)
            });
        let Some(target) = target else {
            return ExitCode::FAILURE;
        };
        Command::new(&target).args(&args).spawn()
    };
    match child {
        Ok(child) => {
            // the app's window may come to the front: it was the user who started this
            let _ = unsafe {
                windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(child.id())
            };
            ExitCode::SUCCESS
        }
        Err(_) => ExitCode::FAILURE,
    }
}
