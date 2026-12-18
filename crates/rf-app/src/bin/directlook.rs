#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! DirectLook: Hızlı Bakış, rustyfiles'tan ayrı süreç.

fn main() {
    if let Err(e) = rf_win::dll_guard::harden_process_checked() {
        eprintln!("directlook: fatal DLL search-order hardening failure: {e}");
        std::process::exit(1);
    }
    rf_app::look::app::main();
}
