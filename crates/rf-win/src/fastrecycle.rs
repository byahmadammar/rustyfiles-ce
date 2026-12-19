//! Sending items to the Recycle Bin in one rename each, the way the bin stores them, instead of through the shell's engine.
//!
//! WHY: Windows' engine handles a folder file by file (it measures, checks and notes every one), so 20,000 files took 47 s in
//! File Explorer and in rustyfiles alike, where another file manager (Arke) takes 0.2 s. On an NTFS drive the bin is a folder,
//! `X:\$Recycle.Bin\<user's SID>`: a recycled item is the item itself renamed to `$R<6 characters><extension>` there, next to a
//! small `$I<same>` file that says where it came from, when, and how big it is. A rename within the drive is one step for a whole
//! folder. The items are then the bin's like any other: Explorer lists them, restores them, and empties them, and our own undo
//! finds them by that `$R` path (`undo.rs`).
//!
//! Taken only where nothing can go differently than with the shell's engine; everything else is left to it (the caller passes
//! what is returned): a fixed NTFS drive, a bin folder that Windows has already made for this user, the bin switched on, and room
//! for the items in the bin's maximum size (when it would overflow, Windows decides what to drop, as it always does). An item that
//! cannot be renamed (a file in use) is left to the engine too, which says why.
//!
//! The `$I` format (version 2, Windows 10 and later): 8 bytes version (2), 8 bytes size in bytes, 8 bytes deletion time (FILETIME,
//! UTC), 4 bytes the path's length in UTF-16 units with its ending NUL, then the path in UTF-16 with that NUL.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use windows::Win32::Storage::FileSystem::{GetVolumeInformationW, MOVE_FILE_FLAGS, MoveFileExW};
use windows::core::PCWSTR;

use crate::fileops::Tracker;
use crate::wide::{long_path, wide};

/// The `$I` file's content for an item of `size` bytes that came from `original`, recycled at `deleted` (FILETIME).
pub fn info_bytes(size: u64, deleted: u64, original: &str) -> Vec<u8> {
    let path: Vec<u16> = original.encode_utf16().chain(std::iter::once(0)).collect();
    let mut b = Vec::with_capacity(28 + path.len() * 2);
    b.extend_from_slice(&2u64.to_le_bytes());
    b.extend_from_slice(&size.to_le_bytes());
    b.extend_from_slice(&deleted.to_le_bytes());
    b.extend_from_slice(&(path.len() as u32).to_le_bytes());
    for u in path {
        b.extend_from_slice(&u.to_le_bytes());
    }
    b
}

/// The name an item gets in the bin, from six characters: `$R` + them + the item's extension (as Windows names them; a folder
/// with a dot in its name keeps that "extension" too).
pub fn bin_names(item: &Path, six: &str) -> (String, String) {
    let ext = item
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (format!("$R{six}{ext}"), format!("$I{six}{ext}"))
}

/// Six characters of the bin's alphabet (A-Z, 0-9) from a number.
fn six_of(mut n: u64) -> String {
    const A: &[u8; 36] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    (0..6)
        .map(|_| {
            let c = A[(n % 36) as usize] as char;
            n /= 36;
            c
        })
        .collect()
}

/// Whether the attributes say the content lives only in the cloud (OneDrive and the like). Moving such an item out of
/// its sync folder makes Windows fetch the whole content first (issue 2833).
fn online_only(attrs: u32) -> bool {
    // FILE_ATTRIBUTE_OFFLINE and FILE_ATTRIBUTE_RECALL_ON_OPEN and FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
    attrs & (0x1000 | 0x40000 | 0x400000) != 0
}

fn attrs_of(m: &std::fs::Metadata) -> u32 {
    use std::os::windows::fs::MetadataExt;
    m.file_attributes()
}

/// Bytes in a file or a folder and everything under it (links and junctions are not followed: their targets are not moved).
/// The second answer says whether the item or anything under it lives only in the cloud. Such a folder is not entered.
fn size_of(p: &Path) -> (u64, bool) {
    let Ok(m) = std::fs::symlink_metadata(p) else {
        return (0, false);
    };
    let cloud = online_only(attrs_of(&m));
    if !m.is_dir() || cloud {
        return (m.len(), cloud);
    }
    let mut total = 0;
    let mut cloud = false;
    let mut stack = vec![p.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            // (on Windows the entry's metadata comes from the directory listing itself: no extra call per file)
            let Ok(m) = e.metadata() else { continue };
            let entry_cloud = online_only(attrs_of(&m));
            cloud |= entry_cloud;
            if m.is_dir() && !m.file_type().is_symlink() && !entry_cloud {
                stack.push(e.path());
            } else {
                total += m.len();
            }
        }
    }
    (total, cloud)
}

