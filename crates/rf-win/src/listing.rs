use std::path::Path;

use rf_core::format::filetime_to_unix_ms;
use rf_core::{Entry, EntryKind, attrs};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, ERROR_PATH_NOT_FOUND,
    GetLastError,
};
use windows::Win32::Storage::FileSystem::{
    FIND_FIRST_EX_FLAGS, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExInfoStandard,
    FindExSearchLimitToDirectories, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    WIN32_FIND_DATAW,
};
use windows::core::PCWSTR;

use crate::wide::{from_wide, long_path};

#[derive(Debug, thiserror::Error)]
pub enum ListError {
    #[error("Klasör bulunamadı")]
    NotFound,
    #[error("Erişim reddedildi")]
    AccessDenied,
    #[error("Geçersiz klasör adı")]
    InvalidName,
    #[error("Sürücü hazır değil")]
    NotReady,
    #[error("Ağ yolu bulunamadı")]
    NetworkPath,
    /// The share's server did not answer the quick question of [`crate::netprobe`] (asleep, off or gone).
    #[error("Sunucu cevap vermiyor")]
    ServerSilent,
    #[error("Listeleme hatası (kod {0})")]
    Os(u32),
    #[error("İptal edildi")]
    Cancelled,
}

/// Enumerates `dir` with the fastest Win32 path (basic info, large fetch) and streams entries
/// to `on_batch` in chunks so the UI can show the first items immediately.
///
/// `cancelled` is polled between batches; return early when the user navigated away.
///
/// A legacy junction such as `C:\ProgramData\Application Data` points at a folder the user may
/// read while Windows denies listing through the junction itself so that old paths keep working
/// without letting a walk circle back (issue 2047). When listing is denied and `dir` is a link,
/// its target is listed instead. The place shown stays the link and known children still open
/// through it. A plain folder that is denied stays denied.
pub fn list_dir(
    dir: &Path,
    batch_size: usize,
    cancelled: &dyn Fn() -> bool,
    on_batch: &mut dyn FnMut(Vec<Entry>),
) -> Result<usize, ListError> {
    match list_dir_here(dir, batch_size, cancelled, on_batch) {
        Err(ListError::AccessDenied) => match link_target(dir) {
            Some(target) if target != dir && target.is_dir() => {
                list_dir_here(&target, batch_size, cancelled, on_batch)
            }
            _ => Err(ListError::AccessDenied),
        },
        result => result,
    }
}

/// The folder a link or junction at `dir` points at. A relative target stands beside the link.
fn link_target(dir: &Path) -> Option<std::path::PathBuf> {
    let target = std::fs::read_link(dir).ok()?;
    Some(joined_target(dir, target))
}

fn joined_target(dir: &Path, target: std::path::PathBuf) -> std::path::PathBuf {
    if target.is_absolute() {
        target
    } else {
        dir.parent()
            .map_or(target.clone(), |parent| parent.join(target))
    }
}

