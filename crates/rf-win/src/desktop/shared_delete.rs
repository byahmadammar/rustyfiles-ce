//! Deleting items of the Public Desktop (`C:\Users\Public\Desktop`), the folder every account on the PC shares. Installers put their
//! shortcuts there, and only an administrator may delete them, so the desktop used to refuse ("Public Desktop and system items are not
//! changed here", reported on Discord on 2026-12-13). Explorer deletes them after Windows' administrator prompt; so does rustyfiles now.
//!
//! The delete runs in a copy of rustyfiles started with Windows' "runas" verb ([`delete_elevated`]): Windows asks the user (UAC), and the
//! elevated copy deletes and ends ([`helper_main`]). The shell's own copy engine is not used: without Explorer (rustyfiles as the shell)
//! it never finishes (see `engine_guard.rs`), and the elevated copy needs nothing of the shell. Because that copy runs with
//! administrator rights, it trusts nothing it is given: it asks Windows itself where the Public Desktop is and deletes only items that
//! lie directly in it ([`is_direct_child`]), without following a link out of it.

use std::path::{Component, Path, PathBuf};

/// The first argument of the elevated copy.
pub const ARG: &str = "--delete-shared-desktop";

/// How an elevated delete ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Every item is gone.
    Done,
    /// The user said no to Windows' question (UAC). Nothing was changed.
    Declined,
    /// The copy could not be started, did not answer in time, or left items.
    Failed,
}

/// `path` is an item directly inside `dir` (one name below it, not `dir` itself, no `..` or `.`). Compared by components and without
/// regard to case, as Windows compares names. Pure.
pub fn is_direct_child(path: &Path, dir: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_start_matches(r"\\?\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    let (p, d) = (norm(path), norm(dir));
    let Some(rest) = p.strip_prefix(&d) else {
        return false;
    };
    let Some(name) = rest.strip_prefix('\\') else {
        return false;
    };
    if name.is_empty() || name.contains('\\') || name == "." || name == ".." {
        return false;
    }
    // (a path that says `..` or `.` anywhere is not taken at all: the comparison above is of text)
    !Path::new(&p)
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
}

/// The command line of the elevated copy: [`ARG`] and every path in quotes. `None` when a path cannot be passed safely (Windows does
/// not allow a quote in a name, so such a path is not a real item). Pure.
pub fn command_line(paths: &[PathBuf]) -> Option<String> {
    let mut line = String::from(ARG);
    for p in paths {
        let s = p.to_string_lossy();
        // (a trailing backslash would escape the closing quote; an item's path never ends with one)
        if s.is_empty() || s.contains('"') || s.ends_with('\\') {
            return None;
        }
        line.push_str(" \"");
        line.push_str(&s);
        line.push('"');
    }
    Some(line)
}

/// Deletes `paths` (items of the Public Desktop) in an elevated copy of this program, after Windows' administrator prompt. Blocks until
/// the copy ends (at most a minute): call it off the interface thread.
#[cfg(windows)]
pub fn delete_elevated(paths: &[PathBuf]) -> Outcome {
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{PCWSTR, w};
    if paths.is_empty() {
        return Outcome::Done;
    }
    let Some(line) = command_line(paths) else {
        return Outcome::Failed;
    };
    let Ok(exe) = std::env::current_exe() else {
        return Outcome::Failed;
    };
    let wide = |s: &str| {
        s.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let (file, args) = (wide(&exe.to_string_lossy()), wide(&line));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        if let Err(e) = ShellExecuteExW(&mut info) {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Outcome::Declined;
            }
            log::warn!("shared desktop: the elevated delete could not start: {e}");
            return Outcome::Failed;
        }
        if info.hProcess.is_invalid() {
            return Outcome::Failed;
        }
        let waited = WaitForSingleObject(info.hProcess, 60_000);
        let mut code = 1u32;
        let ok = waited == WAIT_OBJECT_0
            && GetExitCodeProcess(info.hProcess, &mut code).is_ok()
            && code == 0;
        let _ = CloseHandle(info.hProcess);
        if !ok {
            log::warn!(
                "shared desktop: the elevated delete ended with {code} (wait {})",
                waited.0
            );
        }
        if ok { Outcome::Done } else { Outcome::Failed }
    }
}