/// [`size_of`] with a folder's subfolders shared among a few threads (20 subfolders of 1,000 files: 4.5 ms on one thread, 2.1 ms
/// on eight).
fn size_of_parallel(p: &Path) -> (u64, bool) {
    let Ok(m) = std::fs::symlink_metadata(p) else {
        return (0, false);
    };
    let cloud = online_only(attrs_of(&m));
    if !m.is_dir() || cloud {
        return (m.len(), cloud);
    }
    let Ok(rd) = std::fs::read_dir(p) else {
        return (0, false);
    };
    let mut total = 0;
    let mut cloud = false;
    let mut dirs = Vec::new();
    for e in rd.flatten() {
        let Ok(m) = e.metadata() else { continue };
        let entry_cloud = online_only(attrs_of(&m));
        cloud |= entry_cloud;
        if m.is_dir() && !m.file_type().is_symlink() && !entry_cloud {
            dirs.push(e.path());
        } else {
            total += m.len();
        }
    }
    let threads = std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .min(8)
        .min(dirs.len());
    if threads <= 1 {
        let (bytes, inner_cloud) = dirs
            .iter()
            .map(|d| size_of(d))
            .fold((0, false), |(b, c), (db, dc)| (b + db, c || dc));
        return (total + bytes, cloud || inner_cloud);
    }
    let groups: Vec<&[PathBuf]> = dirs.chunks(dirs.len().div_ceil(threads)).collect();
    let (bytes, inner_cloud) = std::thread::scope(|s| {
        let handles: Vec<_> = groups
            .into_iter()
            .map(|g| {
                s.spawn(move || {
                    g.iter()
                        .map(|d| size_of(d))
                        .fold((0, false), |(b, c), (db, dc)| (b + db, c || dc))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or((0, false)))
            .fold((0, false), |(b, c), (db, dc)| (b + db, c || dc))
    });
    (total + bytes, cloud || inner_cloud)
}

/// `X:\` of a plain drive-letter path, `None` for anything else (a share, a device path).
fn drive_root(p: &Path) -> Option<String> {
    let s = p.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\')
        .then(|| format!("{}:\\", (b[0] as char).to_ascii_uppercase()))
}

fn is_ntfs(root: &str) -> bool {
    let w = wide(root);
    let mut fs = [0u16; 32];
    unsafe { GetVolumeInformationW(PCWSTR(w.as_ptr()), None, None, None, None, Some(&mut fs)) }
        .is_ok()
        && String::from_utf16_lossy(&fs[..fs.iter().position(|&c| c == 0).unwrap_or(0)])
            .eq_ignore_ascii_case("NTFS")
}

/// Bytes in the bin folder `bin` (this user's on one drive), from its records: each `$I` file gives the size of its item at byte 8,
/// as Windows writes it and reads it back (40.5 GB here, 123 KB from Windows' own count). `None` when the folder can't be read.
fn held_in(bin: &Path) -> Option<u64> {
    use std::io::Read;
    let mut total = 0u64;
    for e in std::fs::read_dir(bin).ok()?.flatten() {
        if !e.file_name().to_string_lossy().starts_with("$I") {
            continue;
        }
        let mut head = [0u8; 16];
        if std::fs::File::open(e.path())
            .and_then(|mut f| f.read_exact(&mut head))
            .is_ok()
        {
            total += u64::from_le_bytes(head[8..16].try_into().unwrap());
        }
    }
    Some(total)
}

/// Bytes already in the bin of the drive `root`.
fn bin_size(root: &str) -> Option<u64> {
    use windows::Win32::UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW};
    let w = wide(root);
    let mut info = SHQUERYRBINFO {
        cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
        ..Default::default()
    };
    unsafe { SHQueryRecycleBinW(PCWSTR(w.as_ptr()), &mut info) }.ok()?;
    Some(info.i64Size.max(0) as u64)
}

fn now_filetime() -> u64 {
    let f = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

/// Whether `p` is a link or junction (a reparse point), not a plain folder.
fn is_reparse(p: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    std::fs::symlink_metadata(p).map_or(true, |m| {
        m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    })
}

/// Whether a bin folder's owner (`owner`, a SID string) is the user it belongs to (`user`), the system or the Administrators group:
/// what Windows sets. An unknown owner is refused.
fn owned_by_user_or_system(owner: Option<&str>, user: &str) -> bool {
    matches!(owner, Some(o) if o.eq_ignore_ascii_case(user) || o == "S-1-5-18" || o == "S-1-5-32-544")
}

/// Sends what it can of `paths` to the Recycle Bin by renaming (see the module notes) and returns the rest, for the shell's engine.
/// Each item done is added to `tracker.results` as (original, its `$R` path), as the engine does. Nothing at all is done (all of
/// `paths` come back) when the drive or the bin is not one this way is sure for.
pub fn recycle(paths: &[PathBuf], tracker: &Arc<Tracker>) -> Vec<PathBuf> {
    let all = || paths.to_vec();
    let Some(root) = paths.first().and_then(|p| drive_root(p)) else {
        return all();
    };
    if paths
        .iter()
        .any(|p| drive_root(p).as_deref() != Some(root.as_str()))
        || !crate::organize::on_fixed_drive(Path::new(&root))
        || !is_ntfs(&root)
    {
        return all();
    }
    let Some(sid) = crate::dock::startuser::current_sid() else {
        return all();
    };
    let bin = PathBuf::from(format!(r"{root}$Recycle.Bin\{sid}"));
    if !bin.is_dir() {
        // (Windows makes it, with its own permissions, the first time something is recycled: that time the engine does it)
        return all();
    }
    // The bin must be the one Windows made for this user: neither it nor `$Recycle.Bin` a link to elsewhere, and owned by this user
    // (or the system). A private security report: another local user who made or replaced that folder first
    // would have had the recycled items renamed into a folder they control. Otherwise everything goes the shell's way.
    let top = PathBuf::from(format!(r"{root}$Recycle.Bin"));
    if is_reparse(&top)
        || is_reparse(&bin)
        || !owned_by_user_or_system(crate::security::owner_sid(&bin).as_deref(), &sid)
    {
        log::warn!(
            "recycle: the Recycle Bin folder of {root} is not the one Windows makes; the shell's engine recycles"
        );
        return all();
    }
    let bin_lower = PathBuf::from(format!(r"{root}$recycle.bin"))
        .to_string_lossy()
        .to_lowercase();
    if paths
        .iter()
        .any(|p| p.to_string_lossy().to_lowercase().starts_with(&bin_lower) || p.parent().is_none())
    {
        return all();
    }
    // The items' sizes (a walk of every file under them, on a few threads) and what the bin already holds, read from its own
    // records: Windows' count of it (SHQueryRecycleBinW) took 3 to 7 ms, the longest step before the first rename, which is when the
    // items leave the folder (Arke's Recycle Bin race, 2026-12-08: 20,000 files in 18 ms against our 27)
    let sizes: Vec<(u64, bool)> = paths.iter().map(|p| size_of_parallel(p)).collect();
    let settings = crate::organize::bin_settings(Path::new(&root));
    let Some(already) = held_in(&bin).or_else(|| bin_size(&root)) else {
        return all();
    };
    if !crate::organize::bin_accepts(
        settings,
        already
            + sizes
                .iter()
                .filter(|(_, cloud)| !cloud)
                .map(|(size, _)| size)
                .sum::<u64>(),
    ) {
        return all();
    }
    let mut local_paths = Vec::with_capacity(paths.len());
    let mut local_sizes = Vec::with_capacity(paths.len());
    let mut cloud_rest = Vec::new();
    for (p, &(size, cloud)) in paths.iter().zip(&sizes) {
        if cloud {
            // The Windows engine takes it: renaming it into the bin would fetch its whole content first (issue 2833).
            cloud_rest.push(p.clone());
        } else {
            local_paths.push(p.clone());
            local_sizes.push(size);
        }
    }
    let mut rest = recycle_to_bin_dir(&local_paths, &local_sizes, &bin, true, tracker);
    rest.extend(cloud_rest);
    rest
}

/// Moves `paths` into `bin` using Windows' v2 `$I`/`$R` Recycle Bin format, recording `(original, $R_path)`
/// pairs on `tracker.results` and returning any items that could not be renamed. Extracted so unit tests
/// can exercise full recycle + `recycle::restore_moved` hash roundtrips inside an isolated synthetic bin
/// without modifying the user's real `$Recycle.Bin`.
pub(crate) fn recycle_to_bin_dir(
    paths: &[PathBuf],
    sizes: &[u64],
    bin: &Path,
    notify_shell: bool,
    tracker: &Arc<Tracker>,
) -> Vec<PathBuf> {
    let mut rest = Vec::new();
    let deleted = now_filetime();
    let mut seed = deleted ^ (std::process::id() as u64).rotate_left(32);
    for (i, (p, &size)) in paths.iter().zip(sizes).enumerate() {
        if tracker.cancel.load(Ordering::Relaxed) {
            rest.extend_from_slice(&paths[i..]);
            break;
        }
        (tracker.on_progress)(
            paths.len() as u32,
            i as u32,
            p.file_name().map(|n| n.to_string_lossy().into_owned()),
        );
        let original = p.to_string_lossy();
        let original = original
            .strip_prefix(r"\\?\")
            .unwrap_or(&original)
            .to_string();
        match recycle_one(p, &original, size, deleted, bin, &mut seed) {
            Some(r) => {
                if notify_shell {
                    notify_gone(p, r.is_dir);
                }
                tracker.results.lock().unwrap().push((p.clone(), r.path));
            }
            None => rest.push(p.clone()),
        }
    }
    (tracker.on_progress)(paths.len() as u32, (paths.len() - rest.len()) as u32, None);
    if notify_shell && rest.len() < paths.len() {
        notify_bin();
    }
    rest
}

/// Specification for handle-bound single-handle verified recycling of a file created by Copy (A08).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedCopyFileSpec {
    pub dst: PathBuf,
    pub volume_serial: u32,
    pub file_index_high: u32,
    pub file_index_low: u32,
    pub byte_len: u64,
    pub mtime_100ns: u64,
    pub sha256: Option<[u8; 32]>,
}

/// Outcome of attempting handle-bound Recycle Bin removal without permanent-delete fallback (A08).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedRecycleOutcome {
    Recycled {
        original: PathBuf,
        bin_path: PathBuf,
    },
    NotFound,
    PreservedConflict {
        path: PathBuf,
        reason: String,
    },
    FailedNoFallback {
        path: PathBuf,
        reason: String,
    },
}

/// Outcome of attempting handle-bound non-recursive removal of an operation-created directory (A08).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedDirRemovalOutcome {
    Removed,
    NotFound,
    NotEmptyPreserved,
    ConflictPreserved(String),
    Failed(String),
}

/// Verifies a copied file on a single locked `FILE_SHARE_READ` + `FILE_FLAG_OPEN_REPARSE_POINT`
/// handle (`NodeIdentity`, non-reparse, `byte_len`, `mtime_100ns`, and `SHA-256`) and moves that
/// exact open handle into the user's real `$Recycle.Bin\<SID>` via non-replacing `FileRenameInfo`.
/// NEVER falls back to permanent deletion: if safe recycling cannot be guaranteed, the file is
/// preserved untouched on disk.
#[cfg(windows)]
pub fn recycle_verified_file_handle_bound(spec: &VerifiedCopyFileSpec) -> VerifiedRecycleOutcome {
    let Some(root) = drive_root(&spec.dst) else {
        return VerifiedRecycleOutcome::FailedNoFallback {
            path: spec.dst.clone(),
            reason: "cannot determine volume root for Recycle Bin".to_string(),
        };
    };
    if !is_ntfs(&root) || !crate::organize::on_fixed_drive(Path::new(&root)) {
        return VerifiedRecycleOutcome::FailedNoFallback {
            path: spec.dst.clone(),
            reason: "volume does not support guaranteed safe NTFS Recycle Bin move; file preserved"
                .to_string(),
        };
    }
    let settings = crate::organize::bin_settings(Path::new(&root));
    if bin_refuses(settings, true, spec.byte_len) {
        return VerifiedRecycleOutcome::FailedNoFallback {
            path: spec.dst.clone(),
            reason: "Recycle Bin is disabled or file exceeds its configured limit; file preserved instead of permanently deleting".to_string(),
        };
    }
    let Some(sid) = crate::dock::startuser::current_sid() else {
        return VerifiedRecycleOutcome::FailedNoFallback {
            path: spec.dst.clone(),
            reason: "cannot resolve current user SID for Recycle Bin".to_string(),
        };
    };

    // 1. Open, lock (`FILE_SHARE_READ`), and verify `spec.dst` FIRST (never unlocked before move!).
    let locked_file = match open_and_verify_copied_handle(spec) {
        Ok(f) => f,
        Err(outcome) => return outcome,
    };

    let top = PathBuf::from(format!(r"{root}$Recycle.Bin"));
    let bin = PathBuf::from(format!(r"{root}$Recycle.Bin\{sid}"));

    // 2. Fresh profiles/sandboxes may not have `$Recycle.Bin\<SID>` yet: initialize it using a
    //    0-byte owned scratch file through `IFileOperation` with `spare_unrecyclable = true` while
    //    keeping `locked_file` pinned on `spec.dst` (zero TOCTOU gap!).
    if !bin.is_dir() {
        let _ = try_provision_recycle_bin_dir(&spec.dst);
    }

    if !bin.is_dir()
        || is_reparse(&top)
        || is_reparse(&bin)
        || !owned_by_user_or_system(crate::security::owner_sid(&bin).as_deref(), &sid)
    {
        return VerifiedRecycleOutcome::FailedNoFallback {
            path: spec.dst.clone(),
            reason: "user Recycle Bin directory unavailable or failed ownership/reparse check; file preserved".to_string(),
        };
    }
    let Some(already) = held_in(&bin).or_else(|| bin_size(&root)) else {
        return VerifiedRecycleOutcome::FailedNoFallback {
            path: spec.dst.clone(),
            reason: "cannot verify Recycle Bin free quota safely; file preserved".to_string(),
        };
    };
    if !crate::organize::bin_accepts(settings, already.saturating_add(spec.byte_len)) {
        return VerifiedRecycleOutcome::FailedNoFallback {
            path: spec.dst.clone(),
            reason: "Recycle Bin quota would be exceeded; file preserved instead of permanently deleting".to_string(),
        };
    }
    move_verified_handle_to_bin_dir(locked_file, spec, &bin, true)
}

#[cfg(windows)]
fn try_provision_recycle_bin_dir(dst: &Path) -> bool {
    static INIT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(parent) = dst.parent() else {
        return false;
    };
    let nonce = INIT_SEQ.fetch_add(1, Ordering::Relaxed);
    let scratch = parent.join(format!(".rf-bin-init-{}-{nonce}.tmp", std::process::id()));
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&scratch);
    if created.is_err() {
        return false;
    }
    drop(created);
    let tracker = Arc::new(Tracker::new(
        Box::new(|_, _, _| {}),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    ));
    tracker.spare_unrecyclable.store(true, Ordering::Relaxed);
    let res =
        crate::fileops::delete_tracked(std::slice::from_ref(&scratch), false, tracker.clone());
    // Remove only the 0-byte scratch `$R`/`$I` pair reported on `tracker.results`.
    for (_, bin_r) in tracker.results.lock().unwrap().drain(..) {
        let _ = std::fs::remove_file(&bin_r);
        if let Some(name) = bin_r.file_name().and_then(|n| n.to_str())
            && let Some(rest) = name.strip_prefix("$R")
        {
            let _ = std::fs::remove_file(bin_r.with_file_name(format!("$I{rest}")));
        }
    }
    // If shell refused recycling, remove the 0-byte owned scratch file.
    if scratch.exists() {
        let _ = std::fs::remove_file(&scratch);
    }
    matches!(res, Ok(true))
}