fn list_dir_here(
    dir: &Path,
    batch_size: usize,
    cancelled: &dyn Fn() -> bool,
    on_batch: &mut dyn FnMut(Vec<Entry>),
) -> Result<usize, ListError> {
    // a sleeping or switched-off server: said in two seconds, not after Windows' own SMB timeout (21 s and more)
    if crate::localized::is_network(dir)
        && crate::netprobe::server_of(dir).is_some_and(|s| !crate::netprobe::answers(&s))
    {
        return Err(ListError::ServerSilent);
    }
    let mut pattern = long_path(dir);
    pattern.pop(); // NUL
    if pattern.last() != Some(&(b'\\' as u16)) {
        pattern.push(b'\\' as u16);
    }
    pattern.push(b'*' as u16);
    pattern.push(0);

    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            &mut data as *mut _ as *mut _,
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    let handle = match handle {
        Ok(h) => h,
        Err(_) => {
            let err = unsafe { GetLastError() };
            // Some volumes do not answer the quick form of this call (basic records, large fetch) and say "no more files" or "bad
            // parameter" for a root that does hold files: the roots of E: and F: on a Windows 10 PC opened as "Listing error code
            // 18" while their folders opened by path (issue 3729). Asked once more the plain way before anything is concluded.
            if !asks_again_plainly(err.0) {
                return find_failure(err.0, is_drive_root(dir));
            }
            let again = unsafe {
                FindFirstFileExW(
                    PCWSTR(pattern.as_ptr()),
                    FindExInfoStandard,
                    &mut data as *mut _ as *mut _,
                    FindExSearchNameMatch,
                    None,
                    FIND_FIRST_EX_FLAGS(0),
                )
            };
            match again {
                Ok(h) => h,
                Err(_) => {
                    let err = unsafe { GetLastError() };
                    return find_failure(err.0, is_drive_root(dir));
                }
            }
        }
    };

    let mut total = 0usize;
    let mut batch = Vec::with_capacity(batch_size.min(4096));
    // on network folders that would be a round trip per folder: skipped there
    let localize = !crate::localized::is_network(dir);
    let result = loop {
        if let Some(mut e) = to_entry(&data) {
            // Explorer's localized folder names (only read-only / system folders can have one)
            if localize && e.is_dir() && e.attrs & (attrs::READONLY | attrs::SYSTEM) != 0 {
                e.label = crate::localized::folder_label(&dir.join(&*e.name), Some(e.attrs));
            }
            batch.push(e);
            if batch.len() >= batch_size {
                total += batch.len();
                on_batch(std::mem::replace(
                    &mut batch,
                    Vec::with_capacity(batch_size.min(4096)),
                ));
                if cancelled() {
                    break Err(ListError::Cancelled);
                }
            }
        }
        if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
            let err = unsafe { GetLastError() };
            if err == ERROR_NO_MORE_FILES {
                break Ok(());
            }
            break Err(ListError::Os(err.0));
        }
    };
    unsafe {
        let _ = FindClose(handle);
    }
    if !batch.is_empty() {
        total += batch.len();
        on_batch(batch);
    }
    result.map(|_| total)
}

/// Whether the folder `dir` holds at least one folder, by its first entries only: `Some(false)` when it surely holds none (the folder
/// tree then shows no arrow on it, as Explorer's, discussion 1232), `None` when it can't be told (no access, gone, a name the call
/// refuses). Stops at the first folder it meets; `FindExSearchLimitToDirectories` only lets the file system skip files where it
/// can, so every entry is still looked at.
pub fn has_subfolder(dir: &Path) -> Option<bool> {
    let mut pattern = long_path(&dir.join("*"));
    if pattern.last() != Some(&0) {
        pattern.push(0);
    }
    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            &mut data as *mut _ as *mut _,
            FindExSearchLimitToDirectories,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    }
    .ok()?;
    let mut found = false;
    loop {
        if data.dwFileAttributes & attrs::DIRECTORY != 0 {
            let name = from_wide(&data.cFileName);
            if name != "." && name != ".." {
                found = true;
                break;
            }
        }
        if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
            break;
        }
    }
    unsafe {
        let _ = FindClose(handle);
    }
    Some(found)
}

