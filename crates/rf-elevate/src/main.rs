//! `rustyfiles-elevated`: see the crate's comment. No window, no console: it is started by Windows' prompt (install, uninstall) or by
//! the scheduled task (serve).
#![windows_subsystem = "windows"]

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetDefaultDllDirectories(directory_flags: u32) -> i32;
    fn SetDllDirectoryW(path_name: *const u16) -> i32;
}

#[cfg(windows)]
fn harden_dll_policy() -> bool {
    const EMPTY: [u16; 1] = [0];
    unsafe {
        SetDllDirectoryW(EMPTY.as_ptr()) != 0 && SetDefaultDllDirectories(0x0000_0800) != 0 // LOAD_LIBRARY_SEARCH_SYSTEM32
    }
}

fn main() {
    #[cfg(windows)]
    if !harden_dll_policy() {
        std::process::exit(rf_elevate::exit::FAILED as i32);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match rf_elevate::parse_args(&args) {
        None => rf_elevate::exit::BAD_ARGS,
        #[cfg(windows)]
        Some(rf_elevate::Command::Install { sid }) => rf_elevate::win::install(&sid),
        #[cfg(windows)]
        Some(rf_elevate::Command::Uninstall { sid }) => rf_elevate::win::uninstall(&sid),
        #[cfg(windows)]
        Some(rf_elevate::Command::Serve) => rf_elevate::win::serve(),
        #[cfg(not(windows))]
        Some(_) => rf_elevate::exit::FAILED,
    };
    std::process::exit(code as i32);
}