#[cfg(windows)]
fn open_and_verify_copied_handle(
    spec: &VerifiedCopyFileSpec,
) -> Result<std::fs::File, VerifiedRecycleOutcome> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        GetFileInformationByHandle,
    };
    const FILE_READ_DATA_RAW: u32 = 0x0001;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const DELETE_RAW: u32 = 0x0001_0000;
    const SYNCHRONIZE_RAW: u32 = 0x0010_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    let mut file = match std::fs::OpenOptions::new()
        .access_mode(FILE_READ_DATA_RAW | FILE_READ_ATTRIBUTES_RAW | DELETE_RAW | SYNCHRONIZE_RAW)
        .share_mode(1) // FILE_SHARE_READ only: prevents concurrent writes/deletes/renames while verifying & moving
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(&spec.dst)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(VerifiedRecycleOutcome::NotFound);
        }
        Err(e) => {
            return Err(VerifiedRecycleOutcome::FailedNoFallback {
                path: spec.dst.clone(),
                reason: format!("file is locked or inaccessible ({e}); preserved"),
            });
        }
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if let Err(e) = unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) } {
        return Err(VerifiedRecycleOutcome::FailedNoFallback {
            path: spec.dst.clone(),
            reason: format!("GetFileInformationByHandle failed ({e}); preserved"),
        });
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(VerifiedRecycleOutcome::PreservedConflict {
            path: spec.dst.clone(),
            reason: "destination became a reparse point after copy; preserved".to_string(),
        });
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return Err(VerifiedRecycleOutcome::PreservedConflict {
            path: spec.dst.clone(),
            reason: "destination became a directory after copy; preserved".to_string(),
        });
    }
    let actual_id = (
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    );
    if actual_id
        != (
            spec.volume_serial,
            spec.file_index_high,
            spec.file_index_low,
        )
    {
        return Err(VerifiedRecycleOutcome::PreservedConflict {
            path: spec.dst.clone(),
            reason: "destination file identity changed after copy; preserved".to_string(),
        });
    }
    let byte_len = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    let mtime_100ns = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
        | (info.ftLastWriteTime.dwLowDateTime as u64);
    if byte_len != spec.byte_len || mtime_100ns != spec.mtime_100ns {
        return Err(VerifiedRecycleOutcome::PreservedConflict {
            path: spec.dst.clone(),
            reason: "destination size or modification timestamp changed after copy; preserved"
                .to_string(),
        });
    }
    if let Some(expected_hash) = spec.sha256 {
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => hasher.update(&buf[..n]),
                Err(e) => {
                    return Err(VerifiedRecycleOutcome::FailedNoFallback {
                        path: spec.dst.clone(),
                        reason: format!(
                            "failed reading file for SHA-256 verification ({e}); preserved"
                        ),
                    });
                }
            }
        }
        let actual_hash: [u8; 32] = hasher.finalize().into();
        if actual_hash != expected_hash {
            return Err(VerifiedRecycleOutcome::PreservedConflict {
                path: spec.dst.clone(),
                reason: "destination content hash changed after copy (same-size/timestamp edit detected); preserved".to_string(),
            });
        }
    }
    Ok(file)
}