/// The entry `name` in `dir` as [`list_dir`] would list it (the same source, the same fields):
/// `Ok(None)` when there is no such entry (deleted, renamed away), `Err` when it can't be told
/// (no access, the folder itself gone…). The name comes back as the disk spells it.
pub fn stat_entry(dir: &Path, name: &str) -> Result<Option<Entry>, ListError> {
    if name.is_empty() || name.contains(['*', '?', '\\', '/']) {
        return Err(ListError::InvalidName);
    }
    let mut pattern = long_path(&dir.join(name));
    if pattern.last() != Some(&0) {
        pattern.push(0);
    }
    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            &mut data as *mut _ as *mut _,
            FindExSearchNameMatch,
            None,
            Default::default(),
        )
    };
    let handle = match handle {
        Ok(h) => h,
        Err(_) => {
            let err = unsafe { GetLastError() };
            return match err {
                ERROR_FILE_NOT_FOUND => Ok(None),
                ERROR_PATH_NOT_FOUND => Err(ListError::NotFound),
                ERROR_ACCESS_DENIED => Err(ListError::AccessDenied),
                e => Err(ListError::Os(e.0)),
            };
        }
    };
    unsafe {
        let _ = FindClose(handle);
    }
    let Some(mut e) = to_entry(&data) else {
        return Ok(None);
    };
    if e.is_dir()
        && e.attrs & (attrs::READONLY | attrs::SYSTEM) != 0
        && !crate::localized::is_network(dir)
    {
        e.label = crate::localized::folder_label(&dir.join(&*e.name), Some(e.attrs));
    }
    Ok(Some(e))
}

pub(crate) fn to_entry(d: &WIN32_FIND_DATAW) -> Option<Entry> {
    let name = from_wide(&d.cFileName);
    if name == "." || name == ".." {
        return None;
    }
    let a = d.dwFileAttributes;
    let kind = if a & attrs::DIRECTORY != 0 {
        EntryKind::Dir
    } else {
        EntryKind::File
    };
    let size = ((d.nFileSizeHigh as u64) << 32) | d.nFileSizeLow as u64;
    let ft = |f: windows::Win32::Foundation::FILETIME| {
        ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
    };
    let mut e = Entry::new(
        &name,
        kind,
        if kind == EntryKind::Dir { 0 } else { size },
        filetime_to_unix_ms(ft(d.ftLastWriteTime)),
        filetime_to_unix_ms(ft(d.ftCreationTime)),
        a,
    );
    // (the find data carries a reparse point's tag in `dwReserved0`)
    e.link = a & attrs::REPARSE_POINT != 0 && is_link_tag(d.dwReserved0);
    e.cloud = a & attrs::REPARSE_POINT != 0 && is_cloud_tag(d.dwReserved0);
    Some(e)
}

/// Whether a failed first look is asked again the plain way (standard records, no large fetch): ERROR_NO_MORE_FILES, which a
/// first look should never give for a folder that holds something, and ERROR_INVALID_PARAMETER / ERROR_NOT_SUPPORTED /
/// ERROR_INVALID_FUNCTION, a file system that does not know the quick form.
fn asks_again_plainly(code: u32) -> bool {
    matches!(code, 18 | 87 | 50 | 1)
}

/// What a failed `FindFirstFileExW` on `dir` means for the listing: an empty folder (`Ok(0)`) or an error.
fn find_failure(code: u32, drive_root: bool) -> Result<usize, ListError> {
    Err(match code {
        // ERROR_FILE_NOT_FOUND: an empty root. ERROR_NO_MORE_FILES: the same said another way (some volumes, issue 3729); it is
        // the end of a listing, never a failure.
        2 | 18 => return Ok(0),
        // ERROR_INVALID_FUNCTION / ERROR_UNRECOGNIZED_VOLUME on a drive's root: a blank CD or DVD (or a disc with no file system
        // yet), which File Explorer shows as an empty disc to burn; it said "List error (code 1)" (issue 1834)
        1 | 1005 if drive_root => return Ok(0),
        3 => ListError::NotFound,     // ERROR_PATH_NOT_FOUND
        5 => ListError::AccessDenied, // ERROR_ACCESS_DENIED
        // ERROR_INVALID_NAME / ERROR_DIRECTORY / ERROR_BAD_PATHNAME
        123 | 267 | 161 => ListError::InvalidName,
        // ERROR_NOT_READY (empty card reader, ejected disc) / ERROR_DEV_NOT_EXIST
        21 | 55 => ListError::NotReady,
        // ERROR_BAD_NETPATH / ERROR_BAD_NET_NAME / ERROR_NETWORK_UNREACHABLE / ERROR_LOGON_FAILURE…
        53 | 67 | 1231 | 1222 | 64 => ListError::NetworkPath,
        e => ListError::Os(e),
    })
}

