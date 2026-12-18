#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Err(e) = rf_win::dll_guard::harden_process_checked() {
        eprintln!("rustyfiles: fatal DLL search-order hardening failure: {e}");
        std::process::exit(1);
    }
    rf_app::main();
}