/// Core handle-bound verify-and-rename implementation targeting `bin` (reusable in isolated
/// Sandbox unit tests with synthetic `$Recycle.Bin` folders).
#[cfg(windows)]
pub fn recycle_verified_file_to_bin_dir(
    spec: &VerifiedCopyFileSpec,
    bin: &Path,
    notify_shell: bool,
) -> VerifiedRecycleOutcome {
    let locked_file = match open_and_verify_copied_handle(spec) {
        Ok(f) => f,
        Err(outcome) => return outcome,
    };
    move_verified_handle_to_bin_dir(locked_file, spec, bin, notify_shell)
}

#[cfg(windows)]
fn move_verified_handle_to_bin_dir(
    file: std::fs::File,
    spec: &VerifiedCopyFileSpec,
    bin: &Path,
    notify_shell: bool,
) -> VerifiedRecycleOutcome {
    let deleted = now_filetime();
    let mut seed =
        deleted ^ (std::process::id() as u64).rotate_left(32) ^ (spec.file_index_low as u64);
    let original_str = spec.dst.to_string_lossy();
    let original_clean = original_str
        .strip_prefix(r"\\?\")
        .unwrap_or(&original_str)
        .to_string();

    for _ in 0..32 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let (r_name, i_name) = bin_names(&spec.dst, &six_of(seed >> 16));
        let (r_path, i_path) = (bin.join(r_name), bin.join(i_name));
        if r_path.exists() || i_path.exists() {
            continue;
        }
        let mut info_f = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&i_path)
        {
            Ok(f) => f,
            Err(_) => continue,
        };
        if std::io::Write::write_all(
            &mut info_f,
            &info_bytes(spec.byte_len, deleted, &original_clean),
        )
        .and_then(|()| info_f.sync_data())
        .is_err()
        {
            drop(info_f);
            let _ = std::fs::remove_file(&i_path);
            return VerifiedRecycleOutcome::FailedNoFallback {
                path: spec.dst.clone(),
                reason: "failed writing Recycle Bin $I metadata; file preserved".to_string(),
            };
        }
        drop(info_f);

        // Move the EXACT open verified handle into `$R...` (zero TOCTOU gap!).
        match crate::fastcopy::rename_handle_no_replace(&file, &r_path) {
            Ok(()) => {
                drop(file);
                if notify_shell {
                    notify_gone(&spec.dst, false);
                    notify_bin();
                }
                return VerifiedRecycleOutcome::Recycled {
                    original: spec.dst.clone(),
                    bin_path: r_path,
                };
            }
            Err(e) => {
                let _ = std::fs::remove_file(&i_path);
                return VerifiedRecycleOutcome::FailedNoFallback {
                    path: spec.dst.clone(),
                    reason: format!("handle-bound Recycle Bin rename failed ({e}); file preserved"),
                };
            }
        }
    }
    VerifiedRecycleOutcome::FailedNoFallback {
        path: spec.dst.clone(),
        reason: "exhausted unique Recycle Bin slot names; file preserved".to_string(),
    }
}