/// `C:\` (also `\\?\C:\`): the top of a drive.
fn is_drive_root(dir: &Path) -> bool {
    let s = dir.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let b = s.trim_end_matches('\\').as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// A Cloud Files placeholder's reparse tag (IO_REPARSE_TAG_CLOUD and its sixteen provider subtypes `0x9000_X01A`).
fn is_cloud_tag(tag: u32) -> bool {
    const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;
    const SUBTYPE_BITS: u32 = 0x0000_F000;
    tag & !SUBTYPE_BITS == IO_REPARSE_TAG_CLOUD
}

/// The reparse tags of a symbolic link and of a junction (or a volume mount point): the ones Explorer marks with its arrow.
fn is_link_tag(tag: u32) -> bool {
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    matches!(tag, IO_REPARSE_TAG_MOUNT_POINT | IO_REPARSE_TAG_SYMLINK)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Issue 1834: a blank disc's root lists as empty, not as "List error (code 1)"; only a drive's root, since the same code
    /// elsewhere is a real error.
    #[test]
    fn a_blank_disc_is_an_empty_drive() {
        assert_eq!(find_failure(1, true).ok(), Some(0));
        assert_eq!(find_failure(1005, true).ok(), Some(0));
        assert!(matches!(find_failure(1, false), Err(ListError::Os(1))));
        assert!(matches!(find_failure(21, true), Err(ListError::NotReady)));
        assert_eq!(find_failure(2, false).ok(), Some(0));
        // issue 3729: "no more files" at the first look is an empty folder, on a root or anywhere, never "Listing error code 18";
        // and it, like a file system that does not know the quick form of the call, is asked once more the plain way first
        assert_eq!(find_failure(18, true).ok(), Some(0));
        assert_eq!(find_failure(18, false).ok(), Some(0));
        assert!(
            super::asks_again_plainly(18)
                && super::asks_again_plainly(87)
                && super::asks_again_plainly(50)
                && super::asks_again_plainly(1)
        );
        assert!(
            !super::asks_again_plainly(5)
                && !super::asks_again_plainly(3)
                && !super::asks_again_plainly(2)
        );
        assert!(
            is_drive_root(Path::new("E:"))
                && is_drive_root(Path::new(r"E:\"))
                && is_drive_root(Path::new(r"\\?\E:\"))
        );
        assert!(!is_drive_root(Path::new(r"E:\a")) && !is_drive_root(Path::new(r"\\server\share")));
    }

    /// Issue 1719: Huawei Family Storage marks its folders only with a Cloud Files tag (`0x9000601a`, attributes 0x410), with none
    /// of the "online only" bits OneDrive sets, so a synced folder that held only folders showed no Status column.
    #[test]
    fn a_cloud_files_tag_of_any_provider_is_a_cloud_item() {
        for tag in [
            0x9000_001A,
            0x9000_401A,
            0x9000_601A,
            0x9000_701A,
            0x9000_F01A,
        ] {
            assert!(is_cloud_tag(tag), "{tag:#x}");
        }
        for tag in [0xA000_0003, 0xA000_000C, 0x8000_0013, 0x8000_0017, 0] {
            assert!(!is_cloud_tag(tag), "{tag:#x}");
        }
    }

    #[test]
    fn a_folder_with_files_only_has_no_subfolder() {
        let dir = std::env::temp_dir().join(format!("rf-subfolder-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("leaf")).unwrap();
        std::fs::write(dir.join("leaf").join("a.txt"), b"x").unwrap();
        std::fs::create_dir_all(dir.join("branch").join("inner")).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        assert_eq!(has_subfolder(&dir.join("leaf")), Some(false), "files only");
        assert_eq!(has_subfolder(&dir.join("empty")), Some(false));
        assert_eq!(has_subfolder(&dir.join("branch")), Some(true));
        assert_eq!(has_subfolder(&dir.join("gone")), None, "can't be told");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A junction is listed as a link; the plain folder beside it is not (issue 50). A junction needs no rights to make, unlike a
    /// symbolic link.
    #[test]
    fn a_junction_is_listed_as_a_link() {
        let dir = std::env::temp_dir().join(format!("rf-link-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(dir.join("joined"))
            .arg(dir.join("real"))
            .output()
            .is_ok_and(|o| o.status.success());
        if !made {
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("mklink /J did not run here: skipped");
            return;
        }
        let mut seen = Vec::new();
        list_dir(&dir, 100, &|| false, &mut |b| seen.extend(b)).unwrap();
        let link_of = |n: &str| seen.iter().find(|e| &*e.name == n).map(|e| e.link);
        assert_eq!(
            (link_of("joined"), link_of("real")),
            (Some(true), Some(false))
        );
        assert!(
            !is_link_tag(0x9000_601A),
            "a cloud placeholder's tag is not a link"
        );
        let _ = std::fs::remove_dir(dir.join("joined"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lists_temp_dir() {
        let dir = std::env::temp_dir().join(format!("rf-list-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for i in 0..250 {
            std::fs::write(dir.join(format!("f{i}.txt")), b"hello").unwrap();
        }
        let mut all = Vec::new();
        let mut batches = 0;
        let n = list_dir(&dir, 100, &|| false, &mut |b| {
            batches += 1;
            all.extend(b)
        })
        .unwrap();
        assert_eq!(n, 251);
        assert_eq!(all.len(), 251);
        assert!(batches >= 3);
        assert!(all.iter().any(|e| e.is_dir() && &*e.name == "sub"));
        assert!(
            all.iter()
                .any(|e| &*e.name == "f7.txt" && e.size == 5 && &*e.ext == "txt")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Issue 2047: a denied legacy junction is listed through its target. The target may be
    /// stored beside the link as a relative path so it is joined to the link's parent.
    #[test]
    fn a_link_target_is_joined_to_the_links_parent() {
        let dir = Path::new(r"C:\ProgramData\Application Data");
        assert_eq!(
            joined_target(dir, r"C:\ProgramData".into()),
            Path::new(r"C:\ProgramData")
        );
        assert_eq!(
            joined_target(dir, r"..\Shared".into()),
            Path::new(r"C:\ProgramData\..\Shared")
        );
    }

    /// Issue 2047: listing a junction whose own listing is denied still shows the target.
    /// The deny is put on the junction itself with `icacls /L`, the way Windows guards the
    /// legacy junctions. Where that cannot be set up the test steps aside.
    #[test]
    fn a_denied_junction_lists_its_target() {
        let dir = std::env::temp_dir().join(format!("rf-denied-link-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::fs::write(dir.join("real").join("inside.txt"), b"x").unwrap();
        let link = dir.join("joined");
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(dir.join("real"))
            .output()
            .is_ok_and(|o| o.status.success());
        let denied = made
            && std::process::Command::new("icacls")
                .arg(&link)
                .args(["/deny", "Everyone:(RD)", "/L"])
                .output()
                .is_ok_and(|o| o.status.success());
        if !denied {
            let _ = std::fs::remove_dir(&link);
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("a denied junction could not be set up here: skipped");
            return;
        }
        let mut seen = Vec::new();
        let listed = list_dir(&link, 100, &|| false, &mut |b| seen.extend(b));
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(listed.ok(), Some(1));
        assert!(seen.iter().any(|e| &*e.name == "inside.txt"));
    }

    #[test]
    fn missing_dir() {
        let r = list_dir(
            Path::new(r"C:\definitely\not\here\rf"),
            100,
            &|| false,
            &mut |_| {},
        );
        assert!(matches!(r, Err(ListError::NotFound)));
    }
}