/// The elevated copy: `args` are the paths after [`ARG`]. Deletes those that lie directly in the Public Desktop as Windows reports it
/// and refuses the rest. 0 when every path was deleted, 2 when any was refused or left.
#[cfg(windows)]
pub fn helper_main(args: &[String]) -> i32 {
    let Some(public) = super::items::public_desktop_dir() else {
        return 2;
    };
    let mut failed = 0;
    for a in args {
        let p = PathBuf::from(a);
        if !is_direct_child(&p, &public) || delete_one(&p).is_err() {
            failed += 1;
        }
    }
    if failed == 0 { 0 } else { 2 }
}

/// One item: a file (its read-only mark taken off first), a link (the link itself, never what it points at) or a folder with what is in it.
#[cfg(windows)]
fn delete_one(p: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(p)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        // (a link to a folder is removed as a folder entry, a link to a file as a file; what it points at stays)
        return std::fs::remove_dir(p).or_else(|_| std::fs::remove_file(p));
    }
    if ft.is_dir() {
        return std::fs::remove_dir_all(p);
    }
    let mut perms = meta.permissions();
    if perms.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(p, perms);
    }
    std::fs::remove_file(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUB: &str = r"C:\Users\Public\Desktop";

    #[test]
    fn only_items_directly_in_the_public_desktop_are_taken() {
        assert!(is_direct_child(
            Path::new(r"C:\Users\Public\Desktop\Steam.lnk"),
            Path::new(PUB)
        ));
        assert!(
            is_direct_child(Path::new(r"c:\users\public\desktop\Tools"), Path::new(PUB)),
            "names are compared as Windows does"
        );
        assert!(is_direct_child(
            Path::new(r"\\?\C:\Users\Public\Desktop\a.lnk"),
            Path::new(PUB)
        ));
        assert!(
            !is_direct_child(Path::new(PUB), Path::new(PUB)),
            "not the folder itself"
        );
        assert!(
            !is_direct_child(
                Path::new(r"C:\Users\Public\Desktop\Tools\x.lnk"),
                Path::new(PUB)
            ),
            "one name below it only"
        );
        assert!(
            !is_direct_child(Path::new(r"C:\Users\Public\Desktop2\a.lnk"), Path::new(PUB)),
            "a sibling folder is not it"
        );
        assert!(!is_direct_child(
            Path::new(r"C:\Users\Public\Desktop\..\Documents"),
            Path::new(PUB)
        ));
        assert!(!is_direct_child(
            Path::new(r"C:\Users\Public\Desktop\.."),
            Path::new(PUB)
        ));
        assert!(!is_direct_child(
            Path::new(r"C:\Windows\System32\a.dll"),
            Path::new(PUB)
        ));
    }

    #[test]
    fn the_command_line_quotes_every_path_and_refuses_what_cannot_be_quoted() {
        let p = |s: &str| PathBuf::from(s);
        assert_eq!(
            command_line(&[
                p(r"C:\Users\Public\Desktop\Google Chrome.lnk"),
                p(r"C:\Users\Public\Desktop\VLC.lnk")
            ])
            .as_deref(),
            Some(
                r#"--delete-shared-desktop "C:\Users\Public\Desktop\Google Chrome.lnk" "C:\Users\Public\Desktop\VLC.lnk""#
            )
        );
        assert_eq!(
            command_line(&[p(r#"C:\Users\Public\Desktop\a" --x"#)]),
            None
        );
        assert_eq!(command_line(&[p(r"C:\Users\Public\Desktop\Tools\")]), None);
        assert_eq!(command_line(&[p("")]), None);
    }
}