/// Removes an operation-created directory ONLY if its open handle matches `expected_id`, is NOT
/// a reparse point, and is genuinely empty (`FileDispositionInfo` fails atomically with
/// `ERROR_DIR_NOT_EMPTY` if any child exists). Never recursive.
#[cfg(windows)]
pub fn remove_verified_empty_dir_handle_bound(
    dir: &Path,
    expected_id: (u32, u32, u32),
) -> VerifiedDirRemovalOutcome {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DISPOSITION_INFO, FileDispositionInfo, GetFileInformationByHandle,
        SetFileInformationByHandle,
    };
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const DELETE_RAW: u32 = 0x0001_0000;
    const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    let file = match std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES_RAW | DELETE_RAW)
        .share_mode(1)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(dir)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return VerifiedDirRemovalOutcome::NotFound;
        }
        Err(e) => return VerifiedDirRemovalOutcome::Failed(format!("{e}")),
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if let Err(e) = unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) } {
        return VerifiedDirRemovalOutcome::Failed(format!("GetFileInformationByHandle: {e}"));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return VerifiedDirRemovalOutcome::ConflictPreserved(
            "directory became a reparse point; preserved".to_string(),
        );
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
        return VerifiedDirRemovalOutcome::ConflictPreserved(
            "directory was replaced by a file; preserved".to_string(),
        );
    }
    let actual_id = (
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    );
    if actual_id != expected_id {
        return VerifiedDirRemovalOutcome::ConflictPreserved(
            "directory identity changed after copy; preserved".to_string(),
        );
    }
    let disp = FILE_DISPOSITION_INFO {
        DeleteFile: true.into(),
    };
    match unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&disp as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } {
        Ok(()) => VerifiedDirRemovalOutcome::Removed,
        Err(e) => {
            let win32 = (e.code().0 as u32) & 0xFFFF;
            if win32 == 145 {
                // ERROR_DIR_NOT_EMPTY: kernel atomically preserved non-empty directory.
                VerifiedDirRemovalOutcome::NotEmptyPreserved
            } else {
                VerifiedDirRemovalOutcome::Failed(format!("{e}"))
            }
        }
    }
}

/// Whether Windows is sure not to put an item of `size` bytes in the Recycle Bin, with the drive's bin `settings` and
/// whether the drive is a fixed one: the bin is switched off, the item is bigger than the bin's set maximum, or the drive
/// has no bin (a network or removable drive). Windows then asks to delete it permanently. Only what is sure: a drive
/// without a set maximum says nothing (issue 1442).
pub fn bin_refuses(settings: crate::organize::BinSettings, fixed: bool, size: u64) -> bool {
    !fixed || settings.disabled || settings.max_bytes.is_some_and(|max| size > max)
}

/// Whether Windows will not recycle at least one of `paths` (see [`bin_refuses`]). Reads the items' sizes: not for the
/// interface thread.
pub fn bin_refuses_any(paths: &[PathBuf]) -> bool {
    paths.iter().any(|p| {
        let fixed = crate::organize::on_fixed_drive(p);
        if !fixed {
            return true;
        }
        let settings = crate::organize::bin_settings(p);
        settings.disabled
            || settings
                .max_bytes
                .is_some_and(|_| bin_refuses(settings, true, size_of(p).0))
    })
}

struct Done {
    path: PathBuf,
    is_dir: bool,
}

/// One item: its `$I` written first, then the item renamed to its `$R` name; when the rename fails the `$I` goes again and
/// `None` says the engine is to try.
fn recycle_one(
    p: &Path,
    original: &str,
    size: u64,
    deleted: u64,
    bin: &Path,
    seed: &mut u64,
) -> Option<Done> {
    let is_dir = std::fs::symlink_metadata(p).ok()?.is_dir();
    for _ in 0..20 {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let (r, i) = bin_names(p, &six_of(*seed >> 16));
        let (r, i) = (bin.join(r), bin.join(i));
        if r.exists() || i.exists() {
            continue;
        }
        // (create_new: never over another item's record)
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&i)
            .ok()?;
        if std::io::Write::write_all(&mut f, &info_bytes(size, deleted, original)).is_err() {
            drop(f);
            let _ = std::fs::remove_file(&i);
            return None;
        }
        drop(f);
        let (from, to) = (long_path(p), long_path(&r));
        // (no flags: a rename on the same drive, never over something, never a copy)
        if unsafe {
            MoveFileExW(
                PCWSTR(from.as_ptr()),
                PCWSTR(to.as_ptr()),
                MOVE_FILE_FLAGS(0),
            )
        }
        .is_ok()
        {
            return Some(Done { path: r, is_dir });
        }
        let _ = std::fs::remove_file(&i);
        return None;
    }
    None
}

/// `SHUpdateRecycleBinIcon`: Windows looks at the bins again and sets the bin's full / empty state, which the desktop's icon and
/// the bin's "Empty Recycle Bin" command read. The shell's own recycle calls it. shell32.dll exports it by name, but neither the
/// `windows` crate nor the SDK's shell32.lib has it, so it is looked up at run time.
fn update_bin_icon() {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::core::{s, w};
    unsafe {
        let module = GetModuleHandleW(w!("shell32.dll"))
            .or_else(|_| crate::dll_guard::load_system(w!("shell32.dll")));
        let Ok(module) = module else { return };
        if let Some(f) = GetProcAddress(module, s!("SHUpdateRecycleBinIcon")) {
            let f: unsafe extern "system" fn() = std::mem::transmute(f);
            f();
        }
    }
}

/// Tells the Recycle Bin's views and its icon (desktop, sidebar) that items came in or went out. Without the icon update File
/// Explorer kept showing an empty bin, with "Empty Recycle Bin" greyed out, after items had come in our way while it was empty
/// (Reddit, 2026-11-30: the change notifications alone did not do it).
pub(crate) fn notify_bin() {
    update_bin_icon();
    use windows::Win32::UI::Shell::{
        FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, SHCNE_UPDATEDIR, SHCNE_UPDATEITEM,
        SHCNF_IDLIST, SHChangeNotify, SHGetKnownFolderIDList,
    };
    if let Ok(pidl) = unsafe {
        SHGetKnownFolderIDList(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT.0 as u32, None)
    } {
        unsafe {
            SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_IDLIST, Some(pidl as *const _), None);
            SHChangeNotify(SHCNE_UPDATEITEM, SHCNF_IDLIST, Some(pidl as *const _), None);
            windows::Win32::System::Com::CoTaskMemFree(Some(pidl as *const _));
        }
    }
}

/// Tells open folder windows (Explorer's, the desktop) that the item is gone, as the engine does.
fn notify_gone(p: &Path, is_dir: bool) {
    use windows::Win32::UI::Shell::{SHCNE_DELETE, SHCNE_RMDIR, SHCNF_PATHW, SHChangeNotify};
    let w = wide(p);
    unsafe {
        SHChangeNotify(
            if is_dir { SHCNE_RMDIR } else { SHCNE_DELETE },
            SHCNF_PATHW,
            Some(w.as_ptr().cast()),
            None,
        )
    };
}

#[cfg(test)]
mod tests {
    /// Arke's Recycle Bin race (2026-12-08): what the bin holds is read from its records, and a folder's size is walked on several
    /// threads; both give what the slower ways gave.
    #[test]
    fn the_bin_and_the_items_are_measured_from_the_disk() {
        let dir = std::env::temp_dir().join(format!("rf-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("$IABC123.txt"),
            super::info_bytes(1000, 0, r"C:\a.txt"),
        )
        .unwrap();
        std::fs::write(dir.join("$IDEF456"), super::info_bytes(2500, 0, r"C:\b")).unwrap();
        std::fs::write(dir.join("$RABC123.txt"), [0u8; 77]).unwrap();
        assert_eq!(
            super::held_in(&dir),
            Some(3500),
            "the sizes the $I records give, not the $R items' own"
        );
        let tree = dir.join("tree");
        for f in 0..5 {
            let d = tree.join(format!("part {f}"));
            std::fs::create_dir_all(d.join("deeper")).unwrap();
            std::fs::write(d.join("a.bin"), vec![1u8; 100 + f]).unwrap();
            std::fs::write(d.join("deeper").join("b.bin"), vec![1u8; 10]).unwrap();
        }
        std::fs::write(tree.join("top.bin"), [1u8; 7]).unwrap();
        assert_eq!(super::size_of_parallel(&tree), super::size_of(&tree));
        assert_eq!(
            super::size_of(&tree),
            (7 + (100 + 101 + 102 + 103 + 104) + 5 * 10, false)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Issue 2833: an online only file was downloaded before it reached the bin.
    #[test]
    fn online_only_attributes_are_known() {
        assert!(super::online_only(0x400000));
        assert!(super::online_only(0x40000 | 0x20));
        assert!(super::online_only(0x1000));
        assert!(!super::online_only(0x20));
        assert!(!super::online_only(0));
    }

    /// Issue 1442: the card said "moving to the Recycle Bin" while Windows asked to delete an item permanently.
    #[test]
    fn bin_refuses_only_when_sure() {
        use super::bin_refuses;
        use crate::organize::BinSettings;
        let gb = 1024 * 1024 * 1024;
        let set = BinSettings {
            disabled: false,
            max_bytes: Some(10 * gb),
            drive_bytes: 500 * gb,
        };
        assert!(!bin_refuses(set, true, 2 * gb));
        assert!(bin_refuses(set, true, 11 * gb));
        assert!(bin_refuses(
            BinSettings {
                disabled: true,
                ..set
            },
            true,
            1
        ));
        // no bin on a network or removable drive
        assert!(bin_refuses(set, false, 1));
        // no set maximum: not sure, so nothing is said
        assert!(!bin_refuses(
            BinSettings {
                max_bytes: None,
                ..set
            },
            true,
            400 * gb
        ));
    }

    /// Reddit, 2026-11-30: after the icon update the bin's state in the registry (which the desktop icon and "Empty Recycle Bin"
    /// follow) is what Windows' own count says: full when it holds something, empty when not.
    #[test]
    fn the_bins_icon_state_follows_its_content_after_an_update() {
        use windows::Win32::UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW};
        super::update_bin_icon();
        let mut q = SHQUERYRBINFO {
            cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
            ..Default::default()
        };
        unsafe { SHQueryRecycleBinW(windows::core::PCWSTR::null(), &mut q) }.unwrap();
        let key = windows_registry::CURRENT_USER
            .open(r"Software\Microsoft\Windows\CurrentVersion\Explorer\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\DefaultIcon")
            .unwrap();
        let (now, full, empty) = (
            key.get_string("").unwrap(),
            key.get_string("full").unwrap(),
            key.get_string("empty").unwrap(),
        );
        assert_eq!(
            now.to_lowercase(),
            if q.i64NumItems > 0 { full } else { empty }.to_lowercase(),
            "{} items",
            q.i64NumItems
        );
    }

    /// a private security report: only a bin owned by its user (or the system) is used directly.
    #[test]
    fn only_a_bin_of_the_user_or_the_system_is_used() {
        let me = "S-1-5-21-1-2-3-1001";
        assert!(super::owned_by_user_or_system(Some(me), me));
        assert!(super::owned_by_user_or_system(Some("S-1-5-18"), me));
        assert!(super::owned_by_user_or_system(Some("S-1-5-32-544"), me));
        assert!(
            !super::owned_by_user_or_system(Some("S-1-5-21-1-2-3-1002"), me),
            "another user's folder"
        );
        assert!(
            !super::owned_by_user_or_system(None, me),
            "an owner that cannot be read"
        );
    }

    /// This user's own bin on the system drive passes the checks (when it exists).
    #[test]
    fn this_users_own_bin_passes() {
        let Some(sid) = crate::dock::startuser::current_sid() else {
            return;
        };
        let bin = std::path::PathBuf::from(format!(r"C:\$Recycle.Bin\{sid}"));
        if !bin.is_dir() {
            return;
        }
        assert!(
            !super::is_reparse(&bin)
                && !super::is_reparse(std::path::Path::new(r"C:\$Recycle.Bin"))
        );
        assert!(
            super::owned_by_user_or_system(crate::security::owner_sid(&bin).as_deref(), &sid),
            "{:?}",
            crate::security::owner_sid(&bin)
        );
    }

    use super::*;

    /// The record as Windows writes it: version 2, the size, the time, the length with the NUL, the path with the NUL.
    #[test]
    fn the_record_is_windows_own_format() {
        let b = info_bytes(1234, 0x01DB_0000_0000_0001, r"C:\a\ğ.txt");
        assert_eq!(&b[0..8], &2u64.to_le_bytes());
        assert_eq!(&b[8..16], &1234u64.to_le_bytes());
        assert_eq!(&b[16..24], &0x01DB_0000_0000_0001u64.to_le_bytes());
        let n = u32::from_le_bytes(b[24..28].try_into().unwrap()) as usize;
        assert_eq!(n, r"C:\a\ğ.txt".encode_utf16().count() + 1);
        assert_eq!(b.len(), 28 + n * 2);
        let units: Vec<u16> = b[28..]
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units[..n - 1]).unwrap(), r"C:\a\ğ.txt");
        assert_eq!(units[n - 1], 0);
    }

    #[test]
    fn names_keep_the_extension() {
        assert_eq!(
            bin_names(Path::new(r"C:\x\a.tar.gz"), "ABC123"),
            ("$RABC123.gz".into(), "$IABC123.gz".into())
        );
        assert_eq!(
            bin_names(Path::new(r"C:\x\folder"), "ABC123"),
            ("$RABC123".into(), "$IABC123".into())
        );
        let s = six_of(u64::MAX);
        assert_eq!(s.len(), 6);
        assert!(
            s.bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        );
    }

    #[test]
    fn only_drive_letter_paths() {
        assert_eq!(drive_root(Path::new(r"c:\a")), Some(r"C:\".into()));
        assert_eq!(drive_root(Path::new(r"\\?\D:\a")), Some(r"D:\".into()));
        assert_eq!(drive_root(Path::new(r"\\server\share\a")), None);
    }

    /// Astra-02: Isolated synthetic `$Recycle.Bin` roundtrip (`recycle_to_bin_dir` -> `recycle::restore_moved`)
    /// verifying v2 `$I`/`$R` record integrity and bit-for-bit SHA-256 preservation across nested
    /// Unicode/Arabic and binary files without touching the host user's real `$Recycle.Bin`.
    #[test]
    fn recycle_and_restore_roundtrip_preserves_sha256_hashes() {
        use sha2::{Digest, Sha256};

        fn sha256_of(p: &Path) -> [u8; 32] {
            Sha256::digest(std::fs::read(p).unwrap()).into()
        }

        let root = std::env::temp_dir().join(format!("rf-astra02-recycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("workspace");
        let bin = root.join("synthetic_bin");
        std::fs::create_dir_all(work.join("مشروع/sub")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();

        let f_ar = work.join("مشروع/تقرير_مهم.pdf");
        let f_nested = work.join("مشروع/sub/binary.dat");
        let f_lone = work.join("standalone_note.txt");
        let payload_bin: Vec<u8> = (0..262_144u32)
            .map(|i| ((i.wrapping_mul(73)) ^ (i >> 5)) as u8)
            .collect();
        std::fs::write(&f_ar, "محتوى عربي حساس للاختبار الاصطناعي".as_bytes()).unwrap();
        std::fs::write(&f_nested, &payload_bin).unwrap();
        std::fs::write(&f_lone, b"standalone synthetic content").unwrap();

        let expected_hashes = [
            (f_ar.clone(), sha256_of(&f_ar)),
            (f_nested.clone(), sha256_of(&f_nested)),
            (f_lone.clone(), sha256_of(&f_lone)),
        ];

        let targets = vec![work.join("مشروع"), f_lone.clone()];
        let sizes: Vec<u64> = targets.iter().map(|p| size_of_parallel(p).0).collect();
        let expected_bin_bytes: u64 = sizes.iter().sum();

        let tracker = Arc::new(Tracker::new(Box::new(|_, _, _| {}), Default::default()));
        let rest = recycle_to_bin_dir(&targets, &sizes, &bin, false, &tracker);
        assert!(
            rest.is_empty(),
            "all synthetic targets recycled cleanly: {rest:?}"
        );
        assert!(
            !work.join("مشروع").exists() && !f_lone.exists(),
            "originals moved out of workspace"
        );
        assert_eq!(
            held_in(&bin),
            Some(expected_bin_bytes),
            "$I v2 records report exact recycled byte total"
        );

        let pairs = tracker.results.lock().unwrap().clone();
        assert_eq!(pairs.len(), 2);
        let restored = crate::recycle::restore_moved(&pairs, &|| false);
        assert_eq!(
            restored,
            crate::recycle::Restored {
                done: 2,
                gone: 0,
                taken: Vec::new()
            }
        );
        assert_eq!(
            std::fs::read_dir(&bin).unwrap().count(),
            0,
            "both $R items and $I records cleaned from bin"
        );

        for (path, before_sha) in &expected_hashes {
            assert!(path.is_file(), "restored file exists: {}", path.display());
            assert_eq!(
                &sha256_of(path),
                before_sha,
                "SHA-256 mismatch after recycle/restore for {}",
                path.display()
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A folder of files goes to the real bin and comes back with Windows' own restore. Changes the user's Recycle Bin (one
    /// test folder in, then out again): run by hand,
    /// `cargo test -p rf-win --lib fastrecycle::tests::round_trip -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn round_trip() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("rf-fastrecycle-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        for i in 0..2000 {
            std::fs::write(
                dir.join("inner").join(format!("f{i}.txt")),
                format!("file {i}"),
            )
            .unwrap();
        }
        let tracker = Arc::new(Tracker::new(Box::new(|_, _, _| {}), Default::default()));
        let t = std::time::Instant::now();
        let rest = recycle(std::slice::from_ref(&dir), &tracker);
        eprintln!(
            "2000 files recycled in {:?}, left to the engine: {rest:?}",
            t.elapsed()
        );
        assert!(
            rest.is_empty(),
            "the drive of target\\ should take the fast way"
        );
        assert!(!dir.exists());
        let bin_path = tracker.results.lock().unwrap()[0].1.clone();
        let item = crate::recycle::list().unwrap().into_iter().find(|it| {
            it.parsing_path
                .eq_ignore_ascii_case(&bin_path.to_string_lossy())
        });
        let item = item.expect("Windows lists the item");
        eprintln!(
            "listed by Windows: {} from {} ({} bytes)",
            item.name, item.original_location, item.size
        );
        crate::recycle::restore(&[item]).unwrap();
        assert!(
            dir.join("inner").join("f1999.txt").is_file(),
            "restored by Windows"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
