//! Our own copy / move engine: many files at once with `CopyFile2` (attributes, times and
//! alternate data streams come along), instead of the shell engine's one-file-at-a-time
//! pipeline. Names that already exist at the destination are ours to handle too (like Files):
//! folders merge, and every clashing file is put to the user once, in one list (replace, skip
//! or keep both).
//!
//! * Moves on one volume are renames (instant); onto another volume a copy, after which each
//!   source file is deleted only once its copy checks out.
//! * "Replace" copies to a temporary name first and swaps it in at the end, so a failed or
//!   cancelled copy never costs the file that was there.
//! * Small files are spread over folders: threads writing into the same folder wait on its
//!   lock (20 000 files: ~3 400/s in folder order, ~6 500/s spread).
//! * Pause, a speed limit and byte-accurate progress run in CopyFile2's progress callback.
//! * Crash-safe: the planned job list goes to a journal (synced to disk) before the first byte
//!   is copied, and finished files are recorded as they complete. If the app dies mid-copy,
//!   [`interrupted`] finds the job on the next start and [`resume`] carries it on with the same
//!   decisions (conflicts aren't asked again); every file the journal or the destination says
//!   is done is re-checked against its source before it's skipped.
//!
//! Left to the shell engine, so behavior stays Explorer's where it matters: items containing
//! links / junctions, a folder into itself, paths that aren't plain file system paths, and
//! files that fail here (access denied, in use, …) — retried through the shell at the end,
//! which can ask for elevation.
//!
//! Blocking: call from a worker thread.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Storage::FileSystem::{
    COPY_FILE_FAIL_IF_EXISTS, COPY_FILE_RESTARTABLE, COPYFILE2_CALLBACK_CHUNK_FINISHED,
    COPYFILE2_EXTENDED_PARAMETERS, COPYFILE2_MESSAGE, COPYFILE2_MESSAGE_ACTION,
    COPYFILE2_PROGRESS_CANCEL, COPYFILE2_PROGRESS_CONTINUE, CopyFile2, FILE_ATTRIBUTE_COMPRESSED,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
};
#[cfg(test)]
use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, SetFileAttributesW};
use windows::core::PCWSTR;

use crate::fileops::{NoRoom, Tracker, Transfer};
use crate::wide::long_path;

/// Files above this size are copied unbuffered (no point filling the cache with them).
/// Files above this size are started first (they set the pace; small ones fill the gaps).
const BIG: u64 = 8 << 20;
/// With a journal, files above this size are copied restartably (Windows keeps the progress in
/// the target), so a copy cut off by a crash carries on mid-file instead of starting over. The
/// bookkeeping costs about 30 % (1 GB: 364 ms against 285 ms), and a file under 2 GB copies
/// again in about a second, so only the files where carrying on saves real time use it.
const RESTARTABLE_MIN: u64 = 2 << 30;
/// A rename counts like this many bytes of progress.
const RENAME_WEIGHT: u64 = 64 << 10;

/// How copies are checked after writing.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum Verify {
    #[default]
    Off,
    /// Same size and modification time.
    Quick,
    /// Same bytes, read back from the disk (not from the cache).
    Full,
}

/// A name that already exists at the destination.
#[derive(Clone, Debug)]
pub struct Conflict {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub src_dir: bool,
    pub dst_dir: bool,
    pub src_size: u64,
    pub dst_size: u64,
    pub src_time: Option<SystemTime>,
    pub dst_time: Option<SystemTime>,
}

impl Conflict {
    /// A file against a folder (or the other way round): it can't replace, only skip or keep both.
    pub fn mismatched(&self) -> bool {
        self.src_dir != self.dst_dir
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Resolve {
    Replace,
    Skip,
    KeepBoth,
    /// Kept beside the one there under this name ("Copy as…", discussion 1194). A name that is taken as well, or that is not a
    /// plain name, is numbered from there as KeepBoth numbers: never a replace.
    As(String),
}

/// A name that stays in the folder it is given for: not empty, no separator, no drive or stream colon, not "." or "..".
fn plain_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && n != "." && n != ".." && !n.contains(['\\', '/', ':']) && n == name
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    Copy,
    Rename,
}

/// One file to copy, or one item to rename into place.
#[derive(Clone, Debug)]
struct Job {
    src: PathBuf,
    dst: PathBuf,
    size: u64,
    op: Op,
    /// The destination exists and is to be replaced.
    replace: bool,
    /// A restartable copy cut off earlier: carry it on where it stopped.
    resume: bool,
    /// Kernel identity of `src` captured when the job was planned or reconfirmed (`B03-02`).
    expected_src_id: Option<NodeIdentity>,
    /// Exact kernel identity of `dst` captured when `Resolve::Replace` was approved (`B03-02`).
    approved_target_id: Option<NodeIdentity>,
}

/// Verified operation-owned `.rfpart` partial pinned open with `FILE_READ_DATA | DELETE` and
/// `share_mode(FILE_SHARE_READ)` from `resume()` validation until relocation into the controlled
/// per-run staging namespace (`B03-02`).
struct LockedResumedPartial {
    path: PathBuf,
    inode: (u32, u32, u32),
    hold: std::fs::File,
    /// Original `dwFileAttributes` if `READONLY` had to be temporarily cleared on our verified
    /// partial so Windows NT would grant `DELETE` access for handle-based relocation (`B03-02`).
    restore_readonly_attrs: Option<u32>,
}

/// Controlled per-parent staging directory created atomically with `SE_DACL_PROTECTED` and held
/// open without `FILE_SHARE_DELETE` throughout staging and commit (`B03-02`).
struct PinnedStageDir {
    path: PathBuf,
    inode: (u32, u32, u32),
    guard: Mutex<Option<std::fs::File>>,
}

impl Drop for PinnedStageDir {
    fn drop(&mut self) {
        let guard_file = match self.guard.lock() {
            Ok(mut g) => g.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        drop(guard_file);
        try_remove_empty_verified_dir(&self.path, self.inode);
    }
}

/// What a transfer will do, worked out before anything is written.
#[derive(Default)]
struct Plan {
    /// Folders to create (copies), parents first.
    dirs: Vec<PathBuf>,
    jobs: Vec<Job>,
    conflicts: Vec<(Conflict, Job)>,
    /// (source, destination) of every item this transfer creates, for undo.
    undo: Vec<(PathBuf, PathBuf)>,
    /// (source folder, its new copy): attributes are copied once the contents are in.
    new_dirs: Vec<(PathBuf, PathBuf)>,
    /// Pre-existing destination folders merged into (`(src_dir, dst_dir)`), verified before running jobs.
    merged_dirs: Vec<(PathBuf, PathBuf)>,
    /// Source folders whose contents are taken file by file (moves remove them when empty).
    src_dirs: Vec<PathBuf>,
    /// Original kernel `(volume_serial, file_index_high, file_index_low)` of each planned `src_dir`.
    src_dir_ids: std::collections::HashMap<PathBuf, (u32, u32, u32)>,
    /// Planned destination directory corresponding to each `src_dir`.
    src_to_dst_dirs: std::collections::HashMap<PathBuf, PathBuf>,
    /// Hard enumeration or metadata errors encountered during planning (`(path, error)`).
    plan_errors: Vec<(PathBuf, String)>,
    /// Durable journal write/sync errors encountered during planning or preflight (`B04-02`).
    journal_errors: Vec<String>,
    /// True when executing a resumed journal (existing plain directories created before crash are allowed).
    is_resumed: bool,
    /// Verified operation-owned partials pinned by open `HANDLE` from journal `"T"` records, keyed by `j.dst`.
    resumed_partials: std::collections::HashMap<PathBuf, LockedResumedPartial>,
    /// Top-level sources for the shell engine.
    whole: Vec<PathBuf>,
    /// Destination paths this plan writes (lowercase), so "keep both" picks a free name.
    taken: HashSet<String>,
    /// Bytes of the files that are replaced.
    replaced: u64,
}

/// Whether two paths are the same file or folder (volume serial and file index).
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    // (std opens long paths and resolves `..`; no access rights needed, folders too)
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let id = |p: &Path| -> Option<(u32, u32, u32)> {
        let f = std::fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(p)
            .ok()?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info) }.ok()?;
        Some((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    };
    matches!((id(a), id(b)), (Some(x), Some(y)) if x == y)
}

/// A folder's volume serial and, where the file system lists them, its items' file ids by name.
fn listed_ids(dir: &Path) -> Option<(u32, Option<HashMap<OsString, u128>>)> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{ERROR_NO_MORE_FILES, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ID_EXTD_DIR_INFO, FileIdExtdDirectoryInfo,
        FileIdExtdDirectoryRestartInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
    };
    const FILE_LIST_DIRECTORY: u32 = 1;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let f = std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
        .ok()?;
    let h = HANDLE(f.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(h, &mut info) }.ok()?;
    let mut ids = HashMap::new();
    // u64 elements: the records hold 8-byte fields
    let mut buf = vec![0u64; 8 * 1024];
    let mut class = FileIdExtdDirectoryRestartInfo;
    loop {
        if let Err(e) = unsafe {
            GetFileInformationByHandleEx(h, class, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32)
        } {
            let done =
                class == FileIdExtdDirectoryInfo && e.code() == ERROR_NO_MORE_FILES.to_hresult();
            return Some((info.dwVolumeSerialNumber, done.then_some(ids)));
        }
        class = FileIdExtdDirectoryInfo;
        let base = buf.as_ptr().cast::<u8>();
        let mut off = 0;
        loop {
            let e = unsafe { &*base.add(off).cast::<FILE_ID_EXTD_DIR_INFO>() };
            let name = unsafe {
                std::slice::from_raw_parts(e.FileName.as_ptr(), e.FileNameLength as usize / 2)
            };
            ids.insert(
                OsString::from_wide(name),
                u128::from_le_bytes(e.FileId.Identifier),
            );
            if e.NextEntryOffset == 0 {
                break;
            }
            off += e.NextEntryOffset as usize;
        }
    }
}

fn key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

pub(crate) fn is_reparse(m: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

/// Reason planning of a subtree stopped: either a reparse point (delegated whole to the shell)
/// or an enumeration/metadata I/O failure (surfaced as an error while preserving the subtree).
enum PlanAbort {
    ReparseLink,
    IoError { path: PathBuf, error: String },
}

#[cfg(test)]
thread_local! {
    static TEST_READ_DIR_FAIL_AT: std::cell::RefCell<Option<(PathBuf, usize)>> = const { std::cell::RefCell::new(None) };
    static TEST_MKDIR_FAIL_PATHS: std::cell::RefCell<HashSet<PathBuf>> = std::cell::RefCell::new(HashSet::new());
}

fn read_dir_checked(dir: &Path) -> std::io::Result<Vec<std::fs::DirEntry>> {
    #[cfg(test)]
    let fail_after = TEST_READ_DIR_FAIL_AT.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|(target, after)| (key(target) == key(dir)).then_some(*after))
    });
    #[cfg(not(test))]
    let fail_after: Option<usize> = None;

    if fail_after == Some(0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("injected read_dir failure at '{}'", dir.display()),
        ));
    }

    let rd = std::fs::read_dir(dir)?;
    let mut entries = Vec::new();
    for (idx, item) in rd.enumerate() {
        if fail_after.is_some_and(|limit| idx >= limit) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                format!(
                    "injected mid-enumeration read_dir failure at '{}' after {idx} entry(ies)",
                    dir.display()
                ),
            ));
        }
        entries.push(item?);
    }
    Ok(entries)
}

fn create_dir_checked(dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    {
        let denied =
            TEST_MKDIR_FAIL_PATHS.with(|slot| slot.borrow().iter().any(|p| key(p) == key(dir)));
        if denied {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("injected mkdir denial for '{}'", dir.display()),
            ));
        }
    }
    std::fs::create_dir(dir)
}

impl Plan {
    /// Plans one top-level source; on a link inside it, nothing of it is kept and it goes to
    /// the shell whole; on an enumeration or metadata failure, rolls back partial state and
    /// records an explicit planning error so the subtree is preserved intact.
    fn top(&mut self, src: &Path, dest_dir: &Path, rename: bool) {
        let Some(name) = src.file_name() else {
            self.whole.push(src.to_path_buf());
            return;
        };
        let dst = dest_dir.join(name);
        let meta = match std::fs::symlink_metadata(src) {
            Ok(m) if !is_reparse(&m) => m,
            Ok(_) => {
                self.whole.push(src.to_path_buf());
                return;
            }
            Err(e) => {
                self.plan_errors.push((src.to_path_buf(), e.to_string()));
                return;
            }
        };
        // a folder into itself or below itself: the shell refuses it with its own message
        if meta.is_dir() && inside(dest_dir, src) {
            self.whole.push(src.to_path_buf());
            return;
        }
        let saved_taken = self.taken.clone();
        let mut sub = Plan {
            taken: std::mem::take(&mut self.taken),
            ..Default::default()
        };
        match sub.visit(src, &dst, &meta, rename) {
            Ok(()) => {
                self.taken = std::mem::take(&mut sub.taken);
                self.dirs.extend(sub.dirs);
                self.jobs.extend(sub.jobs);
                self.conflicts.extend(sub.conflicts);
                self.undo.extend(sub.undo);
                self.new_dirs.extend(sub.new_dirs);
                self.merged_dirs.extend(sub.merged_dirs);
                self.src_dirs.extend(sub.src_dirs);
                self.src_dir_ids.extend(sub.src_dir_ids);
                self.src_to_dst_dirs.extend(sub.src_to_dst_dirs);
                self.plan_errors.extend(sub.plan_errors);
            }
            Err(PlanAbort::ReparseLink) => {
                // restore strictly what earlier inputs had already reserved
                self.taken = saved_taken;
                self.whole.push(src.to_path_buf());
            }
            Err(PlanAbort::IoError { path, error }) => {
                self.taken = saved_taken;
                self.plan_errors.push((path, error));
            }
        }
    }

    fn record_planned_src_dir(&mut self, src: &Path, dst: &Path) -> Result<(), PlanAbort> {
        let id = crate::fastdelete::dir_identity(src).map_err(|e| PlanAbort::IoError {
            path: src.to_path_buf(),
            error: e.to_string(),
        })?;
        self.src_dirs.push(src.to_path_buf());
        self.src_dir_ids.insert(src.to_path_buf(), id);
        self.src_to_dst_dirs
            .insert(src.to_path_buf(), dst.to_path_buf());
        Ok(())
    }

    fn visit(
        &mut self,
        src: &Path,
        dst: &Path,
        meta: &std::fs::Metadata,
        rename: bool,
    ) -> Result<(), PlanAbort> {
        self.visit_known(src, dst, meta, rename, None)
    }

    /// [`Plan::visit`] with what a merge's listings said of `dst`: its metadata, and whether it is `src` itself.
    fn visit_known(
        &mut self,
        src: &Path,
        dst: &Path,
        meta: &std::fs::Metadata,
        rename: bool,
        known: Option<(std::fs::Metadata, bool)>,
    ) -> Result<(), PlanAbort> {
        // already planned by another source of this transfer (same name from two folders)
        if self.taken.contains(&key(dst)) {
            let free = self.free_name(dst, meta.is_dir());
            return self.visit(src, &free, meta, rename);
        }
        let (there, same) = match known {
            Some((d, same)) => (Some(d), same),
            None => {
                let there = match std::fs::symlink_metadata(dst) {
                    Ok(m) => Some(m),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => {
                        return Err(PlanAbort::IoError {
                            path: dst.to_path_buf(),
                            error: e.to_string(),
                        });
                    }
                };
                let same = there.is_some() && same_file(src, dst);
                (there, same)
            }
        };
        // the destination IS the source, reached by another path (Z: and \\nas\share, a
        // junction, subst): nothing to do. As a conflict, "Replace" wrote the file over itself
        // and a move then deleted the "source", the only copy.
        if same {
            self.reserve_existing_tree(dst, meta);
            return Ok(());
        }
        match there {
            None if rename => {
                let src_id = capture_node_identity(src).ok_or_else(|| PlanAbort::IoError {
                    path: src.to_path_buf(),
                    error: "failed to capture source identity during planning".into(),
                })?;
                self.taken.insert(key(dst));
                self.jobs.push(Job {
                    src: src.into(),
                    dst: dst.into(),
                    size: RENAME_WEIGHT,
                    op: Op::Rename,
                    replace: false,
                    resume: false,
                    expected_src_id: Some(src_id),
                    approved_target_id: None,
                });
                self.undo.push((src.into(), dst.into()));
            }
            None if meta.is_dir() => {
                self.new_tree(src, dst)?;
                self.undo.push((src.into(), dst.into()));
            }
            None => {
                let src_id = capture_node_identity(src).ok_or_else(|| PlanAbort::IoError {
                    path: src.to_path_buf(),
                    error: "failed to capture source file identity during planning".into(),
                })?;
                self.taken.insert(key(dst));
                self.jobs.push(Job {
                    src: src.into(),
                    dst: dst.into(),
                    size: meta.len(),
                    op: Op::Copy,
                    replace: false,
                    resume: false,
                    expected_src_id: Some(src_id),
                    approved_target_id: None,
                });
                self.undo.push((src.into(), dst.into()));
            }
            // folder onto folder: merge, item by item
            Some(d) if meta.is_dir() && d.is_dir() && !is_reparse(&d) => {
                self.record_planned_src_dir(src, dst)?;
                self.merged_dirs.push((src.into(), dst.into()));
                let entries = read_dir_checked(src).map_err(|e| PlanAbort::IoError {
                    path: src.to_path_buf(),
                    error: e.to_string(),
                })?;
                let most = entries.len().saturating_mul(64);
                let listed: HashMap<OsString, std::fs::Metadata> = std::fs::read_dir(dst)
                    .map(|r| {
                        r.take(most + 1)
                            .flatten()
                            .filter_map(|de| {
                                let p = de.path();
                                Some((de.file_name(), std::fs::symlink_metadata(&p).ok()?))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let ids = (listed.len() <= most)
                    .then(|| listed_ids(src).zip(listed_ids(dst)))
                    .flatten();
                let one_file = |name: &OsString| -> Option<bool> {
                    let ((sv, s), (dv, d)) = ids.as_ref()?;
                    if sv != dv {
                        return Some(false);
                    }
                    let (a, b) = (*s.as_ref()?.get(name)?, *d.as_ref()?.get(name)?);
                    let real = |x: u128| x != 0 && x != u128::MAX && x != u64::MAX as u128;
                    (real(a) && real(b)).then_some(a == b)
                };
                for e in entries {
                    let ep = e.path();
                    let name = e.file_name();
                    let m = std::fs::symlink_metadata(&ep).map_err(|err| PlanAbort::IoError {
                        path: ep.clone(),
                        error: err.to_string(),
                    })?;
                    if is_reparse(&m) {
                        return Err(PlanAbort::ReparseLink);
                    }
                    let known = listed
                        .get(&name)
                        .and_then(|dm| Some((dm.clone(), one_file(&name)?)));
                    self.visit_known(&ep, &dst.join(&name), &m, rename, known)?;
                }
            }
            Some(d) => {
                use std::os::windows::fs::MetadataExt;
                let src_id = capture_node_identity(src).ok_or_else(|| PlanAbort::IoError {
                    path: src.to_path_buf(),
                    error: "failed to capture conflict source identity".into(),
                })?;
                let dst_id = (!is_reparse(&d))
                    .then(|| capture_node_identity(dst))
                    .flatten();
                let c = Conflict {
                    src: src.into(),
                    dst: dst.into(),
                    src_dir: meta.is_dir(),
                    dst_dir: d.is_dir(),
                    src_size: if meta.is_dir() { 0 } else { meta.len() },
                    dst_size: if d.is_dir() { 0 } else { d.file_size() },
                    src_time: meta.modified().ok(),
                    dst_time: d.modified().ok(),
                };
                if meta.is_dir() {
                    // walked now, so a link or unreadable directory inside is found before anything is asked
                    check_tree(src)?;
                }
                let size = if rename { RENAME_WEIGHT } else { meta.len() };
                self.conflicts.push((
                    c,
                    Job {
                        src: src.into(),
                        dst: dst.into(),
                        size,
                        op: if rename { Op::Rename } else { Op::Copy },
                        replace: false,
                        resume: false,
                        expected_src_id: Some(src_id),
                        approved_target_id: dst_id,
                    },
                ));
            }
        }
        Ok(())
    }

    /// A whole new folder: its folders and files (copies).
    fn new_tree(&mut self, src: &Path, dst: &Path) -> Result<(), PlanAbort> {
        self.record_planned_src_dir(src, dst)?;
        self.taken.insert(key(dst));
        self.dirs.push(dst.into());
        self.new_dirs.push((src.into(), dst.into()));
        let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
        while let Some((from, to)) = stack.pop() {
            let entries = read_dir_checked(&from).map_err(|e| PlanAbort::IoError {
                path: from.clone(),
                error: e.to_string(),
            })?;
            for e in entries {
                let a = e.path();
                let m = std::fs::symlink_metadata(&a).map_err(|err| PlanAbort::IoError {
                    path: a.clone(),
                    error: err.to_string(),
                })?;
                if is_reparse(&m) {
                    return Err(PlanAbort::ReparseLink);
                }
                let b = to.join(e.file_name());
                if m.is_dir() {
                    self.record_planned_src_dir(&a, &b)?;
                    self.taken.insert(key(&b));
                    self.dirs.push(b.clone());
                    self.new_dirs.push((a.clone(), b.clone()));
                    stack.push((a, b));
                } else {
                    let src_id = capture_node_identity(&a).ok_or_else(|| PlanAbort::IoError {
                        path: a.clone(),
                        error: "failed to capture source file identity during folder walk".into(),
                    })?;
                    self.taken.insert(key(&b));
                    self.jobs.push(Job {
                        src: a,
                        dst: b,
                        size: m.len(),
                        op: Op::Copy,
                        replace: false,
                        resume: false,
                        expected_src_id: Some(src_id),
                        approved_target_id: None,
                    });
                }
            }
        }
        Ok(())
    }

    /// Reserves `dst` (and its existing entries when `meta` is a plain folder) so no subsequent
    /// input of the same logical operation can overwrite an item already standing at `dst`.
    fn reserve_existing_tree(&mut self, dst: &Path, meta: &std::fs::Metadata) {
        self.taken.insert(key(dst));
        if !meta.is_dir() || is_reparse(meta) {
            return;
        }
        let mut stack = vec![dst.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = match read_dir_checked(&dir) {
                Ok(v) => v,
                Err(e) => {
                    self.plan_errors.push((dir, e.to_string()));
                    continue;
                }
            };
            for e in entries {
                let p = e.path();
                self.taken.insert(key(&p));
                match std::fs::symlink_metadata(&p) {
                    Ok(m) if m.is_dir() && !is_reparse(&m) => stack.push(p),
                    Ok(_) => {}
                    Err(err) => self.plan_errors.push((p, err.to_string())),
                }
            }
        }
    }

    /// Applies the user's answers to the conflicts.
    fn resolve(&mut self, answers: &[Resolve]) {
        let conflicts = std::mem::take(&mut self.conflicts);
        for ((c, mut job), r) in conflicts.into_iter().zip(answers.iter().cloned()) {
            let mut r = if r == Resolve::Replace && c.mismatched() {
                Resolve::KeepBoth
            } else {
                r
            };
            // Two sources of one name into one destination (issue 2190): the first "replace"
            // takes the name; a second would write over it, and a move would then delete both
            // sources leaving one file. It is kept beside it, as "keep both" does.
            if r == Resolve::Replace && self.taken.contains(&key(&job.dst)) {
                r = Resolve::KeepBoth;
            }
            match r {
                Resolve::Skip => {}
                Resolve::Replace => {
                    job.replace = true;
                    self.replaced += c.dst_size;
                    self.taken.insert(key(&job.dst));
                    self.undo.push((job.src.clone(), job.dst.clone()));
                    self.jobs.push(job);
                }
                Resolve::KeepBoth | Resolve::As(_) => {
                    let wanted = match &r {
                        Resolve::As(name) if plain_name(name) => Some(c.dst.with_file_name(name)),
                        _ => None,
                    };
                    let dst = match wanted {
                        Some(w)
                            if !self.taken.contains(&key(&w))
                                && std::fs::symlink_metadata(&w).is_err() =>
                        {
                            w
                        }
                        Some(w) => self.free_name(&w, c.src_dir),
                        None => self.free_name(&c.dst, c.src_dir),
                    };
                    if job.op == Op::Rename || !c.src_dir {
                        self.taken.insert(key(&dst));
                        self.undo.push((job.src.clone(), dst.clone()));
                        self.jobs.push(Job {
                            dst,
                            replace: false,
                            approved_target_id: None,
                            ..job
                        });
                    } else {
                        let saved_taken = self.taken.clone();
                        let mut sub = Plan {
                            taken: std::mem::take(&mut self.taken),
                            ..Default::default()
                        };
                        match sub.new_tree(&c.src, &dst) {
                            Ok(()) => {
                                self.taken = std::mem::take(&mut sub.taken);
                                self.dirs.extend(sub.dirs);
                                self.jobs.extend(sub.jobs);
                                self.new_dirs.extend(sub.new_dirs);
                                self.src_dirs.extend(sub.src_dirs);
                                self.src_dir_ids.extend(sub.src_dir_ids);
                                self.src_to_dst_dirs.extend(sub.src_to_dst_dirs);
                                self.undo.push((c.src.clone(), dst));
                            }
                            Err(PlanAbort::ReparseLink) => {
                                self.taken = saved_taken;
                                self.whole.push(c.src);
                            }
                            Err(PlanAbort::IoError { path, error }) => {
                                self.taken = saved_taken;
                                self.plan_errors.push((path, error));
                            }
                        }
                    }
                }
            }
        }
    }

    /// "name (2).ext", "name (3).ext", … : the first that neither exists nor is planned.
    fn free_name(&self, dst: &Path, is_dir: bool) -> PathBuf {
        let dir = dst.parent().unwrap_or(Path::new(""));
        let name = dst
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 && !is_dir => (name[..i].to_string(), name[i..].to_string()),
            _ => (name.clone(), String::new()),
        };
        (2..)
            .map(|n| dir.join(format!("{stem} ({n}){ext}")))
            .find(|p| !self.taken.contains(&key(p)) && std::fs::symlink_metadata(p).is_err())
            .expect("a free name")
    }
}

/// Errors if there is a link, junction, or unreadable directory anywhere under `dir`.
fn check_tree(dir: &Path) -> Result<(), PlanAbort> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let entries = read_dir_checked(&d).map_err(|e| PlanAbort::IoError {
            path: d.clone(),
            error: e.to_string(),
        })?;
        for e in entries {
            let ep = e.path();
            let m = std::fs::symlink_metadata(&ep).map_err(|err| PlanAbort::IoError {
                path: ep.clone(),
                error: err.to_string(),
            })?;
            if is_reparse(&m) {
                return Err(PlanAbort::ReparseLink);
            }
            if m.is_dir() {
                stack.push(ep);
            }
        }
    }
    Ok(())
}

/// Plans `sources` into `dest_dir`: what goes where, and what clashes.
#[cfg(test)]
fn plan(sources: &[PathBuf], dest_dir: &Path, rename: bool) -> Plan {
    plan_with_reserved(sources, dest_dir, rename, &HashSet::new())
}

/// Plans `sources` into `dest_dir` while honoring destination paths already claimed by earlier
/// phases/inputs of the same logical transfer operation (`reserved`).
fn plan_with_reserved(
    sources: &[PathBuf],
    dest_dir: &Path,
    rename: bool,
    reserved: &HashSet<String>,
) -> Plan {
    let mut p = Plan {
        taken: reserved.clone(),
        ..Default::default()
    };
    for s in sources {
        p.top(s, dest_dir, rename);
    }
    p
}

/// Big files first, then the rest taken from each folder in turn.
fn order(jobs: Vec<Job>) -> Vec<Job> {
    let (mut big, small): (Vec<Job>, Vec<Job>) = jobs.into_iter().partition(|j| j.size >= BIG);
    big.sort_by_key(|j| std::cmp::Reverse(j.size));
    let mut folders: Vec<std::collections::VecDeque<Job>> = Vec::new();
    let mut at: std::collections::HashMap<PathBuf, usize> = Default::default();
    for j in small {
        let parent = j.dst.parent().map(Path::to_path_buf).unwrap_or_default();
        let ix = *at.entry(parent).or_insert_with(|| {
            folders.push(Default::default());
            folders.len() - 1
        });
        folders[ix].push_back(j);
    }
    let mut out = big;
    loop {
        let before = out.len();
        for q in folders.iter_mut() {
            if let Some(j) = q.pop_front() {
                out.push(j);
            }
        }
        if out.len() == before {
            break;
        }
    }
    out
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StageWritePhase {
    FreshHandle,
    FreshRestartable,
    ResumeCarryOn,
    FallbackHandle,
    FallbackRestartable,
}

#[cfg(test)]
#[derive(Default)]
struct StageTestHooks<'a> {
    /// Fired synchronously on the worker thread AFTER staging allocation (or after `resume()`
    /// partial validation) and BEFORE writing bytes (`(phase, src, dst, stage_path)`).
    on_before_stage_write: Option<&'a (dyn Fn(StageWritePhase, &Path, &Path, &Path) + Send + Sync)>,
    /// Fired synchronously on the worker thread AFTER queueing/staging and BEFORE final
    /// destination rename/replacement (`(op, src, dst, replace)`).
    on_before_final_commit: Option<&'a (dyn Fn(Op, &Path, &Path, bool) + Send + Sync)>,
    /// Simulates a destination filesystem (such as FAT32/exFAT) that does not support NTFS
    /// named alternate data streams (`B04-01`).
    simulate_unsupported_streams_on_dst: Option<&'a (dyn Fn(&Path) -> bool + Send + Sync)>,
    /// Deterministic seam fired right AFTER the approved replacement target was moved aside to
    /// `aside_path` (with `"RA"` durably synced) and BEFORE `commit_handle` is published to `dst`
    /// (`B04-02`). Returning `true` simulates an abrupt process interruption at that exact seam.
    interrupt_after_target_moved_aside:
        Option<&'a (dyn Fn(Op, &Path, &Path, &Path) -> bool + Send + Sync)>,
    /// Deterministically fails journal `record`/`sync` calls whose record tag matches (`"START"`,
    /// `"T"`, `"TR"`, `"RA"`, `"RC"`, `"F"`, or `"SYNC"`) (`B04-02`).
    fail_journal_tag: Option<&'a (dyn Fn(&str) -> bool + Send + Sync)>,
    /// Deterministically fails `rename_handle_no_replace(commit_handle, &j.dst)` AFTER the old
    /// target was moved aside so rollback & attribute-restore error paths execute deterministically (`B04-02`).
    fail_publish_after_aside: Option<&'a (dyn Fn(&Path) -> bool + Send + Sync)>,
    /// Deterministically fails restoring original `READONLY` attributes on `target_handle` (`B04-02`).
    fail_target_attr_restore: Option<&'a (dyn Fn(&Path) -> bool + Send + Sync)>,
    /// Deterministically fails final `FileDispositionInfo` deletion of `target_handle` at `aside_path`
    /// after publication succeeds (`B04-02`).
    fail_aside_disposition: Option<&'a (dyn Fn(&Path) -> bool + Send + Sync)>,
}

/// Progress, pause, speed limit and cancel, shared by the copy threads.
struct Run<'a> {
    tracker: &'a Tracker,
    /// In temporary names (".name.<tag>.rfpart"): the journal's id, else an unpredictable per-run nonce.
    tag: String,
    /// True when executing a destructive `Transfer::Move` (enforces full source identity stability).
    is_move: bool,
    /// Top-level destination root for ancestor reparse-point checks.
    dest_root: PathBuf,
    /// Top-level planned source roots for ancestor reparse-point checks.
    src_roots: Vec<PathBuf>,
    /// Journaled: big copies between local paths can be restarted mid-file.
    restartable: bool,
    /// Active journal + original journal job index mapping so newly allocated `.rfpart` inodes are recorded before data writes.
    journal_ctx: Option<(&'a Jr, &'a [usize])>,
    /// Verified operation-owned partials from an interrupted run, pinned by open `HANDLE` until relocated into `.rfstage-*`.
    resumed_partials: std::collections::HashMap<PathBuf, Mutex<Option<LockedResumedPartial>>>,
    /// Controlled `SE_DACL_PROTECTED` per-parent staging directories pinned open without `FILE_SHARE_DELETE`.
    stage_dirs: Mutex<std::collections::HashMap<PathBuf, Arc<PinnedStageDir>>>,
    #[cfg(test)]
    stage_hooks: Option<&'a StageTestHooks<'a>>,
    total: u64,
    done: AtomicU64,
    /// Turned non-zero to stop CopyFile2 (it removes the partial file).
    cancel: AtomicI32,
    /// Speed limit clock: (since, bytes counted since then).
    clock: Mutex<(Instant, u64)>,
    last_report: Mutex<Instant>,
}

impl Run<'_> {
    fn cancelled(&self) -> bool {
        if self.tracker.cancel.load(Ordering::Relaxed) {
            self.cancel.store(1, Ordering::Relaxed);
        }
        self.cancel.load(Ordering::Relaxed) != 0
    }

    /// Blocks while paused; the paused time doesn't count against the speed limit.
    fn wait_if_paused(&self) {
        if !self.tracker.paused.load(Ordering::Relaxed) {
            return;
        }
        let from = Instant::now();
        while self.tracker.paused.load(Ordering::Relaxed) && !self.cancelled() {
            std::thread::sleep(Duration::from_millis(100));
        }
        let mut c = self.clock.lock().unwrap();
        c.0 += from.elapsed();
    }

    fn add(&self, bytes: u64, name: Option<&Path>) {
        self.done.fetch_add(bytes, Ordering::Relaxed);
        let limit = self.tracker.limit.load(Ordering::Relaxed);
        if limit > 0 {
            let wait = {
                let mut c = self.clock.lock().unwrap();
                c.1 += bytes;
                let due = Duration::from_secs_f64(c.1 as f64 / limit as f64);
                due.saturating_sub(c.0.elapsed())
            };
            if !wait.is_zero() {
                std::thread::sleep(wait.min(Duration::from_millis(500)));
            }
        }
        let mut last = self.last_report.lock().unwrap();
        if last.elapsed() >= Duration::from_millis(50) {
            *last = Instant::now();
            drop(last);
            self.report(name);
        }
    }

    fn report(&self, name: Option<&Path>) {
        let d = self.done.load(Ordering::Relaxed).min(self.total);
        let permille = (d as u128 * 1000 / self.total.max(1) as u128) as u32;
        // the bytes first: the interface reads them when the report below reaches it
        self.tracker.bytes.set(d, self.total);
        (self.tracker.on_progress)(
            1000,
            permille,
            name.and_then(|n| n.file_name())
                .map(|n| n.to_string_lossy().into_owned()),
        );
    }

    fn take_resumed_partial(&self, dst: &Path) -> Option<LockedResumedPartial> {
        self.resumed_partials.get(dst)?.lock().unwrap().take()
    }

    fn record_partial_for_slot_checked(
        &self,
        job_slot: usize,
        part_path: &Path,
        inode: (u32, u32, u32),
    ) -> std::io::Result<()> {
        #[cfg(test)]
        if self.journal_tag_fails_in_test("T") {
            return Err(std::io::Error::other(
                "injected journal 'T' write/sync failure",
            ));
        }
        if let Some((jr, ix)) = &self.journal_ctx {
            if let Some(&orig_ix) = ix.get(job_slot) {
                jr.record_partial_checked(orig_ix, part_path, inode)?;
            }
        }
        Ok(())
    }

    fn record_partial_relocation_for_slot_checked(
        &self,
        job_slot: usize,
        old_part_path: &Path,
        new_part_path: &Path,
        inode: (u32, u32, u32),
    ) -> std::io::Result<()> {
        #[cfg(test)]
        if self.journal_tag_fails_in_test("TR") {
            return Err(std::io::Error::other(
                "injected journal 'TR' relocation sync failure",
            ));
        }
        if let Some((jr, ix)) = &self.journal_ctx {
            if let Some(&orig_ix) = ix.get(job_slot) {
                jr.record_partial_relocation_checked(orig_ix, old_part_path, new_part_path, inode)?;
            }
        }
        Ok(())
    }

    fn record_replace_aside_for_slot_checked(
        &self,
        job_slot: usize,
        dst_path: &Path,
        aside_path: &Path,
        approved_target_id: NodeIdentity,
        orig_attrs: u32,
        commit_id: NodeIdentity,
    ) -> std::io::Result<()> {
        #[cfg(test)]
        if self.journal_tag_fails_in_test("RA") {
            return Err(std::io::Error::other(
                "injected journal 'RA' replace-aside sync failure",
            ));
        }
        if let Some((jr, ix)) = &self.journal_ctx {
            if let Some(&orig_ix) = ix.get(job_slot) {
                return jr.record_replace_aside_checked(
                    orig_ix,
                    dst_path,
                    aside_path,
                    approved_target_id,
                    orig_attrs,
                    commit_id,
                );
            }
        }
        // Unjournaled fallback (`JOURNAL_DIR` unset): persist an `fsync`-flushed sidecar recovery
        // record alongside `aside_path` BEFORE moving the existing destination file aside (`B04-02`).
        write_unjournaled_aside_sidecar(
            dst_path,
            aside_path,
            approved_target_id,
            orig_attrs,
            commit_id,
        )
    }

    fn clear_replace_aside_for_slot_checked(
        &self,
        job_slot: usize,
        aside_path: &Path,
    ) -> std::io::Result<()> {
        #[cfg(test)]
        if self.journal_tag_fails_in_test("RC") {
            return Err(std::io::Error::other(
                "injected journal 'RC' replace-clear failure",
            ));
        }
        if let Some((jr, ix)) = &self.journal_ctx {
            if let Some(&orig_ix) = ix.get(job_slot) {
                return jr.record_replace_cleared_checked(orig_ix);
            }
        }
        remove_unjournaled_aside_sidecar(aside_path);
        Ok(())
    }

    fn src_has_reparse_ancestor(&self, src_path: &Path) -> bool {
        if self.src_roots.is_empty() {
            return false;
        }
        let root = source_root_for(src_path, &self.src_roots);
        crate::fastdelete::has_reparse_between(&root, src_path)
    }

    fn dst_parent_has_reparse_ancestor(&self, dst_parent: &Path) -> bool {
        !self.dest_root.as_os_str().is_empty()
            && inside(dst_parent, &self.dest_root)
            && crate::fastdelete::has_reparse_between(&self.dest_root, dst_parent)
    }

    /// Atomically creates (once per `dst_parent` per `Run`) a brand-new controlled staging directory
    /// `<dst_parent>\.rfstage-<tag>-<nonce>` protected by `SE_DACL_PROTECTED` and pinned open without
    /// `FILE_SHARE_DELETE` (`B03-02`). Never adopts a pre-existing directory.
    fn ensure_controlled_stage_dir(
        &self,
        dst_parent: &Path,
    ) -> Result<Arc<PinnedStageDir>, JobError> {
        if self.dst_parent_has_reparse_ancestor(dst_parent) {
            return Err(JobError::Safety(format!(
                "destination parent '{}' ancestor became a reparse point",
                dst_parent.display()
            )));
        }
        let _ = crate::fastdelete::dir_identity(dst_parent).map_err(|e| {
            JobError::Safety(format!(
                "destination parent '{}' failed plain-directory verification: {e}",
                dst_parent.display()
            ))
        })?;
        let norm_key = PathBuf::from(key(dst_parent));
        let mut map = self.stage_dirs.lock().unwrap();
        if let Some(existing) = map.get(&norm_key) {
            let still_valid = existing
                .guard
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|g| crate::fastdelete::dir_identity_of_handle(g).ok())
                == Some(existing.inode);
            if !still_valid {
                return Err(JobError::Safety(format!(
                    "controlled staging directory '{}' lost plain-directory identity",
                    existing.path.display()
                )));
            }
            return Ok(existing.clone());
        }
        for _ in 0..32 {
            let candidate =
                dst_parent.join(format!(".rfstage-{}-{}", self.tag, next_stage_nonce()));
            match create_protected_stage_dir(&candidate) {
                Ok((guard_file, inode)) => {
                    if self.dst_parent_has_reparse_ancestor(&candidate) {
                        drop(guard_file);
                        try_remove_empty_verified_dir(&candidate, inode);
                        return Err(JobError::Safety(format!(
                            "destination parent '{}' redirected during staging setup",
                            dst_parent.display()
                        )));
                    }
                    let pinned = Arc::new(PinnedStageDir {
                        path: candidate,
                        inode,
                        guard: Mutex::new(Some(guard_file)),
                    });
                    map.insert(norm_key, pinned.clone());
                    return Ok(pinned);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_to_job_error(e)),
            }
        }
        Err(JobError::Safety(format!(
            "unable to create collision-free controlled staging directory in '{}'",
            dst_parent.display()
        )))
    }

    #[cfg(test)]
    fn fire_before_stage_write(
        &self,
        phase: StageWritePhase,
        src: &Path,
        dst: &Path,
        stage_path: &Path,
    ) {
        if let Some(hooks) = self.stage_hooks {
            if let Some(cb) = hooks.on_before_stage_write {
                cb(phase, src, dst, stage_path);
            }
        }
    }

    #[cfg(test)]
    fn fire_before_final_commit(&self, op: Op, src: &Path, dst: &Path, replace: bool) {
        if let Some(hooks) = self.stage_hooks {
            if let Some(cb) = hooks.on_before_final_commit {
                cb(op, src, dst, replace);
            }
        }
    }

    #[cfg(test)]
    fn dst_rejects_named_streams_in_test(&self, dst: &Path) -> bool {
        self.stage_hooks
            .and_then(|h| h.simulate_unsupported_streams_on_dst)
            .is_some_and(|pred| pred(dst))
    }

    #[cfg(test)]
    fn should_interrupt_after_move_aside(
        &self,
        op: Op,
        src: &Path,
        dst: &Path,
        aside_path: &Path,
    ) -> bool {
        self.stage_hooks
            .and_then(|h| h.interrupt_after_target_moved_aside)
            .is_some_and(|pred| pred(op, src, dst, aside_path))
    }

    #[cfg(test)]
    fn journal_tag_fails_in_test(&self, tag: &str) -> bool {
        self.stage_hooks
            .and_then(|h| h.fail_journal_tag)
            .is_some_and(|pred| pred(tag))
    }

    #[cfg(test)]
    fn fail_publish_after_aside_in_test(&self, dst: &Path) -> bool {
        self.stage_hooks
            .and_then(|h| h.fail_publish_after_aside)
            .is_some_and(|pred| pred(dst))
    }

    #[cfg(test)]
    fn fail_target_attr_restore_in_test(&self, dst: &Path) -> bool {
        self.stage_hooks
            .and_then(|h| h.fail_target_attr_restore)
            .is_some_and(|pred| pred(dst))
    }

    #[cfg(test)]
    fn fail_aside_disposition_in_test(&self, dst: &Path) -> bool {
        self.stage_hooks
            .and_then(|h| h.fail_aside_disposition)
            .is_some_and(|pred| pred(dst))
    }
}

/// CopyFile2's per-file callback context.
struct FileCtx<'a> {
    run: &'a Run<'a>,
    name: &'a Path,
    sent: Cell<u64>,
    /// For fresh/fallback `CopyFile2(..., COPY_FILE_FAIL_IF_EXISTS | COPY_FILE_RESTARTABLE)`, captures
    /// the newly `CREATE_NEW`-created staging inode on the first callback while `CopyFile2` holds its
    /// exclusive handle open inside `.rfstage-*` (`B03-02`, `B04-02`).
    stage_record: Option<(
        &'a Path,
        usize,
        &'a AtomicBool,
        &'a Mutex<Option<(u32, u32, u32)>>,
        &'a Mutex<Option<String>>,
    )>,
}

unsafe extern "system" fn on_chunk(
    msg: *const COPYFILE2_MESSAGE,
    ctx: *const core::ffi::c_void,
) -> COPYFILE2_MESSAGE_ACTION {
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, COPYFILE2_CALLBACK_STREAM_STARTED, FILE_ATTRIBUTE_DIRECTORY,
        GetFileInformationByHandle,
    };
    // SAFETY: CopyFile2 calls back on the copying thread while `ctx` (a FileCtx on that
    // thread's stack) is alive.
    let (msg, ctx) = unsafe { (&*msg, &*(ctx as *const FileCtx)) };
    // CRITICAL (`B03-02`): `CopyFile2` invokes `on_chunk` with `COPYFILE2_CALLBACK_PHASE_START`
    // (`PREPARE_SOURCE` / `PREPARE_DEST`) *before* `COPY_FILE_FAIL_IF_EXISTS` opens `stage_path`.
    // Never probe `stage_path` by pathname during `PHASE_START` (which would either fail with
    // `NotFound` or worse, adopt a pre-existing intruder's inode before `PREPARE_DEST` rejects it).
    // Capture the inode strictly on `COPYFILE2_CALLBACK_STREAM_STARTED` directly from `CopyFile2`'s
    // newly created `hDestinationFile` kernel `HANDLE`.
    if msg.Type == COPYFILE2_CALLBACK_STREAM_STARTED {
        if let Some((stage_path, job_slot, recorded_flag, recorded_inode, journal_err)) =
            ctx.stage_record
        {
            if !recorded_flag.swap(true, Ordering::Relaxed) {
                let h_dst = unsafe { msg.Info.StreamStarted.hDestinationFile };
                let mut info = BY_HANDLE_FILE_INFORMATION::default();
                if !h_dst.is_invalid()
                    && unsafe { GetFileInformationByHandle(h_dst, &mut info) }.is_ok()
                    && (info.dwFileAttributes
                        & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0))
                        == 0
                {
                    let inode = (
                        info.dwVolumeSerialNumber,
                        info.nFileIndexHigh,
                        info.nFileIndexLow,
                    );
                    *recorded_inode.lock().unwrap() = Some(inode);
                    if let Err(e) = ctx
                        .run
                        .record_partial_for_slot_checked(job_slot, stage_path, inode)
                    {
                        *journal_err.lock().unwrap() = Some(e.to_string());
                        return COPYFILE2_PROGRESS_CANCEL;
                    }
                }
            }
        }
    }
    if msg.Type == COPYFILE2_CALLBACK_CHUNK_FINISHED {
        let total = unsafe { msg.Info.ChunkFinished.uliTotalBytesTransferred };
        let delta = total.saturating_sub(ctx.sent.replace(total));
        ctx.run.add(delta, Some(ctx.name));
    }
    ctx.run.wait_if_paused();
    if ctx.run.cancelled() {
        COPYFILE2_PROGRESS_CANCEL
    } else {
        COPYFILE2_PROGRESS_CONTINUE
    }
}

/// A handle on `src` held while it is copied, that lets it be read and written but not deleted, moved or renamed: issue 608, a
/// source deleted mid-copy (CopyFile2 lets it go) was copied on to the end and only then reported missing. Now deleting it says it is
/// in use, as Explorer does while it copies a file. It has read access, never used: a handle with attributes access alone keeps no
/// sharing, so it would hold nothing. `None` when it can't be had, and the copy goes on without it.
fn hold_source(src: &Path) -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ_WRITE: u32 = 1 | 2;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ_WRITE)
        .open(src)
        .ok()
}

/// Sources at least this big are held while they are copied ([`hold_source`]).
const HOLD_MIN: u64 = 1 << 20;

#[cfg(test)]
struct TestRestartableMinGlobal(Mutex<Option<u64>>);

#[cfg(test)]
struct TestRestartableMinRef<'a>(&'a Mutex<Option<u64>>);

#[cfg(test)]
impl TestRestartableMinRef<'_> {
    fn get(&self) -> Option<u64> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn set(&self, v: Option<u64>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = v;
    }
}

#[cfg(test)]
impl TestRestartableMinGlobal {
    fn with<R>(&self, f: impl FnOnce(TestRestartableMinRef<'_>) -> R) -> R {
        f(TestRestartableMinRef(&self.0))
    }
}

#[cfg(test)]
static TEST_RESTARTABLE_MIN: TestRestartableMinGlobal = TestRestartableMinGlobal(Mutex::new(None));

fn restartable_threshold() -> u64 {
    #[cfg(test)]
    if let Some(v) = TEST_RESTARTABLE_MIN.with(|c| c.get()) {
        return v;
    }
    RESTARTABLE_MIN
}

/// Restartable copies use smaller chunks and are much slower with an SMB source or destination (issue 938).
/// A network copy cut off by a crash starts that file over; the journal still skips completed files.
fn copies_restartably(journal: bool, size: u64, src: &Path, dst: &Path) -> bool {
    journal
        && size >= restartable_threshold()
        && !crate::drives::is_network_path(src)
        && !crate::drives::is_network_path(dst)
}

/// Failure classification for a single job (`B03-02`, `B04-01`, `B04-02`).
#[derive(Debug)]
enum JobError {
    /// Ordinary OS / access error eligible for shell fallback when not cancelled.
    Io(windows::core::Error),
    /// Ownership, staging-collision, source-mutation, or target-identity violation (`B03-02`):
    /// NEVER delegated to Windows Shell fallback; preserves all unrelated files/attributes,
    /// retains the `.jrn` recovery journal, and surfaces an actionable typed error.
    Safety(String),
    /// Source NTFS named alternate data stream could not be preserved or verified (`B04-01`):
    /// NEVER delegated to Windows Shell fallback; retains the source file and all its streams
    /// untouched and surfaces [`StreamPreservationError`] or [`MoveCleanupError::stream_errors`].
    StreamPreservation { stream: String, reason: String },
    /// Durable journal write or `FlushFileBuffers` sync failure (`B04-02`):
    /// NEVER delegated to Windows Shell fallback; aborts before losing recovery state and surfaces
    /// [`JournalPersistenceError`] or [`MoveCleanupError::journal_errors`].
    Journal(String),
    /// Deterministic simulated crash/interruption between move-aside and publication in unit tests (`B04-02`).
    #[cfg(test)]
    SimulatedInterruption(String),
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobError::Io(e) => write!(f, "{e}"),
            JobError::Safety(msg) => write!(f, "safety abort: {msg}"),
            JobError::StreamPreservation { stream, reason } => {
                write!(
                    f,
                    "named stream preservation failed (:{stream}:$DATA): {reason}"
                )
            }
            JobError::Journal(msg) => write!(f, "durable journal failure: {msg}"),
            #[cfg(test)]
            JobError::SimulatedInterruption(msg) => write!(f, "simulated interruption: {msg}"),
        }
    }
}

fn io_to_win32_error(e: std::io::Error) -> windows::core::Error {
    windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(
        e.raw_os_error().unwrap_or(5) as u32,
    ))
}

fn io_to_job_error(e: std::io::Error) -> JobError {
    JobError::Io(io_to_win32_error(e))
}

fn next_stage_nonce() -> String {
    static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let stack_addr = (&seq as *const u64 as usize) as u64;
    let mixed = (nanos as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ stack_addr.rotate_left(17);
    format!("{:x}-{mixed:016x}-{seq:x}", std::process::id())
}

/// Creates `stage_path` atomically with an explicit `SE_DACL_PROTECTED` (non-inheriting) DACL
/// granting access strictly to the current token user, `SYSTEM`, and `BUILTIN\Administrators`,
/// then immediately pins it open without `FILE_SHARE_DELETE` and verifies plain-directory identity (`B03-02`).
fn create_protected_stage_dir(
    stage_path: &Path,
) -> std::io::Result<(std::fs::File, (u32, u32, u32))> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        ACL, ACL_REVISION, AddAccessAllowedAceEx, CONTAINER_INHERIT_ACE, GetLengthSid,
        GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor, OBJECT_INHERIT_ACE,
        PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
        SetSecurityDescriptorControl, SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows::Win32::Storage::FileSystem::CreateDirectoryW;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const GENERIC_ALL_MASK: u32 = 0x1000_0000;
    const SD_REVISION: u32 = 1;
    const FILE_LIST_DIRECTORY_RAW: u32 = 0x0001;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
        let _tok_guard = TokenGuard(token);

        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            return Err(std::io::Error::other(
                "failed to size TokenUser buffer for staging DACL",
            ));
        }
        let mut token_buf = vec![0u64; (needed as usize).div_ceil(8)];
        GetTokenInformation(
            token,
            TokenUser,
            Some(token_buf.as_mut_ptr().cast()),
            (token_buf.len() * 8) as u32,
            &mut needed,
        )
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
        let token_user = &*(token_buf.as_ptr() as *const TOKEN_USER);
        let user_sid = token_user.User.Sid;

        let system_sid: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
        let admins_sid: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 32, 2, 0, 0];
        let psid_sys = PSID(system_sid.as_ptr() as *mut _);
        let psid_adm = PSID(admins_sid.as_ptr() as *mut _);

        let acl_bytes = 64
            + GetLengthSid(user_sid) as usize
            + GetLengthSid(psid_sys) as usize
            + GetLengthSid(psid_adm) as usize;
        let mut acl_storage = vec![0u64; acl_bytes.div_ceil(8)];
        let pacl = acl_storage.as_mut_ptr() as *mut ACL;
        InitializeAcl(pacl, (acl_storage.len() * 8) as u32, ACL_REVISION)
            .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;

        let inherit = CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE;
        for sid in [user_sid, psid_sys, psid_adm] {
            AddAccessAllowedAceEx(pacl, ACL_REVISION, inherit, GENERIC_ALL_MASK, sid)
                .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
        }

        let mut sd = SECURITY_DESCRIPTOR::default();
        let psd = PSECURITY_DESCRIPTOR((&mut sd as *mut SECURITY_DESCRIPTOR).cast());
        InitializeSecurityDescriptor(psd, SD_REVISION)
            .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
        SetSecurityDescriptorDacl(psd, true, Some(pacl), false)
            .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
        SetSecurityDescriptorControl(psd, SE_DACL_PROTECTED, SE_DACL_PROTECTED)
            .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: (&mut sd as *mut SECURITY_DESCRIPTOR).cast(),
            bInheritHandle: false.into(),
        };
        let stage_w = long_path(stage_path);
        CreateDirectoryW(PCWSTR(stage_w.as_ptr()), Some(&sa))
            .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    }

    let guard = match std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY_RAW | FILE_READ_ATTRIBUTES_RAW)
        .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE (no FILE_SHARE_DELETE!)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(stage_path)
    {
        Ok(f) => f,
        Err(e) => {
            let _ = std::fs::remove_dir(stage_path);
            return Err(e);
        }
    };
    match crate::fastdelete::dir_identity_of_handle(&guard) {
        Ok(inode) => Ok((guard, inode)),
        Err(e) => {
            drop(guard);
            let _ = std::fs::remove_dir(stage_path);
            Err(e)
        }
    }
}

/// Removes an empty staging directory strictly by open `HANDLE` after verifying `expected_inode`
/// (if non-empty, `FileDispositionInfo` fails cleanly with `ERROR_DIR_NOT_EMPTY` and preserves contents).
fn try_remove_empty_verified_dir(dir_path: &Path, expected_inode: (u32, u32, u32)) {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
    };
    const DELETE_RAW: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    let Ok(dir_handle) = std::fs::OpenOptions::new()
        .access_mode(DELETE_RAW | FILE_READ_ATTRIBUTES_RAW)
        .share_mode(1)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(dir_path)
    else {
        return;
    };
    if crate::fastdelete::dir_identity_of_handle(&dir_handle).ok() != Some(expected_inode) {
        return;
    }
    let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
    let _ = unsafe {
        SetFileInformationByHandle(
            HANDLE(dir_handle.as_raw_handle()),
            FileDispositionInfo,
            (&disp as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
}

fn try_prune_empty_crashed_stage_parent(part_path: &Path, tag: &str) {
    let Some(parent) = part_path.parent() else {
        return;
    };
    let Some(name) = parent.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let prefix = format!(".rfstage-{tag}-");
    if !name.starts_with(&prefix) {
        return;
    }
    if let Ok(inode) = crate::fastdelete::dir_identity(parent) {
        try_remove_empty_verified_dir(parent, inode);
    }
}

#[repr(C)]
struct RawFileRenameInfoHeader {
    replace_if_exists_or_flags: u32,
    root_directory: *mut core::ffi::c_void,
    file_name_length: u32,
    file_name_first: u16,
}

/// Atomically renames an already-opened `file` (or directory) `HANDLE` to `target_dst` with
/// `ReplaceIfExists = FALSE` (`SetFileInformationByHandle(FileRenameInfo)`), never overwriting
/// an existing path (`B03-02`).
pub(crate) fn rename_handle_no_replace(
    file: &std::fs::File,
    target_dst: &Path,
) -> windows::core::Result<()> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileInformationByHandle(
            h_file: *mut core::ffi::c_void,
            file_information_class: i32,
            lp_file_information: *const core::ffi::c_void,
            dw_buffer_size: u32,
        ) -> i32;
    }
    const FILE_RENAME_INFO_CLASS: i32 = 3;

    let wide_nul = long_path(target_dst);
    let chars_no_nul = wide_nul.len().saturating_sub(1);
    if chars_no_nul == 0 {
        return Err(windows::core::Error::from_hresult(
            windows::core::HRESULT::from_win32(87),
        ));
    }
    let name_offset = std::mem::offset_of!(RawFileRenameInfoHeader, file_name_first);
    let total_bytes = (name_offset + wide_nul.len() * std::mem::size_of::<u16>())
        .max(std::mem::size_of::<RawFileRenameInfoHeader>());
    let mut aligned_words = vec![0u64; total_bytes.div_ceil(8)];
    let buf_ptr = aligned_words.as_mut_ptr() as *mut u8;
    unsafe {
        let hdr = buf_ptr as *mut RawFileRenameInfoHeader;
        (*hdr).replace_if_exists_or_flags = 0; // ReplaceIfExists = FALSE
        (*hdr).root_directory = std::ptr::null_mut();
        (*hdr).file_name_length = (chars_no_nul * std::mem::size_of::<u16>()) as u32;
        std::ptr::copy_nonoverlapping(
            wide_nul.as_ptr(),
            buf_ptr.add(name_offset) as *mut u16,
            wide_nul.len(),
        );
        let ok = SetFileInformationByHandle(
            file.as_raw_handle() as *mut core::ffi::c_void,
            FILE_RENAME_INFO_CLASS,
            buf_ptr as *const core::ffi::c_void,
            total_bytes as u32,
        );
        if ok == 0 {
            return Err(windows::core::Error::from_thread());
        }
    }
    Ok(())
}

/// Non-replacing handle-based rename helper for [`reconcile_undo_pairs`] (`ReplaceIfExists = FALSE`),
/// refusing reparse points without using `MoveFileExW`.
fn rename_non_replacing_by_handle(from: &Path, to: &Path) -> windows::core::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    const DELETE_RAW: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    let h = std::fs::OpenOptions::new()
        .access_mode(DELETE_RAW | FILE_READ_ATTRIBUTES_RAW)
        .share_mode(1 | 2)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(from)
        .map_err(io_to_win32_error)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(h.as_raw_handle()), &mut info) }?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(windows::core::Error::from_hresult(
            windows::core::HRESULT::from_win32(5),
        ));
    }
    rename_handle_no_replace(&h, to)
}

fn node_identity_of_handle(file: &std::fs::File) -> std::io::Result<NodeIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "handle target is a reparse point",
        ));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
        Ok(NodeIdentity::Dir((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        )))
    } else {
        let size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
        let write_time = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
            | (info.ftLastWriteTime.dwLowDateTime as u64);
        Ok(NodeIdentity::File(crate::fastdelete::FileIdentity {
            volume_serial: info.dwVolumeSerialNumber,
            file_index_high: info.nFileIndexHigh,
            file_index_low: info.nFileIndexLow,
            size,
            write_time,
        }))
    }
}

fn delete_handle_clearing_readonly(file: &std::fs::File) {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
        FILE_BASIC_INFO, FILE_DISPOSITION_INFO, FileBasicInfo, FileDispositionInfo,
        GetFileInformationByHandle, SetFileInformationByHandle,
    };
    let h = HANDLE(file.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(h, &mut info) }.is_ok() {
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return;
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_READONLY.0 != 0 {
            let mut cleared = info.dwFileAttributes & !FILE_ATTRIBUTE_READONLY.0;
            if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 && cleared == 0 {
                cleared = FILE_ATTRIBUTE_NORMAL.0;
            }
            let basic = FILE_BASIC_INFO {
                CreationTime: 0,
                LastAccessTime: 0,
                LastWriteTime: 0,
                ChangeTime: 0,
                FileAttributes: cleared,
            };
            let _ = unsafe {
                SetFileInformationByHandle(
                    h,
                    FileBasicInfo,
                    (&basic as *const FILE_BASIC_INFO).cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
            };
        }
    }
    let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
    let _ = unsafe {
        SetFileInformationByHandle(
            h,
            FileDispositionInfo,
            (&disp as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
}

/// Restartable `CopyFile2` wrapper (`B03-02`):
/// - When `restart == false`, ALWAYS enforces `COPY_FILE_FAIL_IF_EXISTS | COPY_FILE_RESTARTABLE`
///   targeting a fresh unpredictable path inside the controlled `.rfstage-*` namespace so any
///   pre-existing or concurrently planted file causes atomic `ERROR_FILE_EXISTS` failure before
///   opening or modifying a single byte.
/// - When `restart == true`, resumes an already-verified operation-owned partial that was just
///   relocated by its pinned open `HANDLE` directly into the controlled `.rfstage-*` namespace.
fn copy_file_restartable(
    src: &Path,
    stage_dst: &Path,
    size: u64,
    run: &Run,
    restart: bool,
    stage_record: Option<(
        &Path,
        usize,
        &AtomicBool,
        &Mutex<Option<(u32, u32, u32)>>,
        &Mutex<Option<String>>,
    )>,
) -> windows::core::Result<()> {
    let _held = (size >= HOLD_MIN).then(|| hold_source(src)).flatten();
    let (s, d) = (long_path(src), long_path(stage_dst));
    let mut flags = COPY_FILE_RESTARTABLE.0;
    if !restart {
        flags |= COPY_FILE_FAIL_IF_EXISTS.0;
    }
    let ctx = FileCtx {
        run,
        name: src,
        sent: Cell::new(0),
        stage_record,
    };
    let params = COPYFILE2_EXTENDED_PARAMETERS {
        dwSize: std::mem::size_of::<COPYFILE2_EXTENDED_PARAMETERS>() as u32,
        dwCopyFlags: windows::Win32::Storage::FileSystem::COPYFILE_FLAGS(flags),
        pfCancel: run.cancel.as_ptr() as *mut windows_core::BOOL,
        pProgressRoutine: Some(on_chunk),
        pvCallbackContext: &ctx as *const FileCtx as *mut core::ffi::c_void,
    };
    let r = unsafe { CopyFile2(PCWSTR(s.as_ptr()), PCWSTR(d.as_ptr()), Some(&params)) };
    run.add(size.max(1).saturating_sub(ctx.sent.get()), None);
    r
}

/// A temporary name next to `dst` owned strictly by the transfer identified by `tag`.
#[cfg(test)]
fn part_name(dst: &Path, tag: &str) -> PathBuf {
    part_name_salted(dst, tag, 0)
}

#[cfg(test)]
fn part_name_salted(dst: &Path, tag: &str, attempt: u32) -> PathBuf {
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if attempt == 0 {
        dst.with_file_name(format!(".{name}.{tag}.rfpart"))
    } else {
        dst.with_file_name(format!(".{name}.{tag}.{attempt}.rfpart"))
    }
}

fn unpredictable_run_tag() -> String {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "{}-{nanos:x}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// Reads the immutable `(volume_serial, file_index_high, file_index_low)` of a plain non-reparse file.
fn plain_file_inode_of_handle(file: &std::fs::File) -> std::io::Result<(u32, u32, u32)> {
    let id = crate::fastdelete::file_identity_of_handle(file)?;
    Ok((id.volume_serial, id.file_index_high, id.file_index_low))
}

fn plain_file_inode(p: &Path) -> std::io::Result<(u32, u32, u32)> {
    let id = crate::fastdelete::file_identity(p)?;
    Ok((id.volume_serial, id.file_index_high, id.file_index_low))
}

/// An exclusively created (`create_new(true)`) staging file whose `GENERIC_READ | GENERIC_WRITE | DELETE`,
/// `share_mode(FILE_SHARE_READ)` kernel `HANDLE` remains continuously open across journal recording,
/// byte streaming, attribute/timestamp restoration, and final `FileRenameInfo` commit (`B03-02`).
struct OwnedPartHandle {
    path: PathBuf,
    inode: (u32, u32, u32),
    file: std::fs::File,
}

fn allocate_owned_part_handle(run: &Run, dst: &Path) -> Result<OwnedPartHandle, JobError> {
    use std::os::windows::fs::OpenOptionsExt;
    const GENERIC_READ_RAW: u32 = 0x8000_0000;
    const GENERIC_WRITE_RAW: u32 = 0x4000_0000;
    const DELETE_RAW: u32 = 0x0001_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    let Some(dst_parent) = dst.parent() else {
        return Err(JobError::Safety(format!(
            "destination '{}' has no parent folder",
            dst.display()
        )));
    };
    let base_dir = if crate::drives::is_network_path(dst) {
        dst_parent.to_path_buf()
    } else {
        run.ensure_controlled_stage_dir(dst_parent)?.path.clone()
    };
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    for _ in 0..64 {
        let candidate = base_dir.join(format!(".{name}.{}.{}.rfpart", run.tag, next_stage_nonce()));
        match std::fs::OpenOptions::new()
            .access_mode(GENERIC_READ_RAW | GENERIC_WRITE_RAW | DELETE_RAW)
            .share_mode(1) // FILE_SHARE_READ ONLY — blocks concurrent write, delete, and rename!
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
            .open(&candidate)
        {
            Ok(file) => match plain_file_inode_of_handle(&file) {
                Ok(inode) => {
                    return Ok(OwnedPartHandle {
                        path: candidate,
                        inode,
                        file,
                    });
                }
                Err(e) => {
                    delete_handle_clearing_readonly(&file);
                    return Err(JobError::Safety(format!(
                        "allocated staging handle '{}' failed plain-file check: {e}",
                        candidate.display()
                    )));
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_to_job_error(e)),
        }
    }
    Err(JobError::Safety(format!(
        "unable to allocate collision-free staging handle for '{}'",
        dst.display()
    )))
}

fn allocate_fresh_restartable_stage_path(
    run: &Run,
    dst: &Path,
) -> Result<(Arc<PinnedStageDir>, PathBuf), JobError> {
    let Some(dst_parent) = dst.parent() else {
        return Err(JobError::Safety(format!(
            "destination '{}' has no parent folder",
            dst.display()
        )));
    };
    let stage_dir = run.ensure_controlled_stage_dir(dst_parent)?;
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for _ in 0..64 {
        let candidate =
            stage_dir
                .path
                .join(format!(".{name}.{}.{}.rfpart", run.tag, next_stage_nonce()));
        match std::fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((stage_dir, candidate));
            }
            Ok(_) => continue,
            Err(e) => return Err(io_to_job_error(e)),
        }
    }
    Err(JobError::Safety(format!(
        "unable to reserve collision-free restartable staging path for '{}'",
        dst.display()
    )))
}

fn open_locked_verified_part_for_commit(
    stage_path: &Path,
    expected_inode: Option<(u32, u32, u32)>,
) -> Result<(std::fs::File, (u32, u32, u32)), JobError> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_DATA_RAW: u32 = 0x0001;
    const DELETE_RAW: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_WRITE_ATTRIBUTES_RAW: u32 = 0x0100;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    let open_with = |access: u32| {
        std::fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(1)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
            .open(stage_path)
    };
    let handle = match open_with(
        FILE_READ_DATA_RAW | DELETE_RAW | FILE_READ_ATTRIBUTES_RAW | FILE_WRITE_ATTRIBUTES_RAW,
    ) {
        Ok(f) => f,
        Err(_) => {
            open_with(FILE_READ_DATA_RAW | DELETE_RAW | FILE_READ_ATTRIBUTES_RAW).map_err(|e| {
                JobError::Safety(format!(
                    "staged file '{}' could not be locked exclusively for commit: {e}",
                    stage_path.display()
                ))
            })?
        }
    };
    let actual_inode = plain_file_inode_of_handle(&handle).map_err(|e| {
        JobError::Safety(format!(
            "staged file '{}' ceased to be a plain file before commit: {e}",
            stage_path.display()
        ))
    })?;
    if let Some(exp) = expected_inode {
        if actual_inode != exp {
            return Err(JobError::Safety(format!(
                "staged file '{}' inode changed before commit (expected {exp:?}, found {actual_inode:?})",
                stage_path.display()
            )));
        }
    }
    Ok((handle, actual_inode))
}

/// Test crash-fixture helper: exclusively creates (`create_new(true)`) a `.rfpart` file on disk
/// so resume tests can simulate an interrupted run's `"T"` partial record (`B02-03` / `B03-02`).
#[cfg(test)]
fn allocate_owned_part(dst: &Path, tag: &str) -> windows::core::Result<(PathBuf, (u32, u32, u32))> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    for attempt in 0..=64u32 {
        let candidate = part_name_salted(dst, tag, attempt);
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(1)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
            .open(&candidate)
        {
            Ok(f) => match plain_file_inode_of_handle(&f) {
                Ok(inode) => return Ok((candidate, inode)),
                Err(e) => {
                    drop(f);
                    return Err(windows::core::Error::from_hresult(
                        windows::core::HRESULT::from_win32(e.raw_os_error().unwrap_or(5) as u32),
                    ));
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(windows::core::Error::from_hresult(
                    windows::core::HRESULT::from_win32(e.raw_os_error().unwrap_or(5) as u32),
                ));
            }
        }
    }
    Err(windows::core::Error::from_hresult(
        windows::core::HRESULT::from_win32(80),
    )) // ERROR_FILE_EXISTS
}

#[cfg(test)]
static RESTART_CARRIED_ON_COUNT: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static RESTART_FALLBACK_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Removes an operation-owned `.rfpart` partial STRICTLY by open `HANDLE` after verifying that the
/// handle's `(volume_serial, file_index_high, file_index_low)` matches `expected_inode` (never
/// stripping attributes or deleting any unidentified, foreign, or swapped path!).
fn remove_verified_part_by_inode(candidate: &Path, expected_inode: (u32, u32, u32)) {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
        FILE_BASIC_INFO, FILE_DISPOSITION_INFO, FileBasicInfo, FileDispositionInfo,
        GetFileInformationByHandle, SetFileInformationByHandle,
    };
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;
    const DELETE_RIGHT: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES_RIGHT: u32 = 0x0080;
    const FILE_WRITE_ATTRIBUTES_RIGHT: u32 = 0x0100;

    let open_with = |access: u32| {
        std::fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(1)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
            .open(candidate)
    };
    let (file, can_write_attrs) =
        match open_with(DELETE_RIGHT | FILE_READ_ATTRIBUTES_RIGHT | FILE_WRITE_ATTRIBUTES_RIGHT) {
            Ok(f) => (f, true),
            Err(_) => match open_with(DELETE_RIGHT | FILE_READ_ATTRIBUTES_RIGHT) {
                Ok(f) => (f, false),
                Err(_) => return,
            },
        };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.is_err() {
        return;
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return;
    }
    let actual_inode = (
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    );
    if actual_inode != expected_inode {
        // Foreign or swapped file at the partial path: leave attributes and bytes 100% untouched!
        return;
    }

    let h = HANDLE(file.as_raw_handle());
    if (info.dwFileAttributes & FILE_ATTRIBUTE_READONLY.0) != 0 && can_write_attrs {
        let cleared =
            (info.dwFileAttributes & !FILE_ATTRIBUTE_READONLY.0).max(FILE_ATTRIBUTE_NORMAL.0);
        let basic = FILE_BASIC_INFO {
            CreationTime: 0,
            LastAccessTime: 0,
            LastWriteTime: 0,
            ChangeTime: 0,
            FileAttributes: cleared,
        };
        let _ = unsafe {
            SetFileInformationByHandle(
                h,
                FileBasicInfo,
                (&basic as *const FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
    }
    let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
    let _ = unsafe {
        SetFileInformationByHandle(
            h,
            FileDispositionInfo,
            (&disp as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
}

/// Whether a copy into a WSL distribution drops the download mark Windows writes beside it (Settings > Files & folders). Set by
/// the app before each transfer.
pub static DROP_WSL_ZONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether `p` is inside a WSL distribution (`\\wsl.localhost\<distro>` or `\\wsl$\<distro>`, also in the `\\?\UNC\` spelling).
pub fn on_wsl(p: &Path) -> bool {
    let s = p.to_string_lossy().to_lowercase();
    let s = s
        .strip_prefix(r"\\?\unc\")
        .or_else(|| s.strip_prefix(r"\\"))
        .unwrap_or("");
    s.starts_with(r"wsl.localhost\") || s.starts_with(r"wsl$\")
}

/// The files the download mark becomes beside `file` on a WSL drive, in both spellings.
///
/// WHY (a user on Discord, 2026-11-20: "Automatically delete Zone.Identifier files that Windows creates after every new file is
/// copied into a WSL drive"): CopyFile2 brings a downloaded file's `Zone.Identifier` stream along. A WSL distribution's file system
/// has no streams, so its file server stores the stream as a file of its own named "file:Zone.Identifier", which Windows lists with
/// the colon as U+F03A (the private-use stand-in WSL gives characters Windows names can't have). Our handle-bound non-restartable
/// copy path (`stream_into_owned_handle`, which handles all WSL paths) omits copying `:Zone.Identifier` directly when
/// `DROP_WSL_ZONE && on_wsl(dst)`, avoiding any unverified post-copy pathname deletion (`B03-02`).
#[cfg(test)]
fn wsl_zone_files(file: &Path) -> [PathBuf; 2] {
    let mut a = file.as_os_str().to_owned();
    a.push(":Zone.Identifier");
    let mut b = file.as_os_str().to_owned();
    b.push("\u{F03A}Zone.Identifier");
    [PathBuf::from(a), PathBuf::from(b)]
}

/// Explicit WSL `:Zone.Identifier` handling decision (`B04-01`):
/// - `NotWsl`: standard filesystem path; all named NTFS `$DATA` streams (including `:Zone.Identifier`)
///   are preserved onto the target file handle and verified byte-for-byte.
/// - `OmitZoneIdentifier`: `on_wsl(dst) && drop_wsl_zone`; `:Zone.Identifier` is explicitly omitted
///   per user setting so WSL 9P does not emit a `file:Zone.Identifier` sidecar file.
/// - `WriteCopySidecarAfterPublish`: `on_wsl(dst) && !drop_wsl_zone && !is_move`; non-destructive
///   `Transfer::Copy` writes `:Zone.Identifier` beside the published WSL destination file.
/// - `RejectDestructiveMoveWithoutDropPolicy`: `on_wsl(dst) && !drop_wsl_zone && is_move`; refuses
///   destructive `Transfer::Move` because WSL 9P cannot preserve `:Zone.Identifier` as a true NTFS
///   stream on the target file and `DROP_WSL_ZONE` was not enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WslZoneAction {
    NotWsl,
    OmitZoneIdentifier,
    WriteCopySidecarAfterPublish,
    RejectDestructiveMoveWithoutDropPolicy,
}

pub fn explicit_wsl_zone_policy(dst: &Path, is_move: bool, drop_wsl_zone: bool) -> WslZoneAction {
    if !on_wsl(dst) {
        WslZoneAction::NotWsl
    } else if drop_wsl_zone {
        WslZoneAction::OmitZoneIdentifier
    } else if is_move {
        WslZoneAction::RejectDestructiveMoveWithoutDropPolicy
    } else {
        WslZoneAction::WriteCopySidecarAfterPublish
    }
}

/// Copies all supported named NTFS `$DATA` alternate data streams from the pinned `src_file`
/// (`src_inode`) onto the pinned `owned` staging handle (`owned.inode`), verifying MFT inode
/// binding and byte-for-byte stream integrity before commit (`B04-01`).
///
/// Returns `(omit_wsl_zone_identifier, deferred_wsl_zone_sidecar_bytes)`. If any named stream
/// cannot be preserved (e.g. non-`$DATA` exotic stream, WSL with non-`Zone.Identifier` streams,
/// or destination filesystem rejecting ADS creation), returns [`JobError::StreamPreservation`] so
/// destructive moves retain the NTFS source untouched.
fn copy_named_streams_while_pinned(
    src_file: &std::fs::File,
    src_path: &Path,
    src_inode: (u32, u32, u32),
    owned: &OwnedPartHandle,
    dst_path: &Path,
    run: &Run,
) -> Result<(bool, Option<Vec<u8>>), JobError> {
    use std::io::{Read, Write};
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_DATA_RAW: u32 = 0x0001;
    const GENERIC_WRITE_RAW: u32 = 0x4000_0000;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_SHARE_READ_RAW: u32 = 0x0001;
    const FILE_SHARE_WRITE_RAW: u32 = 0x0002;
    const FILE_SHARE_DELETE_RAW: u32 = 0x0004;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;
    const FILE_FLAG_SEQUENTIAL_SCAN_RAW: u32 = 0x0800_0000;
    const STREAM_CHUNK: usize = 64 * 1024;
    const MAX_WSL_ZONE_BYTES: usize = 64 * 1024;

    let src_inv = crate::fastdelete::inspect_file_streams_of_handle(src_file).map_err(|e| {
        JobError::StreamPreservation {
            stream: "<enumerate>".into(),
            reason: format!(
                "failed enumerating source NTFS streams on '{}': {e}",
                src_path.display()
            ),
        }
    })?;
    if !src_inv.unsupported_raw.is_empty() {
        let raw = src_inv.unsupported_raw[0].clone();
        return Err(JobError::StreamPreservation {
            stream: raw.clone(),
            reason: format!(
                "source '{}' contains non-$DATA or unrepresentable stream '{}' whose preservation cannot be guaranteed",
                src_path.display(),
                raw
            ),
        });
    }
    if src_inv.named_data.is_empty() {
        return Ok((false, None));
    }

    let wsl_action =
        explicit_wsl_zone_policy(dst_path, run.is_move, DROP_WSL_ZONE.load(Ordering::Relaxed));
    if wsl_action != WslZoneAction::NotWsl {
        if let Some(non_zone) = src_inv
            .named_data
            .iter()
            .find(|s| !s.name.eq_ignore_ascii_case("Zone.Identifier"))
        {
            return Err(JobError::StreamPreservation {
                stream: non_zone.name.clone(),
                reason: format!(
                    "WSL destination '{}' cannot preserve NTFS named stream ':{}:$DATA'",
                    dst_path.display(),
                    non_zone.name
                ),
            });
        }
        return match wsl_action {
            WslZoneAction::OmitZoneIdentifier => Ok((true, None)),
            WslZoneAction::RejectDestructiveMoveWithoutDropPolicy => {
                Err(JobError::StreamPreservation {
                    stream: "Zone.Identifier".into(),
                    reason: format!(
                        "WSL destination '{}' cannot preserve ':Zone.Identifier:$DATA' as an NTFS stream during Move while DROP_WSL_ZONE is false",
                        dst_path.display()
                    ),
                })
            }
            WslZoneAction::WriteCopySidecarAfterPublish => {
                let z_info = &src_inv.named_data[0];
                if z_info.size > MAX_WSL_ZONE_BYTES as u64 {
                    return Err(JobError::StreamPreservation {
                        stream: z_info.name.clone(),
                        reason: format!(
                            "source ':Zone.Identifier:$DATA' ({} B) exceeds 64 KiB WSL sidecar limit",
                            z_info.size
                        ),
                    });
                }
                let src_z_path = crate::fastdelete::build_stream_data_path(src_path, &z_info.name);
                let mut z_in = std::fs::OpenOptions::new()
                    .access_mode(FILE_READ_DATA_RAW | FILE_READ_ATTRIBUTES_RAW)
                    .share_mode(FILE_SHARE_READ_RAW | FILE_SHARE_WRITE_RAW | FILE_SHARE_DELETE_RAW)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW | FILE_FLAG_SEQUENTIAL_SCAN_RAW)
                    .open(&src_z_path)
                    .map_err(|e| JobError::StreamPreservation {
                        stream: z_info.name.clone(),
                        reason: format!("failed opening source ':Zone.Identifier:$DATA': {e}"),
                    })?;
                let (z_inode, z_size) = crate::fastdelete::plain_stream_inode_and_size(&z_in)
                    .map_err(|e| JobError::StreamPreservation {
                        stream: z_info.name.clone(),
                        reason: format!("invalid source ':Zone.Identifier:$DATA' handle: {e}"),
                    })?;
                if z_inode != src_inode || z_size != z_info.size {
                    return Err(JobError::StreamPreservation {
                        stream: z_info.name.clone(),
                        reason:
                            "source ':Zone.Identifier:$DATA' changed identity or size during copy"
                                .into(),
                    });
                }
                let mut z_buf = Vec::with_capacity(z_size as usize);
                z_in.read_to_end(&mut z_buf)
                    .map_err(|e| JobError::StreamPreservation {
                        stream: z_info.name.clone(),
                        reason: format!("failed reading source ':Zone.Identifier:$DATA': {e}"),
                    })?;
                Ok((true, Some(z_buf)))
            }
            WslZoneAction::NotWsl => unreachable!(),
        };
    }

    #[cfg(test)]
    if run.dst_rejects_named_streams_in_test(dst_path) {
        let first = &src_inv.named_data[0].name;
        return Err(JobError::StreamPreservation {
            stream: first.clone(),
            reason: format!(
                "destination '{}' does not support NTFS named streams (rejected ':{first}:$DATA')",
                dst_path.display()
            ),
        });
    }

    let dst_inv_pre =
        crate::fastdelete::inspect_file_streams_of_handle(&owned.file).map_err(|e| {
            JobError::StreamPreservation {
                stream: src_inv.named_data[0].name.clone(),
                reason: format!(
                    "failed probing destination stream support on '{}': {e}",
                    dst_path.display()
                ),
            }
        })?;
    if !dst_inv_pre.fs_supports_streams {
        let first = &src_inv.named_data[0].name;
        return Err(JobError::StreamPreservation {
            stream: first.clone(),
            reason: format!(
                "destination filesystem for '{}' does not support NTFS named streams (cannot preserve ':{first}:$DATA')",
                dst_path.display()
            ),
        });
    }

    let mut chunk_buf = vec![0u8; STREAM_CHUNK];
    for s_info in &src_inv.named_data {
        run.wait_if_paused();
        if run.cancelled() {
            return Err(JobError::Io(windows::core::Error::from_hresult(
                windows::core::HRESULT::from_win32(1235),
            )));
        }

        let src_s_path = crate::fastdelete::build_stream_data_path(src_path, &s_info.name);
        let mut src_s = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_DATA_RAW | FILE_READ_ATTRIBUTES_RAW)
            .share_mode(FILE_SHARE_READ_RAW | FILE_SHARE_WRITE_RAW | FILE_SHARE_DELETE_RAW)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW | FILE_FLAG_SEQUENTIAL_SCAN_RAW)
            .open(&src_s_path)
            .map_err(|e| JobError::StreamPreservation {
                stream: s_info.name.clone(),
                reason: format!("failed opening source stream ':{}:$DATA': {e}", s_info.name),
            })?;
        let (actual_src_s_inode, actual_src_s_size) =
            crate::fastdelete::plain_stream_inode_and_size(&src_s).map_err(|e| {
                JobError::StreamPreservation {
                    stream: s_info.name.clone(),
                    reason: format!("invalid source stream handle ':{}:$DATA': {e}", s_info.name),
                }
            })?;
        if actual_src_s_inode != src_inode || actual_src_s_size != s_info.size {
            return Err(JobError::StreamPreservation {
                stream: s_info.name.clone(),
                reason: format!(
                    "source stream ':{}:$DATA' changed identity or size during copy",
                    s_info.name
                ),
            });
        }

        let dst_s_path = crate::fastdelete::build_stream_data_path(&owned.path, &s_info.name);
        // `owned.file` holds `DELETE` on the shared NTFS FCB (`share_mode(FILE_SHARE_READ)`), so
        // child stream opens on the same FCB grant `FILE_SHARE_READ | FILE_SHARE_DELETE` (without
        // `FILE_SHARE_WRITE`) while `owned.file` itself continues blocking all external `DELETE`/`WRITE`.
        let mut dst_s = std::fs::OpenOptions::new()
            .access_mode(GENERIC_WRITE_RAW | FILE_READ_ATTRIBUTES_RAW)
            .create_new(true)
            .share_mode(FILE_SHARE_READ_RAW | FILE_SHARE_DELETE_RAW)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
            .open(&dst_s_path)
            .map_err(|e| JobError::StreamPreservation {
                stream: s_info.name.clone(),
                reason: format!(
                    "destination '{}' failed creating named stream ':{}:$DATA': {e}",
                    dst_path.display(),
                    s_info.name
                ),
            })?;
        let (actual_dst_s_inode, _) = crate::fastdelete::plain_stream_inode_and_size(&dst_s)
            .map_err(|e| JobError::StreamPreservation {
                stream: s_info.name.clone(),
                reason: format!(
                    "invalid destination stream handle ':{}:$DATA': {e}",
                    s_info.name
                ),
            })?;
        if actual_dst_s_inode != owned.inode {
            return Err(JobError::StreamPreservation {
                stream: s_info.name.clone(),
                reason: format!(
                    "destination stream ':{}:$DATA' did not bind to staged file inode",
                    s_info.name
                ),
            });
        }

        let mut copied_stream_bytes: u64 = 0;
        loop {
            run.wait_if_paused();
            if run.cancelled() {
                return Err(JobError::Io(windows::core::Error::from_hresult(
                    windows::core::HRESULT::from_win32(1235),
                )));
            }
            let n = src_s
                .read(&mut chunk_buf)
                .map_err(|e| JobError::StreamPreservation {
                    stream: s_info.name.clone(),
                    reason: format!("failed reading source stream ':{}:$DATA': {e}", s_info.name),
                })?;
            if n == 0 {
                break;
            }
            dst_s
                .write_all(&chunk_buf[..n])
                .map_err(|e| JobError::StreamPreservation {
                    stream: s_info.name.clone(),
                    reason: format!(
                        "failed writing destination stream ':{}:$DATA' on '{}': {e}",
                        s_info.name,
                        dst_path.display()
                    ),
                })?;
            copied_stream_bytes += n as u64;
        }
        dst_s.flush().map_err(|e| JobError::StreamPreservation {
            stream: s_info.name.clone(),
            reason: format!(
                "failed flushing destination stream ':{}:$DATA': {e}",
                s_info.name
            ),
        })?;
        drop(dst_s);
        if copied_stream_bytes != s_info.size {
            return Err(JobError::StreamPreservation {
                stream: s_info.name.clone(),
                reason: format!(
                    "named stream ':{}:$DATA' size changed mid-copy (expected {} B, copied {} B)",
                    s_info.name, s_info.size, copied_stream_bytes
                ),
            });
        }
    }

    crate::fastdelete::verify_matching_named_streams(
        src_file,
        src_path,
        src_inode,
        &owned.file,
        &owned.path,
        owned.inode,
        false,
    )
    .map_err(|reason| JobError::StreamPreservation {
        stream: src_inv.named_data[0].name.clone(),
        reason,
    })?;

    Ok((false, None))
}

/// Verifies on the restartable `CopyFile2` path (`B04-01`) that `CopyFile2` actually preserved
/// every required source NTFS named `$DATA` stream onto `stage_path` (`commit_handle`) BEFORE
/// publishing into `j.dst` (catching destinations such as FAT32/exFAT where `CopyFile2` silently
/// drops alternate data streams).
fn verify_restartable_staged_named_streams(
    src_path: &Path,
    dst_path: &Path,
    expected_src_id: Option<crate::fastdelete::FileIdentity>,
    commit_handle: &std::fs::File,
    stage_path: &Path,
    stage_inode: (u32, u32, u32),
    run: &Run,
) -> Result<bool, JobError> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_DATA_RAW: u32 = 0x0001;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    let src_file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_DATA_RAW | FILE_READ_ATTRIBUTES_RAW)
        .share_mode(1 | 2)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(src_path)
        .map_err(io_to_job_error)?;
    let cur_src_id =
        crate::fastdelete::file_identity_of_handle(&src_file).map_err(io_to_job_error)?;
    if let Some(exp) = expected_src_id {
        if (
            cur_src_id.volume_serial,
            cur_src_id.file_index_high,
            cur_src_id.file_index_low,
        ) != (exp.volume_serial, exp.file_index_high, exp.file_index_low)
        {
            return Err(JobError::Safety(format!(
                "source '{}' inode changed during restartable stream verification",
                src_path.display()
            )));
        }
    }
    let src_inv = crate::fastdelete::inspect_file_streams_of_handle(&src_file).map_err(|e| {
        JobError::StreamPreservation {
            stream: "<enumerate>".into(),
            reason: format!(
                "failed enumerating source NTFS streams on '{}': {e}",
                src_path.display()
            ),
        }
    })?;
    if !src_inv.unsupported_raw.is_empty() {
        let raw = src_inv.unsupported_raw[0].clone();
        return Err(JobError::StreamPreservation {
            stream: raw.clone(),
            reason: format!(
                "source '{}' has unsupported non-$DATA stream '{raw}'",
                src_path.display()
            ),
        });
    }
    if src_inv.named_data.is_empty() {
        return Ok(false);
    }
    #[cfg(test)]
    if run.dst_rejects_named_streams_in_test(dst_path) {
        let first = &src_inv.named_data[0].name;
        return Err(JobError::StreamPreservation {
            stream: first.clone(),
            reason: format!(
                "destination '{}' does not support NTFS named streams (rejected ':{first}:$DATA')",
                dst_path.display()
            ),
        });
    }
    #[cfg(not(test))]
    let _ = (dst_path, run);

    let omit_wsl_zone = DROP_WSL_ZONE.load(Ordering::Relaxed) && on_wsl(dst_path);
    let src_inode = (
        cur_src_id.volume_serial,
        cur_src_id.file_index_high,
        cur_src_id.file_index_low,
    );
    crate::fastdelete::verify_matching_named_streams(
        &src_file,
        src_path,
        src_inode,
        commit_handle,
        stage_path,
        stage_inode,
        omit_wsl_zone,
    )
    .map_err(|reason| JobError::StreamPreservation {
        stream: src_inv.named_data[0].name.clone(),
        reason,
    })?;
    Ok(omit_wsl_zone)
}

fn unjournaled_aside_sidecar_path(aside_path: &Path) -> PathBuf {
    let mut os = aside_path.as_os_str().to_owned();
    os.push(".recovery.json");
    PathBuf::from(os)
}

fn write_unjournaled_aside_sidecar(
    dst_path: &Path,
    aside_path: &Path,
    approved_target_id: NodeIdentity,
    orig_attrs: u32,
    commit_id: NodeIdentity,
) -> std::io::Result<()> {
    use std::io::Write;
    let sidecar = unjournaled_aside_sidecar_path(aside_path);
    let payload = serde_json::json!({
        "dst": dst_path,
        "aside_path": aside_path,
        "approved_target_id": encode_opt_node_id(Some(approved_target_id)),
        "orig_attrs": orig_attrs,
        "commit_id": encode_opt_node_id(Some(commit_id)),
    });
    let bytes = serde_json::to_vec_pretty(&payload).map_err(|e| {
        std::io::Error::other(format!("failed serializing replace recovery sidecar: {e}"))
    })?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&sidecar)?;
    f.write_all(&bytes)?;
    f.flush()?;
    f.sync_data()
}

fn remove_unjournaled_aside_sidecar(aside_path: &Path) {
    let _ = std::fs::remove_file(unjournaled_aside_sidecar_path(aside_path));
}

enum PostPublishIssue {
    RetainedAside { aside_path: PathBuf, reason: String },
    Journal(String),
}

struct CommitOutcome {
    dst_parent_id: Option<(u32, u32, u32)>,
    post_publish_issue: Option<PostPublishIssue>,
}

/// Commits an already-opened, identity-verified staged or source `commit_handle` into `j.dst`
/// strictly by open `HANDLE` (`ReplaceIfExists = FALSE`) without EVER calling `MOVEFILE_REPLACE_EXISTING`
/// or pathname `SetFileAttributesW` (`B03-02`, `B04-02`):
/// - When `!j.replace`, publishes directly with `ReplaceIfExists = FALSE` (classifying any late
///   occupant at `j.dst` as [`JobError::Safety`]).
/// - When `j.replace`, requires `j.approved_target_id`, locks `j.dst` with `share_mode(FILE_SHARE_READ)`,
///   verifies its exact [`NodeIdentity`] matches `approved_target_id` (leaving any modified or
///   substituted target's bytes and `READONLY`/`HIDDEN` attributes 100% untouched on mismatch),
///   durably writes and `sync()`s the `"RA"` replacement-recovery record BEFORE clearing attributes
///   or moving `target_handle` aside into `.rfstage-*`, publishes `commit_handle` with
///   `ReplaceIfExists = FALSE` (rolling `target_handle` back or preserving it untouched if an
///   unrelated occupant raced, checking attribute-restore results), and checks final
///   `FileDispositionInfo` on `target_handle` (reporting the exact retained `aside_path` on error).
fn commit_handle_into_approved_destination(
    commit_handle: &std::fs::File,
    j: &Job,
    job_slot: usize,
    run: &Run,
    fire_hook: bool,
) -> Result<CommitOutcome, JobError> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
        FILE_BASIC_INFO, FILE_DISPOSITION_INFO, FileBasicInfo, FileDispositionInfo,
        GetFileInformationByHandle, SetFileInformationByHandle,
    };
    const FILE_LIST_DIRECTORY_RAW: u32 = 0x0001;
    const FILE_READ_DATA_RAW: u32 = 0x0001;
    const DELETE_RAW: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_WRITE_ATTRIBUTES_RAW: u32 = 0x0100;
    const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    #[cfg(test)]
    if fire_hook {
        run.fire_before_final_commit(j.op, &j.src, &j.dst, j.replace);
    }
    #[cfg(not(test))]
    let _ = fire_hook;

    let Some(dst_parent) = j.dst.parent() else {
        return Err(JobError::Safety(format!(
            "destination '{}' has no parent directory",
            j.dst.display()
        )));
    };
    if run.dst_parent_has_reparse_ancestor(dst_parent) {
        return Err(JobError::Safety(format!(
            "destination parent '{}' ancestor became a reparse point before commit",
            dst_parent.display()
        )));
    }
    let (_dst_parent_guard, dst_parent_id) = if crate::drives::is_network_path(dst_parent) {
        (None, None)
    } else {
        let guard = std::fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY_RAW | FILE_READ_ATTRIBUTES_RAW)
            .share_mode(1 | 2) // blocks deletion/rename of `dst_parent` across commit!
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
            .open(dst_parent)
            .map_err(|e| {
                JobError::Safety(format!(
                    "destination parent '{}' could not be pinned for commit: {e}",
                    dst_parent.display()
                ))
            })?;
        let pid = crate::fastdelete::dir_identity_of_handle(&guard).map_err(|e| {
            JobError::Safety(format!(
                "destination parent '{}' ceased to be a plain directory: {e}",
                dst_parent.display()
            ))
        })?;
        if run.dst_parent_has_reparse_ancestor(dst_parent) {
            return Err(JobError::Safety(format!(
                "destination parent '{}' ancestor redirected during lock acquisition",
                dst_parent.display()
            )));
        }
        (Some(guard), Some(pid))
    };

    let publish_no_replace = || -> Result<(), JobError> {
        match rename_handle_no_replace(commit_handle, &j.dst) {
            Ok(()) => Ok(()),
            Err(win_err) => {
                let code = (win_err.code().0 as u32) & 0xFFFF;
                if code == 80 || code == 183 || std::fs::symlink_metadata(&j.dst).is_ok() {
                    Err(JobError::Safety(format!(
                        "unapproved object appeared at '{}' before commit ({win_err})",
                        j.dst.display()
                    )))
                } else {
                    Err(JobError::Io(win_err))
                }
            }
        }
    };

    if !j.replace {
        publish_no_replace()?;
        return Ok(CommitOutcome {
            dst_parent_id,
            post_publish_issue: None,
        });
    }

    let Some(approved_id) = j.approved_target_id else {
        return Err(JobError::Safety(format!(
            "replace target '{}' lacks approved object identity",
            j.dst.display()
        )));
    };

    let commit_id = node_identity_of_handle(commit_handle).map_err(|e| {
        JobError::Safety(format!(
            "commit handle for '{}' failed identity check before replace: {e}",
            j.dst.display()
        ))
    })?;

    let open_target = |access: u32| {
        std::fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(1) // FILE_SHARE_READ ONLY — blocks concurrent write, delete, and rename!
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
            .open(&j.dst)
    };
    let (target_handle, can_write_target_attrs) = match open_target(
        FILE_READ_DATA_RAW | DELETE_RAW | FILE_READ_ATTRIBUTES_RAW | FILE_WRITE_ATTRIBUTES_RAW,
    ) {
        Ok(f) => (f, true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            publish_no_replace()?;
            return Ok(CommitOutcome {
                dst_parent_id,
                post_publish_issue: None,
            });
        }
        Err(_) => match open_target(FILE_READ_DATA_RAW | DELETE_RAW | FILE_READ_ATTRIBUTES_RAW) {
            Ok(f) => (f, false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                publish_no_replace()?;
                return Ok(CommitOutcome {
                    dst_parent_id,
                    post_publish_issue: None,
                });
            }
            Err(e) => {
                return Err(JobError::Safety(format!(
                    "approved replacement target '{}' could not be locked exclusively: {e}",
                    j.dst.display()
                )));
            }
        },
    };

    let actual_target_id = node_identity_of_handle(&target_handle).map_err(|e| {
        JobError::Safety(format!(
            "replacement target '{}' became invalid or a reparse point: {e}",
            j.dst.display()
        ))
    })?;
    if actual_target_id != approved_id {
        // Target changed or was replaced after conflict approval: drop `target_handle` untouched!
        return Err(JobError::Safety(format!(
            "replacement target '{}' changed after approval (approved {approved_id:?}, found {actual_target_id:?})",
            j.dst.display()
        )));
    }

    let target_h = HANDLE(target_handle.as_raw_handle());
    let mut target_info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(target_h, &mut target_info) }.map_err(|e| {
        JobError::Safety(format!(
            "failed to read locked target attributes on '{}': {e}",
            j.dst.display()
        ))
    })?;
    let orig_attrs = target_info.dwFileAttributes;
    let target_was_readonly = (orig_attrs & FILE_ATTRIBUTE_READONLY.0) != 0;
    if target_was_readonly && !can_write_target_attrs {
        return Err(JobError::Safety(format!(
            "read-only approved target '{}' denied attribute write access",
            j.dst.display()
        )));
    }

    let aside_base = if crate::drives::is_network_path(dst_parent) {
        dst_parent.to_path_buf()
    } else {
        run.ensure_controlled_stage_dir(dst_parent)?.path.clone()
    };
    let aside_path = aside_base.join(format!(".replaced-{}-{}.bak", run.tag, next_stage_nonce()));

    // Persist and `FlushFileBuffers`-sync durable, identity-bound recovery state BEFORE mutating
    // attributes or moving `target_handle` aside (`B04-02`).
    run.record_replace_aside_for_slot_checked(
        job_slot,
        &j.dst,
        &aside_path,
        approved_id,
        orig_attrs,
        commit_id,
    )
    .map_err(|e| {
        JobError::Journal(format!(
            "failed persisting replacement recovery record before moving '{}' aside: {e}",
            j.dst.display()
        ))
    })?;

    if target_was_readonly {
        let mut cleared = orig_attrs & !FILE_ATTRIBUTE_READONLY.0;
        if orig_attrs & FILE_ATTRIBUTE_DIRECTORY.0 == 0 && cleared == 0 {
            cleared = FILE_ATTRIBUTE_NORMAL.0;
        }
        let basic = FILE_BASIC_INFO {
            CreationTime: 0,
            LastAccessTime: 0,
            LastWriteTime: 0,
            ChangeTime: 0,
            FileAttributes: cleared,
        };
        if let Err(e) = unsafe {
            SetFileInformationByHandle(
                target_h,
                FileBasicInfo,
                (&basic as *const FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        } {
            let _ = run.clear_replace_aside_for_slot_checked(job_slot, &aside_path);
            return Err(JobError::Safety(format!(
                "failed to clear read-only attribute on locked approved target '{}': {e}",
                j.dst.display()
            )));
        }
    }

    let restore_target_readonly_checked = || -> Result<(), String> {
        #[cfg(test)]
        if run.fail_target_attr_restore_in_test(&j.dst) {
            return Err("injected target attribute-restore failure".into());
        }
        if target_was_readonly {
            let restore = FILE_BASIC_INFO {
                CreationTime: 0,
                LastAccessTime: 0,
                LastWriteTime: 0,
                ChangeTime: 0,
                FileAttributes: orig_attrs,
            };
            unsafe {
                SetFileInformationByHandle(
                    target_h,
                    FileBasicInfo,
                    (&restore as *const FILE_BASIC_INFO).cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
            }
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    };

    if let Err(e) = rename_handle_no_replace(&target_handle, &aside_path) {
        return match restore_target_readonly_checked() {
            Ok(()) => {
                if let Err(je) = run.clear_replace_aside_for_slot_checked(job_slot, &aside_path) {
                    return Err(JobError::Journal(format!(
                        "move-aside of '{}' failed ({e}) and clearing replace-aside record failed: {je}",
                        j.dst.display()
                    )));
                }
                Err(JobError::Safety(format!(
                    "failed to stage approved target '{}' aside for atomic swap: {e}",
                    j.dst.display()
                )))
            }
            Err(attr_err) => Err(JobError::Safety(format!(
                "failed to stage approved target '{}' aside ({e}) and restoring attributes failed ({attr_err})",
                j.dst.display()
            ))),
        };
    }

    #[cfg(test)]
    if run.should_interrupt_after_move_aside(j.op, &j.src, &j.dst, &aside_path) {
        // Leave `target_handle` in place at `aside_path` (with `"RA"` durably synced in `.jrn`)
        // without rollback or disposition, simulating an abrupt crash right before publication!
        drop(target_handle);
        return Err(JobError::SimulatedInterruption(format!(
            "simulated abrupt interruption after moving '{}' aside to '{}'",
            j.dst.display(),
            aside_path.display()
        )));
    }

    let publish_res = {
        #[cfg(test)]
        if run.fail_publish_after_aside_in_test(&j.dst) {
            Err(windows::core::Error::from_hresult(
                windows::core::HRESULT::from_win32(5),
            ))
        } else {
            rename_handle_no_replace(commit_handle, &j.dst)
        }
        #[cfg(not(test))]
        {
            rename_handle_no_replace(commit_handle, &j.dst)
        }
    };

    if let Err(publish_err) = publish_res {
        let rolled_back = rename_handle_no_replace(&target_handle, &j.dst).is_ok();
        let attr_res = restore_target_readonly_checked();
        if rolled_back {
            return match attr_res {
                Ok(()) => {
                    if let Err(je) = run.clear_replace_aside_for_slot_checked(job_slot, &aside_path)
                    {
                        return Err(JobError::Journal(format!(
                            "publish into '{}' failed ({publish_err}); approved target rolled back to '{}', but clearing replace-aside journal record failed: {je}",
                            j.dst.display(),
                            j.dst.display()
                        )));
                    }
                    Err(JobError::Safety(format!(
                        "publish into '{}' failed ({publish_err}); approved target rolled back intact at '{}'",
                        j.dst.display(),
                        j.dst.display()
                    )))
                }
                Err(attr_err) => Err(JobError::Safety(format!(
                    "publish into '{}' failed ({publish_err}); approved target rolled back to '{}' but restoring original attributes failed: {attr_err}",
                    j.dst.display(),
                    j.dst.display()
                ))),
            };
        }
        let attr_note = match attr_res {
            Ok(()) => String::new(),
            Err(ae) => {
                format!("; restoring original attributes on retained file also failed: {ae}")
            }
        };
        return Err(JobError::Safety(format!(
            "publish into '{}' failed ({publish_err}); unrelated occupant left intact and approved target retained at '{}'{}",
            j.dst.display(),
            aside_path.display(),
            attr_note
        )));
    }

    let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
    let disp_res = {
        #[cfg(test)]
        if run.fail_aside_disposition_in_test(&j.dst) {
            Err(windows::core::Error::from_hresult(
                windows::core::HRESULT::from_win32(5),
            ))
        } else {
            unsafe {
                SetFileInformationByHandle(
                    target_h,
                    FileDispositionInfo,
                    (&disp as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            }
        }
        #[cfg(not(test))]
        unsafe {
            SetFileInformationByHandle(
                target_h,
                FileDispositionInfo,
                (&disp as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        }
    };

    if let Err(disp_err) = disp_res {
        let attr_note = match restore_target_readonly_checked() {
            Ok(()) => String::new(),
            Err(ae) => format!("; restoring attributes on retained old target also failed: {ae}"),
        };
        drop(target_handle);
        return Ok(CommitOutcome {
            dst_parent_id,
            post_publish_issue: Some(PostPublishIssue::RetainedAside {
                aside_path,
                reason: format!(
                    "final disposition of superseded target failed ({disp_err}){attr_note}"
                ),
            }),
        });
    }

    drop(target_handle);
    if let Err(je) = run.clear_replace_aside_for_slot_checked(job_slot, &aside_path) {
        return Ok(CommitOutcome {
            dst_parent_id,
            post_publish_issue: Some(PostPublishIssue::Journal(format!(
                "published '{}' and disposed old target, but recording replace-clear journal entry failed: {je}",
                j.dst.display()
            ))),
        });
    }

    Ok(CommitOutcome {
        dst_parent_id,
        post_publish_issue: None,
    })
}

/// Streams a non-restartable copy directly from an identity-checked `src_file` into the unbroken
/// `owned.file` kernel `HANDLE` (`create_new(true)`, `share_mode(FILE_SHARE_READ)`), then commits
/// `owned.file` into `j.dst` by `HANDLE` and applies exact timestamps and attributes on `owned.file`
/// right before closing (`B03-02`).
fn stream_into_owned_handle_and_commit(
    mut owned: OwnedPartHandle,
    j: &Job,
    job_slot: usize,
    run: &Run,
) -> Result<CopiedFile, JobError> {
    use std::io::{Read, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle, SetFileInformationByHandle,
    };
    const FILE_READ_DATA_RAW: u32 = 0x0001;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;
    const FILE_FLAG_SEQUENTIAL_SCAN_RAW: u32 = 0x0800_0000;

    let mut published_to_dst = false;
    let result = (|| -> Result<CopiedFile, JobError> {
        if run.src_has_reparse_ancestor(&j.src) {
            return Err(JobError::Safety(format!(
                "source '{}' ancestor became a reparse point before copy",
                j.src.display()
            )));
        }
        let src_parent_id = j
            .src
            .parent()
            .and_then(|p| crate::fastdelete::dir_identity(p).ok());
        let mut src_file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_DATA_RAW | FILE_READ_ATTRIBUTES_RAW)
            .share_mode(1 | 2)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW | FILE_FLAG_SEQUENTIAL_SCAN_RAW)
            .open(&j.src)
            .map_err(io_to_job_error)?;

        let mut src_info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(src_file.as_raw_handle()), &mut src_info) }
            .map_err(JobError::Io)?;
        if src_info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0)
            != 0
        {
            return Err(JobError::Safety(format!(
                "source '{}' ceased to be a plain file before copy",
                j.src.display()
            )));
        }
        let src_size = ((src_info.nFileSizeHigh as u64) << 32) | (src_info.nFileSizeLow as u64);
        let src_write_u64 = ((src_info.ftLastWriteTime.dwHighDateTime as u64) << 32)
            | (src_info.ftLastWriteTime.dwLowDateTime as u64);
        let actual_src_id = crate::fastdelete::FileIdentity {
            volume_serial: src_info.dwVolumeSerialNumber,
            file_index_high: src_info.nFileIndexHigh,
            file_index_low: src_info.nFileIndexLow,
            size: src_size,
            write_time: src_write_u64,
        };
        if let Some(exp_node) = j.expected_src_id {
            let actual_node = NodeIdentity::File(actual_src_id);
            if !exp_node.same_inode(actual_node) {
                return Err(JobError::Safety(format!(
                    "source '{}' inode was replaced after planning",
                    j.src.display()
                )));
            }
            if (run.is_move || j.replace) && exp_node != actual_node {
                return Err(JobError::Safety(format!(
                    "source '{}' changed after approval/planning (expected {exp_node:?}, found {actual_node:?})",
                    j.src.display()
                )));
            }
        }

        let buf_len = (j.size as usize).clamp(4096, 1 << 20);
        let mut buf = vec![0u8; buf_len];
        let mut sent: u64 = 0;
        let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
        loop {
            run.wait_if_paused();
            if run.cancelled() {
                return Err(JobError::Io(windows::core::Error::from_hresult(
                    windows::core::HRESULT::from_win32(1235),
                )));
            }
            let n = src_file.read(&mut buf).map_err(io_to_job_error)?;
            if n == 0 {
                break;
            }
            sha2::Digest::update(&mut hasher, &buf[..n]);
            owned.file.write_all(&buf[..n]).map_err(io_to_job_error)?;
            sent += n as u64;
            run.add(n as u64, Some(&j.src));
        }
        let copied_sha256: [u8; 32] = sha2::Digest::finalize(hasher).into();
        run.add(j.size.max(1).saturating_sub(sent), None);

        let src_inode = (
            actual_src_id.volume_serial,
            actual_src_id.file_index_high,
            actual_src_id.file_index_low,
        );
        let (omit_wsl_zone_identifier, deferred_wsl_zone) =
            copy_named_streams_while_pinned(&src_file, &j.src, src_inode, &owned, &j.dst, run)?;

        if plain_file_inode_of_handle(&owned.file).ok() != Some(owned.inode) {
            return Err(JobError::Safety(format!(
                "staged handle '{}' lost expected inode before commit",
                owned.path.display()
            )));
        }

        let commit_out =
            commit_handle_into_approved_destination(&owned.file, j, job_slot, run, true)?;
        published_to_dst = true;

        if let Some(wsl_zone_bytes) = deferred_wsl_zone {
            let mut dst_zone = j.dst.as_os_str().to_owned();
            dst_zone.push(":Zone.Identifier");
            let mut z_out = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(Path::new(&dst_zone))
                .map_err(|e| JobError::StreamPreservation {
                    stream: "Zone.Identifier".into(),
                    reason: format!(
                        "failed creating WSL ':Zone.Identifier' sidecar on '{}': {e}",
                        j.dst.display()
                    ),
                })?;
            z_out
                .write_all(&wsl_zone_bytes)
                .map_err(|e| JobError::StreamPreservation {
                    stream: "Zone.Identifier".into(),
                    reason: format!(
                        "failed writing WSL ':Zone.Identifier' sidecar on '{}': {e}",
                        j.dst.display()
                    ),
                })?;
        }

        let creation_i64 = ((src_info.ftCreationTime.dwHighDateTime as i64) << 32)
            | (src_info.ftCreationTime.dwLowDateTime as i64);
        let write_i64 = src_write_u64 as i64;
        let mut final_attrs = src_info.dwFileAttributes
            & !(FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0);
        if final_attrs == 0 {
            final_attrs = FILE_ATTRIBUTE_NORMAL.0;
        }
        let basic = FILE_BASIC_INFO {
            CreationTime: creation_i64,
            LastAccessTime: 0,
            LastWriteTime: write_i64,
            ChangeTime: 0,
            FileAttributes: final_attrs,
        };
        unsafe {
            SetFileInformationByHandle(
                HANDLE(owned.file.as_raw_handle()),
                FileBasicInfo,
                (&basic as *const FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        }
        .map_err(|e| {
            JobError::Safety(format!(
                "published '{}' at '{}' but applying final timestamps/attributes failed: {e}",
                j.src.display(),
                j.dst.display()
            ))
        })?;

        if let Some(issue) = commit_out.post_publish_issue {
            return Err(match issue {
                PostPublishIssue::RetainedAside { aside_path, reason } => {
                    JobError::Safety(format!(
                        "published '{}' but superseded replacement target remains retained at '{}': {reason}",
                        j.dst.display(),
                        aside_path.display()
                    ))
                }
                PostPublishIssue::Journal(jerr) => JobError::Journal(jerr),
            });
        }

        let dst_id = crate::fastdelete::file_identity_of_handle(&owned.file).ok();
        let dst_parent_id = commit_out.dst_parent_id.or_else(|| {
            j.dst
                .parent()
                .and_then(|p| crate::fastdelete::dir_identity(p).ok())
        });
        if !run.is_move
            && let Ok(art) = crate::fileops::capture_file_artifact_from_handle(
                run.tracker.op_id,
                j.src.clone(),
                j.dst.clone(),
                &mut owned.file,
                Some(copied_sha256),
                j.replace,
            )
        {
            run.tracker.record_copy_artifact(art);
        }
        Ok(CopiedFile {
            src: j.src.clone(),
            dst: j.dst.clone(),
            src_id: Some(actual_src_id),
            src_parent_id,
            dst_id,
            dst_parent_id,
            omit_wsl_zone_identifier,
        })
    })();

    // NEVER delete `owned.file` once `published_to_dst == true` (it is now live at `j.dst`!);
    // also keep `.rfpart` untouched during `SimulatedInterruption` so crash-resume sees authentic state.
    if let Err(ref err) = result {
        #[cfg(test)]
        let keep_for_sim = matches!(err, JobError::SimulatedInterruption(_));
        #[cfg(not(test))]
        let keep_for_sim = {
            let _ = err;
            false
        };
        if !published_to_dst && !keep_for_sim {
            delete_handle_clearing_readonly(&owned.file);
        }
    }
    result
}

#[cfg(test)]
fn run_job(j: &Job, job_slot: usize, run: &Run) -> Result<(), JobError> {
    run_job_recorded(j, job_slot, run).map(|_| ())
}

fn run_job_recorded(j: &Job, job_slot: usize, run: &Run) -> Result<Option<CopiedFile>, JobError> {
    match j.op {
        Op::Rename => {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_LIST_DIRECTORY_RAW: u32 = 0x0001;
            const DELETE_RAW: u32 = 0x0001_0000;
            const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
            const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
            const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

            #[cfg(test)]
            run.fire_before_final_commit(Op::Rename, &j.src, &j.dst, j.replace);

            if run.src_has_reparse_ancestor(&j.src) {
                return Err(JobError::Safety(format!(
                    "rename source '{}' ancestor became a reparse point",
                    j.src.display()
                )));
            }
            let Some(expected_src) = j.expected_src_id else {
                return Err(JobError::Safety(format!(
                    "rename source '{}' lacks approved object identity",
                    j.src.display()
                )));
            };
            let open_src = |share: u32| {
                std::fs::OpenOptions::new()
                    .access_mode(DELETE_RAW | FILE_LIST_DIRECTORY_RAW | FILE_READ_ATTRIBUTES_RAW)
                    .share_mode(share) // never FILE_SHARE_DELETE!
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
                    .open(&j.src)
            };
            let src_handle = match open_src(1) {
                Ok(f) => f,
                Err(_) => open_src(1 | 2).map_err(|e| {
                    JobError::Safety(format!(
                        "rename source '{}' could not be locked against deletion/replacement: {e}",
                        j.src.display()
                    ))
                })?,
            };
            let actual_src = node_identity_of_handle(&src_handle).map_err(|e| {
                JobError::Safety(format!(
                    "rename source '{}' ceased to be a plain file/directory: {e}",
                    j.src.display()
                ))
            })?;
            if actual_src != expected_src {
                return Err(JobError::Safety(format!(
                    "rename source '{}' changed after planning (expected {expected_src:?}, found {actual_src:?})",
                    j.src.display()
                )));
            }
            if run.src_has_reparse_ancestor(&j.src) {
                return Err(JobError::Safety(format!(
                    "rename source '{}' ancestor redirected during lock acquisition",
                    j.src.display()
                )));
            }
            let commit_out =
                commit_handle_into_approved_destination(&src_handle, j, job_slot, run, false)?;
            run.add(j.size, Some(&j.src));
            if let Some(issue) = commit_out.post_publish_issue {
                return Err(match issue {
                    PostPublishIssue::RetainedAside { aside_path, reason } => {
                        JobError::Safety(format!(
                            "renamed '{}' -> '{}' but superseded replacement target remains retained at '{}': {reason}",
                            j.src.display(),
                            j.dst.display(),
                            aside_path.display()
                        ))
                    }
                    PostPublishIssue::Journal(jerr) => JobError::Journal(jerr),
                });
            }
            Ok(None)
        }
        Op::Copy => {
            let mut is_fallback = false;

            // 1. Resumed restartable carry-on: `locked.hold` was opened at `resume()` validation
            //    with `FILE_READ_DATA | DELETE` and `share_mode(FILE_SHARE_READ)`, keeping the
            //    verified partial locked across the pre-write seam and relocating it by `HANDLE`
            //    into the controlled `SE_DACL_PROTECTED` `.rfstage-*` namespace right before `CopyFile2`.
            if j.resume {
                if let Some(locked) = run.take_resumed_partial(&j.dst) {
                    if plain_file_inode_of_handle(&locked.hold).ok() != Some(locked.inode) {
                        return Err(JobError::Safety(format!(
                            "resumed partial '{}' lost expected inode before write",
                            locked.path.display()
                        )));
                    }
                    #[cfg(test)]
                    run.fire_before_stage_write(
                        StageWritePhase::ResumeCarryOn,
                        &j.src,
                        &j.dst,
                        &locked.path,
                    );

                    if run.src_has_reparse_ancestor(&j.src) {
                        return Err(JobError::Safety(format!(
                            "source '{}' ancestor became a reparse point before resume write",
                            j.src.display()
                        )));
                    }
                    if let Some(exp_src) = j.expected_src_id {
                        let cur_src = capture_node_identity(&j.src);
                        if cur_src != Some(exp_src) {
                            return Err(JobError::Safety(format!(
                                "source '{}' changed before resumed write (expected {exp_src:?}, found {cur_src:?})",
                                j.src.display()
                            )));
                        }
                    }

                    let Some(dst_parent) = j.dst.parent() else {
                        return Err(JobError::Safety(format!(
                            "destination '{}' has no parent",
                            j.dst.display()
                        )));
                    };
                    let stage_dir = run.ensure_controlled_stage_dir(dst_parent)?;
                    let name = j
                        .dst
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let relocated_path = stage_dir.path.join(format!(
                        ".{name}.{}.{}.rfpart",
                        run.tag,
                        next_stage_nonce()
                    ));
                    let old_part_path = locked.path.clone();
                    let expected_inode = locked.inode;
                    // Persist durable `"TR"` relocation intent (`old_part_path -> relocated_path` +
                    // `expected_inode`) and `FlushFileBuffers`-sync BEFORE relocating `locked.hold` (`B04-02`).
                    run.record_partial_relocation_for_slot_checked(
                        job_slot,
                        &old_part_path,
                        &relocated_path,
                        expected_inode,
                    )
                    .map_err(|e| {
                        JobError::Journal(format!(
                            "failed persisting partial relocation intent for '{}' (recoverable partial retained at '{}'): {e}",
                            j.dst.display(),
                            old_part_path.display()
                        ))
                    })?;
                    rename_handle_no_replace(&locked.hold, &relocated_path).map_err(|e| {
                        JobError::Safety(format!(
                            "failed to relocate pinned partial '{}' into controlled staging: {e}",
                            old_part_path.display()
                        ))
                    })?;
                    if plain_file_inode_of_handle(&locked.hold).ok() != Some(expected_inode) {
                        return Err(JobError::Safety(format!(
                            "relocated partial '{}' lost expected inode",
                            relocated_path.display()
                        )));
                    }
                    if let Err(e) = run.record_partial_for_slot_checked(
                        job_slot,
                        &relocated_path,
                        expected_inode,
                    ) {
                        let rolled_back =
                            rename_handle_no_replace(&locked.hold, &old_part_path).is_ok();
                        if let Some(ro_attrs) = locked.restore_readonly_attrs {
                            let _ = set_file_attributes_on_handle_checked(&locked.hold, ro_attrs);
                        }
                        let retained_at = if rolled_back {
                            &old_part_path
                        } else {
                            &relocated_path
                        };
                        drop(locked.hold);
                        return Err(JobError::Journal(format!(
                            "failed persisting relocated partial record for '{}'; recoverable partial retained at '{}': {e}",
                            j.dst.display(),
                            retained_at.display()
                        )));
                    }
                    if let Some(ro_attrs) = locked.restore_readonly_attrs {
                        if let Err(ae) =
                            set_file_attributes_on_handle_checked(&locked.hold, ro_attrs)
                        {
                            drop(locked.hold);
                            return Err(JobError::Safety(format!(
                                "failed restoring partial attributes on '{}': {ae}",
                                relocated_path.display()
                            )));
                        }
                    }
                    drop(locked.hold);
                    try_prune_empty_crashed_stage_parent(&old_part_path, &run.tag);

                    let pre_src_id = crate::fastdelete::file_identity(&j.src).ok();
                    let pre_src_parent_id = j
                        .src
                        .parent()
                        .and_then(|p| crate::fastdelete::dir_identity(p).ok());
                    match copy_file_restartable(&j.src, &relocated_path, j.size, run, true, None) {
                        Ok(()) => {
                            let (commit_handle, _) = open_locked_verified_part_for_commit(
                                &relocated_path,
                                Some(expected_inode),
                            )?;
                            let omit_wsl_zone_identifier =
                                match verify_restartable_staged_named_streams(
                                    &j.src,
                                    &j.dst,
                                    pre_src_id,
                                    &commit_handle,
                                    &relocated_path,
                                    expected_inode,
                                    run,
                                ) {
                                    Ok(omit) => omit,
                                    Err(err) => {
                                        delete_handle_clearing_readonly(&commit_handle);
                                        return Err(err);
                                    }
                                };
                            #[cfg(test)]
                            RESTART_CARRIED_ON_COUNT.fetch_add(1, Ordering::Relaxed);
                            log::info!("fastcopy: carried on {} where it stopped", j.dst.display());
                            match commit_handle_into_approved_destination(
                                &commit_handle,
                                j,
                                job_slot,
                                run,
                                true,
                            ) {
                                Ok(commit_out) => {
                                    if let Some(issue) = commit_out.post_publish_issue {
                                        return Err(match issue {
                                            PostPublishIssue::RetainedAside {
                                                aside_path,
                                                reason,
                                            } => JobError::Safety(format!(
                                                "published '{}' but superseded replacement target remains retained at '{}': {reason}",
                                                j.dst.display(),
                                                aside_path.display()
                                            )),
                                            PostPublishIssue::Journal(jerr) => {
                                                JobError::Journal(jerr)
                                            }
                                        });
                                    }
                                    let mut commit_handle_mut = commit_handle;
                                    if !run.is_move
                                        && let Ok(art) =
                                            crate::fileops::capture_file_artifact_from_handle(
                                                run.tracker.op_id,
                                                j.src.clone(),
                                                j.dst.clone(),
                                                &mut commit_handle_mut,
                                                None,
                                                j.replace,
                                            )
                                    {
                                        run.tracker.record_copy_artifact(art);
                                    }
                                    let dst_id = crate::fastdelete::file_identity_of_handle(
                                        &commit_handle_mut,
                                    )
                                    .ok();
                                    let dst_parent_id = commit_out.dst_parent_id.or_else(|| {
                                        j.dst
                                            .parent()
                                            .and_then(|p| crate::fastdelete::dir_identity(p).ok())
                                    });
                                    return Ok(Some(CopiedFile {
                                        src: j.src.clone(),
                                        dst: j.dst.clone(),
                                        src_id: pre_src_id,
                                        src_parent_id: pre_src_parent_id,
                                        dst_id,
                                        dst_parent_id,
                                        omit_wsl_zone_identifier,
                                    }));
                                }
                                Err(err) => {
                                    #[cfg(test)]
                                    let keep_for_sim =
                                        matches!(err, JobError::SimulatedInterruption(_));
                                    #[cfg(not(test))]
                                    let keep_for_sim = false;
                                    if !keep_for_sim {
                                        delete_handle_clearing_readonly(&commit_handle);
                                    }
                                    return Err(err);
                                }
                            }
                        }
                        Err(e) if run.cancelled() => {
                            remove_verified_part_by_inode(&relocated_path, expected_inode);
                            return Err(JobError::Io(e));
                        }
                        Err(e) => {
                            #[cfg(test)]
                            RESTART_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
                            log::info!(
                                "fastcopy: resume of {} failed ({e}), copying it again",
                                j.dst.display()
                            );
                            remove_verified_part_by_inode(&relocated_path, expected_inode);
                            is_fallback = true;
                        }
                    }
                }
            }

            // 2a. Fresh or fallback restartable copy (`copies_restartably == true`): writes into a
            //     brand-new path inside the controlled `SE_DACL_PROTECTED` `.rfstage-*` namespace
            //     strictly with `COPY_FILE_FAIL_IF_EXISTS | COPY_FILE_RESTARTABLE` so an existing
            //     or substituted path is rejected atomically at open before any byte is written.
            if copies_restartably(run.restartable, j.size, &j.src, &j.dst) {
                if run.src_has_reparse_ancestor(&j.src) {
                    return Err(JobError::Safety(format!(
                        "source '{}' ancestor became a reparse point before restartable copy",
                        j.src.display()
                    )));
                }
                let pre_src_id = crate::fastdelete::file_identity(&j.src).ok();
                if let Some(exp_node) = j.expected_src_id {
                    let cur_node = pre_src_id.map(NodeIdentity::File);
                    if cur_node.is_none_or(|a| !exp_node.same_inode(a))
                        || ((run.is_move || j.replace) && cur_node != Some(exp_node))
                    {
                        return Err(JobError::Safety(format!(
                            "source '{}' changed before restartable copy (expected {exp_node:?}, found {cur_node:?})",
                            j.src.display()
                        )));
                    }
                }
                let pre_src_parent_id = j
                    .src
                    .parent()
                    .and_then(|p| crate::fastdelete::dir_identity(p).ok());
                let (stage_dir, stage_path) = allocate_fresh_restartable_stage_path(run, &j.dst)?;
                #[cfg(test)]
                run.fire_before_stage_write(
                    if is_fallback {
                        StageWritePhase::FallbackRestartable
                    } else {
                        StageWritePhase::FreshRestartable
                    },
                    &j.src,
                    &j.dst,
                    &stage_path,
                );
                #[cfg(not(test))]
                let _ = is_fallback;

                let recorded_flag = AtomicBool::new(false);
                let recorded_inode: Mutex<Option<(u32, u32, u32)>> = Mutex::new(None);
                let cb_journal_err: Mutex<Option<String>> = Mutex::new(None);
                if let Err(e) = copy_file_restartable(
                    &j.src,
                    &stage_path,
                    j.size,
                    run,
                    false,
                    Some((
                        &stage_path,
                        job_slot,
                        &recorded_flag,
                        &recorded_inode,
                        &cb_journal_err,
                    )),
                ) {
                    let captured = *recorded_inode.lock().unwrap();
                    if let Some(jerr) = cb_journal_err.into_inner().unwrap() {
                        if let Some(owned_inode) = captured {
                            remove_verified_part_by_inode(&stage_path, owned_inode);
                        }
                        return Err(JobError::Journal(format!(
                            "failed persisting staging partial journal record for '{}': {jerr}",
                            j.dst.display()
                        )));
                    }
                    let code = (e.code().0 as u32) & 0xFFFF;
                    if captured.is_none()
                        && (code == 80
                            || code == 183
                            || std::fs::symlink_metadata(&stage_path).is_ok())
                    {
                        // `COPY_FILE_FAIL_IF_EXISTS` rejected an unowned intruder at `stage_path`
                        // (including `ERROR_ACCESS_DENIED` when the intruder carries `READONLY`/`HIDDEN`
                        // or is a directory) before opening or writing a single byte — leave untouched!
                        return Err(JobError::Safety(format!(
                            "staging collision detected at '{}' ({e}); intruder left untouched",
                            stage_path.display()
                        )));
                    }
                    if !run.restartable || run.cancelled() {
                        if let Some(owned_inode) = captured {
                            remove_verified_part_by_inode(&stage_path, owned_inode);
                        }
                    }
                    return Err(JobError::Io(e));
                }
                if let Some(jerr) = cb_journal_err.into_inner().unwrap() {
                    if let Some(owned_inode) = *recorded_inode.lock().unwrap() {
                        remove_verified_part_by_inode(&stage_path, owned_inode);
                    }
                    return Err(JobError::Journal(format!(
                        "failed persisting staging partial journal record for '{}': {jerr}",
                        j.dst.display()
                    )));
                }

                let stage_still_valid = stage_dir
                    .guard
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|g| crate::fastdelete::dir_identity_of_handle(g).ok())
                    == Some(stage_dir.inode);
                if !stage_still_valid {
                    return Err(JobError::Safety(format!(
                        "controlled staging directory '{}' changed identity during restartable copy",
                        stage_dir.path.display()
                    )));
                }
                let captured = *recorded_inode.lock().unwrap();
                let (commit_handle, verified_inode) =
                    open_locked_verified_part_for_commit(&stage_path, captured)?;
                if captured.is_none() {
                    if let Err(je) =
                        run.record_partial_for_slot_checked(job_slot, &stage_path, verified_inode)
                    {
                        delete_handle_clearing_readonly(&commit_handle);
                        return Err(JobError::Journal(format!(
                            "failed persisting staging partial journal record for '{}': {je}",
                            j.dst.display()
                        )));
                    }
                }
                let omit_wsl_zone_identifier = match verify_restartable_staged_named_streams(
                    &j.src,
                    &j.dst,
                    pre_src_id,
                    &commit_handle,
                    &stage_path,
                    verified_inode,
                    run,
                ) {
                    Ok(omit) => omit,
                    Err(err) => {
                        delete_handle_clearing_readonly(&commit_handle);
                        return Err(err);
                    }
                };
                return match commit_handle_into_approved_destination(
                    &commit_handle,
                    j,
                    job_slot,
                    run,
                    true,
                ) {
                    Ok(commit_out) => {
                        if let Some(issue) = commit_out.post_publish_issue {
                            return Err(match issue {
                                PostPublishIssue::RetainedAside { aside_path, reason } => {
                                    JobError::Safety(format!(
                                        "published '{}' but superseded replacement target remains retained at '{}': {reason}",
                                        j.dst.display(),
                                        aside_path.display()
                                    ))
                                }
                                PostPublishIssue::Journal(jerr) => JobError::Journal(jerr),
                            });
                        }
                        let mut commit_handle_mut = commit_handle;
                        if !run.is_move
                            && let Ok(art) = crate::fileops::capture_file_artifact_from_handle(
                                run.tracker.op_id,
                                j.src.clone(),
                                j.dst.clone(),
                                &mut commit_handle_mut,
                                None,
                                j.replace,
                            )
                        {
                            run.tracker.record_copy_artifact(art);
                        }
                        let dst_id =
                            crate::fastdelete::file_identity_of_handle(&commit_handle_mut).ok();
                        let dst_parent_id = commit_out.dst_parent_id.or_else(|| {
                            j.dst
                                .parent()
                                .and_then(|p| crate::fastdelete::dir_identity(p).ok())
                        });
                        Ok(Some(CopiedFile {
                            src: j.src.clone(),
                            dst: j.dst.clone(),
                            src_id: pre_src_id,
                            src_parent_id: pre_src_parent_id,
                            dst_id,
                            dst_parent_id,
                            omit_wsl_zone_identifier,
                        }))
                    }
                    Err(err) => {
                        #[cfg(test)]
                        let keep_for_sim = matches!(err, JobError::SimulatedInterruption(_));
                        #[cfg(not(test))]
                        let keep_for_sim = false;
                        if !keep_for_sim {
                            delete_handle_clearing_readonly(&commit_handle);
                        }
                        Err(err)
                    }
                };
            }

            // 2b. Non-restartable fresh or fallback copy: exclusively creates `OwnedPartHandle`
            //     (`create_new(true)`, `share_mode(FILE_SHARE_READ)`) inside `.rfstage-*` and keeps
            //     that single kernel `HANDLE` open through streaming, commit, and metadata apply.
            let owned = allocate_owned_part_handle(run, &j.dst)?;
            if let Err(je) = run.record_partial_for_slot_checked(job_slot, &owned.path, owned.inode)
            {
                delete_handle_clearing_readonly(&owned.file);
                return Err(JobError::Journal(format!(
                    "failed persisting staging partial journal record for '{}': {je}",
                    j.dst.display()
                )));
            }
            #[cfg(test)]
            run.fire_before_stage_write(
                if is_fallback {
                    StageWritePhase::FallbackHandle
                } else {
                    StageWritePhase::FreshHandle
                },
                &j.src,
                &j.dst,
                &owned.path,
            );
            stream_into_owned_handle_and_commit(owned, j, job_slot, run).map(Some)
        }
    }
}

/// Identity-bound record of a file copied by our engine during the current (or resumed) run.
#[derive(Clone, Debug)]
pub(crate) struct CopiedFile {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub src_id: Option<crate::fastdelete::FileIdentity>,
    pub src_parent_id: Option<(u32, u32, u32)>,
    pub dst_id: Option<crate::fastdelete::FileIdentity>,
    pub dst_parent_id: Option<(u32, u32, u32)>,
    pub omit_wsl_zone_identifier: bool,
}

impl CopiedFile {
    #[allow(dead_code)]
    pub(crate) fn capture_existing(src: PathBuf, dst: PathBuf) -> Self {
        let src_id = crate::fastdelete::file_identity(&src).ok();
        let src_parent_id = src
            .parent()
            .and_then(|p| crate::fastdelete::dir_identity(p).ok());
        let dst_id = crate::fastdelete::file_identity(&dst).ok();
        let dst_parent_id = dst
            .parent()
            .and_then(|p| crate::fastdelete::dir_identity(p).ok());
        let omit_wsl_zone_identifier = DROP_WSL_ZONE.load(Ordering::Relaxed) && on_wsl(&dst);
        Self {
            src,
            dst,
            src_id,
            src_parent_id,
            dst_id,
            dst_parent_id,
            omit_wsl_zone_identifier,
        }
    }
}

/// Structured record of a source NTFS named stream whose preservation could not be guaranteed (`B04-01`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct StreamPreservationIssue {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub stream: String,
    pub reason: String,
}

/// Typed error surfaced on [`Transfer::Copy`] when one or more source NTFS named alternate data
/// streams cannot be preserved on the destination (`B04-01`), retaining the recovery journal.
#[derive(Clone, Debug)]
pub struct StreamPreservationError {
    pub stream_errors: Vec<StreamPreservationIssue>,
    pub journal_path: Option<PathBuf>,
}

impl std::fmt::Display for StreamPreservationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Transfer aborted because {} NTFS named stream(s) could not be preserved",
            self.stream_errors.len()
        )?;
        if let Some(first) = self.stream_errors.first() {
            write!(
                f,
                " ('{}' -> '{}' [:{}:$DATA]: {})",
                first.src.display(),
                first.dst.display(),
                first.stream,
                first.reason
            )?;
        }
        if let Some(jrn) = &self.journal_path {
            write!(f, " [journal: {}]", jrn.display())?;
        }
        Ok(())
    }
}

impl std::error::Error for StreamPreservationError {}

/// Typed error surfaced when a copy or move encounters a staging-ownership, source-identity, or
/// approved-replacement-target violation (`B03-02`), preserving all unrelated files/attributes and
/// retaining the `.jrn` recovery journal on disk.
#[derive(Clone, Debug)]
pub struct TransferSafetyError {
    pub safety_errors: Vec<(PathBuf, PathBuf, String)>,
    pub journal_path: Option<PathBuf>,
}

impl std::fmt::Display for TransferSafetyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Transfer aborted due to {} staging/target ownership safety conflict(s)",
            self.safety_errors.len()
        )?;
        if let Some((src, dst, reason)) = self.safety_errors.first() {
            write!(f, " ('{}' -> '{}': {reason})", src.display(), dst.display())?;
        }
        if let Some(jrn) = &self.journal_path {
            write!(f, " [journal: {}]", jrn.display())?;
        }
        Ok(())
    }
}

impl std::error::Error for TransferSafetyError {}

/// Typed error surfaced when durable journal initialization, recovery-intent persistence (`"T"`,
/// `"TR"`, `"RA"`, `"RC"`, `"F"`), or `FlushFileBuffers` syncing fails (`B04-02`).
#[derive(Clone, Debug)]
pub struct JournalPersistenceError {
    pub journal_errors: Vec<String>,
    pub journal_path: Option<PathBuf>,
}

impl std::fmt::Display for JournalPersistenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Transfer aborted due to {} durable journal persistence failure(s)",
            self.journal_errors.len()
        )?;
        if let Some(first) = self.journal_errors.first() {
            write!(f, " ({first})")?;
        }
        if let Some(jrn) = &self.journal_path {
            write!(f, " [journal: {}]", jrn.display())?;
        }
        Ok(())
    }
}

impl std::error::Error for JournalPersistenceError {}

/// Typed error surfaced when a destructive [`Transfer::Move`] fails verification, encounters a
/// staging/target ownership violation (`B03-02`), named-stream preservation failure (`B04-01`),
/// durable journal failure (`B04-02`), or fails to remove one or more verified source items,
/// preserving item-level outcomes and a local JSON recovery record on disk.
#[derive(Clone, Debug)]
pub struct MoveCleanupError {
    pub report: crate::fastdelete::CleanupReport,
    pub unverified: Vec<PathBuf>,
    pub plan_errors: Vec<(PathBuf, String)>,
    pub dir_errors: Vec<(PathBuf, PathBuf, String)>,
    pub safety_errors: Vec<(PathBuf, PathBuf, String)>,
    pub stream_errors: Vec<StreamPreservationIssue>,
    pub journal_errors: Vec<String>,
    pub recovery_path: Option<PathBuf>,
    pub journal_path: Option<PathBuf>,
}

impl std::fmt::Display for MoveCleanupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut wrote = false;
        if !self.plan_errors.is_empty() {
            write!(
                f,
                "Enumeration/planning failed on {} path(s)",
                self.plan_errors.len()
            )?;
            wrote = true;
        }
        if !self.dir_errors.is_empty() {
            if wrote {
                write!(f, "; ")?;
            }
            write!(
                f,
                "Destination directory creation/validation failed on {} folder(s)",
                self.dir_errors.len()
            )?;
            wrote = true;
        }
        if !self.safety_errors.is_empty() {
            if wrote {
                write!(f, "; ")?;
            }
            write!(
                f,
                "Staging/target ownership check rejected {} item(s)",
                self.safety_errors.len()
            )?;
            if let Some((_, dst, reason)) = self.safety_errors.first() {
                write!(f, " ('{}': {reason})", dst.display())?;
            }
            wrote = true;
        }
        if !self.stream_errors.is_empty() {
            if wrote {
                write!(f, "; ")?;
            }
            write!(
                f,
                "NTFS named-stream preservation rejected {} item(s) (source retained)",
                self.stream_errors.len()
            )?;
            if let Some(first) = self.stream_errors.first() {
                write!(
                    f,
                    " ('{}' [:{}:$DATA]: {})",
                    first.src.display(),
                    first.stream,
                    first.reason
                )?;
            }
            wrote = true;
        }
        if !self.journal_errors.is_empty() {
            if wrote {
                write!(f, "; ")?;
            }
            write!(
                f,
                "Durable journal persistence failed on {} event(s)",
                self.journal_errors.len()
            )?;
            if let Some(first) = self.journal_errors.first() {
                write!(f, " ({first})")?;
            }
            wrote = true;
        }
        if !self.unverified.is_empty() {
            if wrote {
                write!(f, "; ")?;
            }
            let names: Vec<String> = self
                .unverified
                .iter()
                .take(5)
                .filter_map(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .collect();
            write!(
                f,
                "{NOT_VERIFIED}: {} ({})",
                self.unverified.len(),
                names.join(", ")
            )?;
            wrote = true;
        }
        if self.report.has_failures() {
            if wrote {
                write!(f, "; ")?;
            }
            let failed_files = self
                .report
                .files
                .iter()
                .filter(|(_, _, o)| !matches!(o, crate::fastdelete::FileCleanupOutcome::Removed))
                .count();
            let failed_dirs = self
                .report
                .dirs
                .iter()
                .filter(|(_, o)| {
                    matches!(
                        o,
                        crate::fastdelete::DirCleanupOutcome::SkippedReparseOrRedirected
                            | crate::fastdelete::DirCleanupOutcome::SkippedChangedIdentity { .. }
                            | crate::fastdelete::DirCleanupOutcome::Failed { .. }
                    )
                })
                .count();
            write!(
                f,
                "Move source cleanup incomplete ({failed_files} file(s), {failed_dirs} folder(s) retained)"
            )?;
        }
        if let Some(rec) = &self.recovery_path {
            write!(f, " [recovery: {}]", rec.display())?;
        }
        if let Some(jrn) = &self.journal_path {
            write!(f, " [journal: {}]", jrn.display())?;
        }
        Ok(())
    }
}

impl std::error::Error for MoveCleanupError {}

/// Copies `src_dir`'s directory attributes onto `dst_dir` strictly through an open directory
/// handle whose `(volume_serial, file_index_high, file_index_low)` matches `expected_dst_id`,
/// refusing to modify any replacement file, symlink, junction, or swapped directory.
fn set_verified_dir_attributes(src_dir: &Path, dst_dir: &Path, expected_dst_id: (u32, u32, u32)) {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_BASIC_INFO, FileBasicInfo,
        GetFileInformationByHandle, SetFileInformationByHandle,
    };
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_READ_ATTRIBUTES_RIGHT: u32 = 0x0080;
    const FILE_WRITE_ATTRIBUTES_RIGHT: u32 = 0x0100;

    let Ok(src_meta) = std::fs::symlink_metadata(src_dir) else {
        return;
    };
    if is_reparse(&src_meta) || !src_meta.is_dir() {
        return;
    }
    let Ok(dst_handle) = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES_RIGHT | FILE_WRITE_ATTRIBUTES_RIGHT)
        .share_mode(1)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dst_dir)
    else {
        return;
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(HANDLE(dst_handle.as_raw_handle()), &mut info) }.is_err()
    {
        return;
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0
    {
        return;
    }
    let actual_id = (
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    );
    if actual_id != expected_dst_id {
        return;
    }
    let basic = FILE_BASIC_INFO {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: 0,
        ChangeTime: 0,
        FileAttributes: src_meta.file_attributes() & !FILE_ATTRIBUTE_REPARSE_POINT.0,
    };
    let _ = unsafe {
        SetFileInformationByHandle(
            HANDLE(dst_handle.as_raw_handle()),
            FileBasicInfo,
            (&basic as *const FILE_BASIC_INFO).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
}

/// What a transfer did here: undo pairs, files copied (source, copy), and what is left for
/// the shell.
#[derive(Default)]
pub struct Outcome {
    pub undo: Vec<(PathBuf, PathBuf)>,
    /// Single files that failed here: (source, destination folder).
    pub failed: Vec<(PathBuf, PathBuf)>,
    /// Top-level sources the shell should transfer whole.
    pub whole: Vec<PathBuf>,
    /// Items rejected due to staging-ownership, source-mutation, or target-identity conflicts (`B03-02`).
    pub safety_errors: Vec<(PathBuf, PathBuf, String)>,
    /// Items rejected because one or more source NTFS named streams could not be preserved (`B04-01`).
    pub stream_errors: Vec<StreamPreservationIssue>,
    /// Durable journal write or `FlushFileBuffers` sync errors encountered during the run (`B04-02`).
    pub journal_errors: Vec<String>,
    copied: Vec<CopiedFile>,
    src_dirs: Vec<PathBuf>,
    src_dir_ids: std::collections::HashMap<PathBuf, (u32, u32, u32)>,
    src_to_dst_dirs: std::collections::HashMap<PathBuf, PathBuf>,
    verified_dst_dirs: std::collections::HashMap<PathBuf, (u32, u32, u32)>,
    plan_errors: Vec<(PathBuf, String)>,
    dir_errors: Vec<(PathBuf, PathBuf, String)>,
    cancelled: bool,
}

fn attach_retained_journal_path(res: &mut anyhow::Result<bool>, jr_path: PathBuf) {
    if let Err(err) = res {
        if let Some(mce) = err.downcast_mut::<MoveCleanupError>() {
            mce.journal_path = Some(jr_path);
            return;
        }
        if let Some(tse) = err.downcast_mut::<TransferSafetyError>() {
            tse.journal_path = Some(jr_path);
            return;
        }
        if let Some(spe) = err.downcast_mut::<StreamPreservationError>() {
            spe.journal_path = Some(jr_path);
            return;
        }
        if let Some(jpe) = err.downcast_mut::<JournalPersistenceError>() {
            jpe.journal_path = Some(jr_path);
        }
    }
}

/// Plans, asks about conflicts, journals the plan and runs a transfer with our engine (`rename`
/// = a move on one volume). Everything it can't do is in the returned leftovers. The journal is
/// returned open: the caller closes it once `finish` is done (a crash before that leaves it).
fn execute(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: &Tracker,
    threads: usize,
    rename: bool,
) -> (Outcome, Option<Jr>) {
    let mut reserved = HashSet::new();
    execute_with_reserved(
        kind,
        sources,
        dest_dir,
        tracker,
        threads,
        rename,
        &mut reserved,
    )
}

/// Asks until the copies fit (`short` gives the bytes free while they do not), or the user goes on anyway. `false` = cancelled.
fn settle_room(short: impl Fn() -> Option<u64>, ask: impl Fn(u64) -> NoRoom) -> bool {
    while let Some(free) = short() {
        match ask(free) {
            NoRoom::Retry => {}
            NoRoom::Anyway => return true,
            NoRoom::Cancel => return false,
        }
    }
    true
}

/// The bytes free on `dir`'s disk when copies of `need` bytes do not fit there. None too when they may take less room than that: into a
/// compressed folder, and within one ReFS disk (a copy shares its blocks with the original).
fn short_of_room(need: u64, sources: &[PathBuf], dir: &Path) -> Option<u64> {
    use std::os::windows::fs::MetadataExt;
    let (free, total) = crate::drives::space_of(dir)?;
    if free >= need || total == 0 {
        return None;
    }
    let compressed = std::fs::metadata(dir)
        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_COMPRESSED.0 != 0);
    let root = format!("{}\\", volume_key(dir));
    let shared = sources.iter().all(|s| same_volume(s, dir))
        && crate::drives::label_and_fs_of(Path::new(&root)).is_some_and(|(_, fs)| fs == "ReFS");
    (!compressed && !shared).then_some(free)
}

fn execute_with_reserved(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: &Tracker,
    threads: usize,
    rename: bool,
    reserved: &mut HashSet<String>,
) -> (Outcome, Option<Jr>) {
    execute_with_reserved_inner(
        kind,
        sources,
        dest_dir,
        tracker,
        threads,
        rename,
        reserved,
        #[cfg(test)]
        None,
    )
}

fn execute_with_reserved_inner<'a>(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: &'a Tracker,
    threads: usize,
    rename: bool,
    reserved: &mut HashSet<String>,
    #[cfg(test)] stage_hooks: Option<&'a StageTestHooks<'a>>,
) -> (Outcome, Option<Jr>) {
    let mut p = plan_with_reserved(sources, dest_dir, rename, reserved);
    if !p.conflicts.is_empty() {
        let list: Vec<Conflict> = p.conflicts.iter().map(|c| c.0.clone()).collect();
        let answers = match &tracker.ask {
            Some(ask) => ask(&list),
            None => Some(vec![Resolve::KeepBoth; list.len()]),
        };
        match answers {
            Some(a) => p.resolve(&a),
            None => {
                return (
                    Outcome {
                        cancelled: true,
                        ..Default::default()
                    },
                    None,
                );
            }
        }
    }
    *reserved = p.taken.clone();
    let need = p
        .jobs
        .iter()
        .filter(|j| j.op == Op::Copy)
        .map(|j| j.size)
        .sum::<u64>()
        .saturating_sub(p.replaced);
    let ask = |free| {
        tracker
            .no_room
            .as_ref()
            .map_or(NoRoom::Anyway, |ask| ask(dest_dir, need, free))
    };
    if !settle_room(|| short_of_room(need, sources, dest_dir), ask) {
        return (
            Outcome {
                cancelled: true,
                ..Default::default()
            },
            None,
        );
    }
    p.jobs = order(std::mem::take(&mut p.jobs));
    let jr = match journal_start_checked(
        kind,
        rename,
        tracker.verify_mode(),
        sources,
        dest_dir,
        &p,
        #[cfg(test)]
        stage_hooks,
    ) {
        Ok(jr) => jr,
        Err(e) => {
            return (
                Outcome {
                    journal_errors: vec![format!(
                        "failed initializing durable transfer journal: {e}"
                    )],
                    ..Default::default()
                },
                None,
            );
        }
    };
    let n = p.jobs.len();
    let out = run_jobs_inner(
        p,
        kind,
        sources,
        dest_dir,
        tracker,
        threads,
        jr.as_ref().map(|j| (j, (0..n).collect::<Vec<_>>())),
        Vec::new(),
        #[cfg(test)]
        stage_hooks,
    );
    (out, jr)
}

/// Creates the plan's folders and runs its jobs (already ordered) on `threads` threads.
/// `journal`: where finished jobs are recorded, with each job's index in the journal.
/// `already`: (source, copy) pairs done before (a resumed job), checked and finished like the
/// rest.
fn run_jobs(
    p: Plan,
    tracker: &Tracker,
    threads: usize,
    journal: Option<(&Jr, Vec<usize>)>,
    already: Vec<CopiedFile>,
) -> Outcome {
    run_jobs_inner(
        p,
        Transfer::Copy,
        &[],
        Path::new(""),
        tracker,
        threads,
        journal,
        already,
        #[cfg(test)]
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_jobs_inner<'a>(
    mut p: Plan,
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: &'a Tracker,
    threads: usize,
    journal: Option<(&'a Jr, Vec<usize>)>,
    already: Vec<CopiedFile>,
    #[cfg(test)] stage_hooks: Option<&'a StageTestHooks<'a>>,
) -> Outcome {
    let mut verified_dst_dirs: std::collections::HashMap<PathBuf, (u32, u32, u32)> =
        std::collections::HashMap::new();
    let mut created_new_dirs: std::collections::HashMap<PathBuf, (u32, u32, u32)> =
        std::collections::HashMap::new();
    let mut dir_errors: Vec<(PathBuf, PathBuf, String)> = Vec::new();

    for (src_d, dst_d) in &p.merged_dirs {
        match crate::fastdelete::dir_identity(dst_d) {
            Ok(id) => {
                verified_dst_dirs.insert(dst_d.clone(), id);
            }
            Err(e) => {
                log::warn!(
                    "fastcopy: merge destination directory {} invalid: {e}",
                    dst_d.display()
                );
                dir_errors.push((
                    src_d.clone(),
                    dst_d.clone(),
                    format!("merge destination invalid: {e}"),
                ));
            }
        }
    }

    let dst_to_src_new: std::collections::HashMap<String, PathBuf> = p
        .new_dirs
        .iter()
        .map(|(s, d)| (key(d), s.clone()))
        .collect();

    for d in &p.dirs {
        let mapped_src = dst_to_src_new.get(&key(d)).cloned().unwrap_or_default();
        if dir_errors
            .iter()
            .any(|(_, failed_dst, _)| inside(d, failed_dst))
        {
            dir_errors.push((
                mapped_src,
                d.clone(),
                "ancestor destination directory failed".into(),
            ));
            continue;
        }
        match create_dir_checked(d) {
            Ok(()) => match crate::fastdelete::dir_identity(d) {
                Ok(id) => {
                    verified_dst_dirs.insert(d.clone(), id);
                    created_new_dirs.insert(d.clone(), id);
                    if kind == Transfer::Copy {
                        tracker.record_copy_artifact(
                            crate::fileops::CommittedCopyArtifact::CreatedDir {
                                op_id: tracker.op_id,
                                dst: d.clone(),
                                volume_serial: id.0,
                                file_index_high: id.1,
                                file_index_low: id.2,
                            },
                        );
                    }
                }
                Err(e) => {
                    log::warn!(
                        "fastcopy: created folder {} failed plain-directory verification: {e}",
                        d.display()
                    );
                    dir_errors.push((
                        mapped_src,
                        d.clone(),
                        format!("created destination failed directory verification: {e}"),
                    ));
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if p.is_resumed {
                    match crate::fastdelete::dir_identity(d) {
                        Ok(id) => {
                            verified_dst_dirs.insert(d.clone(), id);
                        }
                        Err(id_err) => {
                            log::warn!(
                                "fastcopy: resumed folder {} blocked by non-directory/reparse: {id_err}",
                                d.display()
                            );
                            dir_errors.push((
                                mapped_src,
                                d.clone(),
                                format!("existing path is not a plain directory: {id_err}"),
                            ));
                        }
                    }
                } else {
                    log::warn!(
                        "fastcopy: planned new folder {} blocked by pre-existing object: {e}",
                        d.display()
                    );
                    dir_errors.push((
                        mapped_src,
                        d.clone(),
                        format!("destination path already exists unexpectedly: {e}"),
                    ));
                }
            }
            Err(e) => {
                log::warn!("fastcopy: mkdir {}: {e}", d.display());
                dir_errors.push((mapped_src, d.clone(), format!("mkdir failed: {e}")));
            }
        }
    }

    let jobs = std::mem::take(&mut p.jobs);
    let resumed_partials: std::collections::HashMap<PathBuf, Mutex<Option<LockedResumedPartial>>> =
        std::mem::take(&mut p.resumed_partials)
            .into_iter()
            .map(|(k, v)| (k, Mutex::new(Some(v))))
            .collect();
    let tag = journal
        .as_ref()
        .and_then(|(jr, _)| jr.path.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(unpredictable_run_tag);
    let journal_ctx = journal.as_ref().map(|(jr, ix)| (*jr, ix.as_slice()));
    let run = Run {
        tracker,
        tag,
        is_move: kind == Transfer::Move,
        dest_root: dest_dir.to_path_buf(),
        src_roots: sources.to_vec(),
        restartable: journal.is_some(),
        journal_ctx,
        resumed_partials,
        stage_dirs: Mutex::new(std::collections::HashMap::new()),
        #[cfg(test)]
        stage_hooks,
        total: jobs.iter().map(|j| j.size.max(1)).sum::<u64>().max(1),
        done: AtomicU64::new(0),
        cancel: AtomicI32::new(0),
        clock: Mutex::new((Instant::now(), 0)),
        last_report: Mutex::new(Instant::now() - Duration::from_secs(1)),
    };
    let next = AtomicUsize::new(0);
    let failed = Mutex::new(Vec::new());
    let safety_errors: Mutex<Vec<(PathBuf, PathBuf, String)>> = Mutex::new(Vec::new());
    let stream_errors: Mutex<Vec<StreamPreservationIssue>> = Mutex::new(Vec::new());
    let journal_errors: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let journal_failed_items: Mutex<Vec<(PathBuf, PathBuf)>> = Mutex::new(Vec::new());
    let done: Mutex<Vec<(usize, Option<CopiedFile>)>> = Mutex::new(Vec::new());
    let blocked_dst_dirs: Vec<PathBuf> = dir_errors.iter().map(|(_, d, _)| d.clone()).collect();
    std::thread::scope(|s| {
        for _ in 0..threads.clamp(1, jobs.len().max(1)) {
            s.spawn(|| {
                loop {
                    run.wait_if_paused();
                    if run.cancelled() {
                        return;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(j) = jobs.get(i) else { return };
                    if blocked_dst_dirs.iter().any(|bd| inside(&j.dst, bd)) {
                        continue;
                    }
                    match run_job_recorded(j, i, &run) {
                        Ok(copied_rec) => {
                            let dst_id_now = copied_rec.as_ref().and_then(|c| c.dst_id);
                            let mut j_ok = true;
                            if let Some((jr, ix)) = &journal {
                                #[cfg(test)]
                                let inject_f = run.journal_tag_fails_in_test("F");
                                #[cfg(not(test))]
                                let inject_f = false;
                                let f_res = if inject_f {
                                    Err(std::io::Error::other("injected journal 'F' record failure"))
                                } else {
                                    jr.done_with_id_checked(ix[i], dst_id_now)
                                };
                                if let Err(je) = f_res {
                                    j_ok = false;
                                    journal_failed_items
                                        .lock()
                                        .unwrap()
                                        .push((j.src.clone(), j.dst.clone()));
                                    journal_errors.lock().unwrap().push(format!(
                                        "failed recording journal completion for '{}' -> '{}': {je}",
                                        j.src.display(),
                                        j.dst.display()
                                    ));
                                }
                            }
                            if j_ok {
                                done.lock().unwrap().push((i, copied_rec));
                            }
                        }
                        Err(JobError::Safety(reason)) => {
                            log::warn!(
                                "fastcopy: safety abort on '{}' -> '{}': {reason}",
                                j.src.display(),
                                j.dst.display()
                            );
                            safety_errors.lock().unwrap().push((j.src.clone(), j.dst.clone(), reason));
                        }
                        Err(JobError::StreamPreservation { stream, reason }) => {
                            log::warn!(
                                "fastcopy: named-stream abort on '{}' -> '{}' (:{stream}:$DATA): {reason}",
                                j.src.display(),
                                j.dst.display()
                            );
                            stream_errors.lock().unwrap().push(StreamPreservationIssue {
                                src: j.src.clone(),
                                dst: j.dst.clone(),
                                stream,
                                reason,
                            });
                        }
                        Err(JobError::Journal(msg)) => {
                            log::warn!(
                                "fastcopy: durable journal abort on '{}' -> '{}': {msg}",
                                j.src.display(),
                                j.dst.display()
                            );
                            journal_failed_items
                                .lock()
                                .unwrap()
                                .push((j.src.clone(), j.dst.clone()));
                            journal_errors.lock().unwrap().push(msg);
                        }
                        #[cfg(test)]
                        Err(JobError::SimulatedInterruption(msg)) => {
                            safety_errors
                                .lock()
                                .unwrap()
                                .push((j.src.clone(), j.dst.clone(), msg));
                            run.cancel.store(1, Ordering::Relaxed);
                            return;
                        }
                        Err(JobError::Io(e)) => {
                            if !run.cancelled() {
                                log::info!("fastcopy: {} → shell ({e})", j.src.display());
                                failed.lock().unwrap().push(i);
                            }
                        }
                    }
                }
            });
        }
    });
    run.report(None);
    if let Some((jr, _)) = &journal {
        #[cfg(test)]
        let inject_sync = run.journal_tag_fails_in_test("SYNC");
        #[cfg(not(test))]
        let inject_sync = false;
        let sync_res = if inject_sync {
            Err(std::io::Error::other("injected journal final sync failure"))
        } else {
            jr.sync_checked()
        };
        if let Err(je) = sync_res {
            journal_errors.lock().unwrap().push(format!(
                "failed syncing transfer journal '{}': {je}",
                jr.path.display()
            ));
        }
    }
    let cancelled = run.cancelled();
    drop(run);

    // folder attributes (hidden, read-only, …) strictly on newly created, identity-verified plain directories
    for (src, dst) in &p.new_dirs {
        if let Some(&expected_dst_id) = created_new_dirs.get(dst) {
            set_verified_dir_attributes(src, dst, expected_dst_id);
        }
    }
    let failed: Vec<(PathBuf, PathBuf)> = failed
        .into_inner()
        .unwrap()
        .into_iter()
        .filter_map(|i| {
            jobs[i]
                .dst
                .parent()
                .map(|d| (jobs[i].src.clone(), d.to_path_buf()))
        })
        .collect();
    let safety_errors = safety_errors.into_inner().unwrap();
    let stream_errors = stream_errors.into_inner().unwrap();
    let mut journal_errors = journal_errors.into_inner().unwrap();
    journal_errors.extend(std::mem::take(&mut p.journal_errors));
    let journal_failed_items = journal_failed_items.into_inner().unwrap();
    let done_records = done.into_inner().unwrap();
    let done_indices: Vec<usize> = done_records.iter().map(|(i, _)| *i).collect();
    let done_pairs: HashSet<(&Path, &Path)> = done_indices
        .iter()
        .map(|&i| (jobs[i].src.as_path(), jobs[i].dst.as_path()))
        .collect();
    let job_pairs: HashSet<(&Path, &Path)> = jobs
        .iter()
        .map(|j| (j.src.as_path(), j.dst.as_path()))
        .collect();
    let undo: Vec<(PathBuf, PathBuf)> = p
        .undo
        .into_iter()
        .filter(|(s, d)| {
            let overlaps_error = p
                .plan_errors
                .iter()
                .any(|(ep, _)| inside(ep, s) || inside(s, ep))
                || dir_errors.iter().any(|(es, ed, _)| {
                    (!es.as_os_str().is_empty() && (inside(es, s) || inside(s, es)))
                        || inside(ed, d)
                        || inside(d, ed)
                })
                || safety_errors.iter().any(|(ss, sd, _)| {
                    inside(ss, s) || inside(s, ss) || inside(sd, d) || inside(d, sd)
                })
                || stream_errors.iter().any(|se| {
                    inside(&se.src, s)
                        || inside(s, &se.src)
                        || inside(&se.dst, d)
                        || inside(d, &se.dst)
                })
                || journal_failed_items.iter().any(|(js, jd)| {
                    inside(js, s) || inside(s, js) || inside(jd, d) || inside(d, jd)
                })
                || !journal_errors.is_empty();
            if overlaps_error {
                return false;
            }
            if job_pairs.contains(&(s.as_path(), d.as_path())) {
                done_pairs.contains(&(s.as_path(), d.as_path()))
            } else {
                verified_dst_dirs.contains_key(d)
                    && (!cancelled || done_indices.iter().any(|&i| jobs[i].dst.starts_with(d)))
            }
        })
        .collect();
    let mut copied = if journal_errors.is_empty() {
        already
    } else {
        Vec::new()
    };
    if journal_errors.is_empty() {
        copied.extend(done_records.into_iter().filter_map(|(_, rec)| rec));
    }
    Outcome {
        undo,
        failed,
        whole: p.whole,
        safety_errors,
        stream_errors,
        journal_errors,
        copied,
        src_dirs: p.src_dirs,
        src_dir_ids: p.src_dir_ids,
        src_to_dst_dirs: p.src_to_dst_dirs,
        verified_dst_dirs,
        plan_errors: p.plan_errors,
        dir_errors,
        cancelled,
    }
}

/// Tells the shell once about each folder a transfer changed: the sources' folders, then the destination. Once per folder, not per
/// item: every call costs the shell a look at the folder, about 9 ms in one of 50,000 files, which made the notes of a 2,000-file move
/// take 18 s.
fn notify_folders<'a>(parents: impl Iterator<Item = &'a Path>, dest_dir: &Path) {
    let mut seen: HashSet<&Path> = HashSet::new();
    for p in parents {
        if p != dest_dir && seen.insert(p) {
            crate::shell::notify_updated(p);
        }
    }
    crate::shell::notify_updated(dest_dir);
}

/// Copies `sources` into `dest_dir` in parallel (conflicts as `tracker.ask` says; without it
/// both are kept). Returns the undo pairs and the leftovers for the shell.
pub fn copy(sources: &[PathBuf], dest_dir: &Path, tracker: &Tracker, threads: usize) -> Outcome {
    let (mut out, jr) = execute(Transfer::Copy, sources, dest_dir, tracker, threads, false);
    if let Some(j) = jr {
        if out.safety_errors.is_empty()
            && out.stream_errors.is_empty()
            && out.journal_errors.is_empty()
            && out.plan_errors.is_empty()
            && out.dir_errors.is_empty()
        {
            j.close();
        } else if let Err(je) = j.sync_checked() {
            out.journal_errors.push(format!(
                "failed syncing retained copy journal '{}': {je}",
                j.path.display()
            ));
        }
    }
    out
}

/// Copy or move with our engine where it can, the shell engine for the rest. Returns like
/// `fileops::transfer_tracked`; undo pairs land in `tracker.results`. A verification failure
/// is an `Err` (the copies stay).
pub fn transfer(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: Arc<Tracker>,
) -> anyhow::Result<bool> {
    transfer_with_volume_check(kind, sources, dest_dir, tracker, same_volume)
}

/// Default volume-equality check exposed for product worker parametrization (`B02-11`).
pub fn same_volume_paths(a: &Path, b: &Path) -> bool {
    same_volume(a, b)
}

/// Parameterized variant of [`transfer`] accepting an injected volume classifier so simulated
/// multi-volume operations can exercise the exact product worker path (`B02-11`).
pub fn transfer_with_volume_classifier(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: Arc<Tracker>,
    is_same_vol: impl Fn(&Path, &Path) -> bool,
) -> anyhow::Result<bool> {
    transfer_with_volume_check(kind, sources, dest_dir, tracker, is_same_vol)
}

/// Core implementation of [`transfer`] parameterized by `is_same_vol`, enabling deterministic
/// multi-volume testing when only one physical volume is available in the isolated test workspace.
fn transfer_with_volume_check(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: Arc<Tracker>,
    is_same_vol: impl Fn(&Path, &Path) -> bool,
) -> anyhow::Result<bool> {
    transfer_with_volume_check_inner(
        kind,
        sources,
        dest_dir,
        tracker,
        is_same_vol,
        #[cfg(test)]
        crate::fastdelete::CleanupTestHooks::default(),
        #[cfg(test)]
        None,
    )
}

#[cfg(test)]
fn transfer_with_dir_commit_hook(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: Arc<Tracker>,
    is_same_vol: impl Fn(&Path, &Path) -> bool,
    on_dir_commit: Option<&(dyn Fn(&Path, &Path) + Send + Sync)>,
) -> anyhow::Result<bool> {
    transfer_with_volume_check_inner(
        kind,
        sources,
        dest_dir,
        tracker,
        is_same_vol,
        crate::fastdelete::CleanupTestHooks {
            on_dir_commit_before_delete: on_dir_commit,
            ..Default::default()
        },
        None,
    )
}

#[cfg(test)]
fn transfer_with_cleanup_hooks(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: Arc<Tracker>,
    is_same_vol: impl Fn(&Path, &Path) -> bool,
    cleanup_hooks: crate::fastdelete::CleanupTestHooks<'_>,
) -> anyhow::Result<bool> {
    transfer_with_volume_check_inner(
        kind,
        sources,
        dest_dir,
        tracker,
        is_same_vol,
        cleanup_hooks,
        None,
    )
}

#[cfg(test)]
fn transfer_with_stage_hooks(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: Arc<Tracker>,
    is_same_vol: impl Fn(&Path, &Path) -> bool,
    stage_hooks: Option<&StageTestHooks<'_>>,
) -> anyhow::Result<bool> {
    transfer_with_volume_check_inner(
        kind,
        sources,
        dest_dir,
        tracker,
        is_same_vol,
        crate::fastdelete::CleanupTestHooks::default(),
        stage_hooks,
    )
}

fn transfer_with_volume_check_inner(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: Arc<Tracker>,
    is_same_vol: impl Fn(&Path, &Path) -> bool,
    #[cfg(test)] cleanup_hooks: crate::fastdelete::CleanupTestHooks<'_>,
    #[cfg(test)] stage_hooks: Option<&StageTestHooks<'_>>,
) -> anyhow::Result<bool> {
    crate::fileops::refuse_into_own_folder(sources, dest_dir)?;
    // A destination that is gone is made again: Undo of a move that merged folders moves files back into the source folder the
    // merge removed once it was empty (issue 1632: "Undo fails after a folder-merge Move"). Nothing else asks for a folder that
    // does not exist; one the user cannot write to still fails below, as before.
    if !dest_dir.exists() && local_fs(dest_dir) {
        let _ = std::fs::create_dir_all(dest_dir);
    }
    // pasting where the items already are ("x - Copy"), and anything not on a plain file
    // system path: the shell's way
    let same_dir = !sources.is_empty() && sources.iter().all(|s| s.parent() == Some(dest_dir));
    if same_dir || !local_fs(dest_dir) || !sources.iter().all(|s| local_fs(s)) {
        return crate::fileops::transfer_tracked(kind, sources, dest_dir, tracker);
    }
    let (here, there): (Vec<PathBuf>, Vec<PathBuf>) = sources
        .iter()
        .cloned()
        .partition(|s| kind == Transfer::Move && is_same_vol(s, dest_dir));
    let mut reserved: HashSet<String> = HashSet::new();
    let mut ok = true;
    if !here.is_empty() {
        // one thread: renames into one folder from several threads at once wait on each other in NTFS (2,000 files from a folder
        // of 50,000 into its subfolder: 42.7 s on 4 threads, 0.59 s on 1, where a plain loop of renames takes 0.61 s)
        let (out, jr) = execute_with_reserved_inner(
            Transfer::Move,
            &here,
            dest_dir,
            &tracker,
            1,
            true,
            &mut reserved,
            #[cfg(test)]
            stage_hooks,
        );
        let was_cancelled = out.cancelled || tracker.cancel.load(Ordering::Relaxed);
        let had_structural_or_safety = !out.safety_errors.is_empty()
            || !out.stream_errors.is_empty()
            || !out.journal_errors.is_empty()
            || !out.plan_errors.is_empty()
            || !out.dir_errors.is_empty();
        let mut r = finish_with_reserved_inner(
            Transfer::Move,
            &here,
            dest_dir,
            &tracker,
            out,
            &mut reserved,
            #[cfg(test)]
            cleanup_hooks,
        );
        if let Some(j) = jr {
            let jr_path = j.path.clone();
            match &r {
                Ok(true) if !had_structural_or_safety => j.close(),
                Ok(false) if was_cancelled && !had_structural_or_safety => j.close(),
                _ => {
                    if let Err(je) = j.sync_checked() {
                        if r.is_ok() {
                            r = Err(JournalPersistenceError {
                                journal_errors: vec![format!(
                                    "failed syncing retained journal '{}': {je}",
                                    jr_path.display()
                                )],
                                journal_path: Some(jr_path.clone()),
                            }
                            .into());
                        }
                    }
                    attach_retained_journal_path(&mut r, jr_path);
                }
            }
        }
        ok &= r?;
    }
    if ok && !there.is_empty() && !tracker.cancel.load(Ordering::Relaxed) {
        let threads = threads_for(&there, dest_dir);
        let (out, jr) = execute_with_reserved_inner(
            kind,
            &there,
            dest_dir,
            &tracker,
            threads,
            false,
            &mut reserved,
            #[cfg(test)]
            stage_hooks,
        );
        let was_cancelled = out.cancelled || tracker.cancel.load(Ordering::Relaxed);
        let had_structural_or_safety = !out.safety_errors.is_empty()
            || !out.stream_errors.is_empty()
            || !out.journal_errors.is_empty()
            || !out.plan_errors.is_empty()
            || !out.dir_errors.is_empty();
        let mut r = finish_with_reserved_inner(
            kind,
            &there,
            dest_dir,
            &tracker,
            out,
            &mut reserved,
            #[cfg(test)]
            cleanup_hooks,
        );
        if let Some(j) = jr {
            let jr_path = j.path.clone();
            match &r {
                Ok(true) if !had_structural_or_safety => j.close(),
                Ok(false) if was_cancelled && !had_structural_or_safety => j.close(),
                _ => {
                    if let Err(je) = j.sync_checked() {
                        if r.is_ok() {
                            r = Err(JournalPersistenceError {
                                journal_errors: vec![format!(
                                    "failed syncing retained journal '{}': {je}",
                                    jr_path.display()
                                )],
                                journal_path: Some(jr_path.clone()),
                            }
                            .into());
                        }
                    }
                    attach_retained_journal_path(&mut r, jr_path);
                }
            }
        }
        ok &= r?;
    }
    notify_folders(sources.iter().filter_map(|s| s.parent()), dest_dir);
    Ok(ok && !tracker.cancel.load(Ordering::Relaxed))
}

/// Reason an undone item could not be renamed back onto its exact `original_src` basename (`B02-11`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub enum UndoIssueKind {
    OriginalNameOccupied,
    RenameFailed { error: String },
    TargetProbeFailed { error: String },
}

/// One item that moved back into `original_src.parent()` under a fallback path (`actual_landed`)
/// because `original_src` was occupied or the final rename was denied (`B02-11`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct UndoRenameIssue {
    pub original_src: PathBuf,
    pub moved_dst: PathBuf,
    pub actual_landed: PathBuf,
    pub kind: UndoIssueKind,
}

/// One expected undo item that did not move back into `original_src.parent()` (e.g. mid-undo
/// cancellation or transfer failure) and still resides at `current_location` (`B02-11`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct UndoUnrestoredItem {
    pub original_src: PathBuf,
    pub current_location: PathBuf,
}

/// Typed error propagated to Status Center (`OpPhase::Failed`) whenever an undo move only
/// partially restores its expected items — surfacing actual landed fallback paths, surviving
/// unrestored locations, and a local JSON recovery manifest (`B02-11`).
#[derive(Clone, Debug)]
pub struct PartialUndoError {
    pub expected_total: usize,
    pub exact_restored: Vec<(PathBuf, PathBuf)>,
    pub rename_issues: Vec<UndoRenameIssue>,
    pub unrestored: Vec<UndoUnrestoredItem>,
    pub cancelled: bool,
    pub transfer_error: Option<String>,
    pub recovery_path: Option<PathBuf>,
}

impl std::fmt::Display for PartialUndoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.cancelled {
            write!(
                f,
                "Partial undo (cancelled after {}/{} item(s))",
                self.exact_restored.len() + self.rename_issues.len(),
                self.expected_total
            )?;
        } else {
            write!(f, "Partial undo")?;
        }
        let mut details: Vec<String> = Vec::new();
        for issue in &self.rename_issues {
            match &issue.kind {
                UndoIssueKind::OriginalNameOccupied => details.push(format!(
                    "'{}' occupied — restored copy landed at '{}'",
                    issue.original_src.display(),
                    issue.actual_landed.display()
                )),
                UndoIssueKind::RenameFailed { error } => details.push(format!(
                    "rename '{}' -> '{}' failed ({error}) — landed at '{}'",
                    issue.actual_landed.display(),
                    issue.original_src.display(),
                    issue.actual_landed.display()
                )),
                UndoIssueKind::TargetProbeFailed { error } => details.push(format!(
                    "target check '{}' failed ({error}) — landed at '{}'",
                    issue.original_src.display(),
                    issue.actual_landed.display()
                )),
            }
        }
        if !self.unrestored.is_empty() {
            let locs: Vec<String> = self
                .unrestored
                .iter()
                .take(3)
                .map(|u| u.current_location.display().to_string())
                .collect();
            details.push(format!(
                "{} item(s) still at '{}'",
                self.unrestored.len(),
                locs.join("', '")
            ));
        }
        if let Some(te) = &self.transfer_error {
            details.push(format!("transfer error: {te}"));
        }
        if !details.is_empty() {
            write!(f, ": {}", details.join("; "))?;
        }
        if let Some(rec) = &self.recovery_path {
            write!(f, " [recovery: {}]", rec.display())?;
        }
        Ok(())
    }
}

impl std::error::Error for PartialUndoError {}

fn write_undo_recovery_manifest(
    expected_total: usize,
    cancelled: bool,
    transfer_error: Option<&str>,
    exact_restored: &[(PathBuf, PathBuf)],
    rename_issues: &[UndoRenameIssue],
    unrestored: &[UndoUnrestoredItem],
) -> Option<PathBuf> {
    let dir = JOURNAL_DIR
        .get()
        .cloned()
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&dir);
    static UNDO_REC_N: AtomicUsize = AtomicUsize::new(0);
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let path = dir.join(format!(
        "rf-undo-recovery-{}-{stamp}-{}.json",
        std::process::id(),
        UNDO_REC_N.fetch_add(1, Ordering::Relaxed)
    ));
    let payload = serde_json::json!({
        "expected_total": expected_total,
        "cancelled": cancelled,
        "transfer_error": transfer_error,
        "exact_restored": exact_restored,
        "fallback_landed": rename_issues,
        "unrestored": unrestored,
    });
    match serde_json::to_vec_pretty(&payload)
        .ok()
        .and_then(|bytes| std::fs::write(&path, bytes).ok())
    {
        Some(()) => Some(path),
        None => None,
    }
}

#[cfg(test)]
thread_local! {
    static PRE_UNDO_RENAME_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&Path, &Path)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_pre_undo_rename_hook(actual_in_parent: &Path, orig_src: &Path) {
    PRE_UNDO_RENAME_HOOK.with(|slot| {
        if let Some(f) = slot.borrow_mut().as_mut() {
            f(actual_in_parent, orig_src);
        }
    });
}

/// Reverses recorded `(original_src, moved_dst)` pairs from a completed or partially completed
/// [`Transfer::Move`], restoring original basenames when conflict resolution (`KeepBoth` / `As`)
/// renamed the item at `moved_dst` (e.g. `rapor (2).txt` -> `rapor.txt`), NEVER clobbering any
/// occupant at `original_src`, and returning [`PartialUndoError`] if any item lands under a
/// fallback name, fails rename, or remains unrestored (`B02-11`).
pub fn undo_move(pairs: &[(PathBuf, PathBuf)], tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    undo_move_with_volume_check(pairs, tracker, same_volume)
}

fn undo_move_with_volume_check(
    pairs: &[(PathBuf, PathBuf)],
    tracker: Arc<Tracker>,
    is_same_vol: impl Fn(&Path, &Path) -> bool,
) -> anyhow::Result<bool> {
    let mut groups: std::collections::BTreeMap<PathBuf, Vec<(PathBuf, PathBuf)>> =
        Default::default();
    for (orig_src, moved_dst) in pairs {
        if let Some(parent) = orig_src.parent() {
            groups
                .entry(parent.to_path_buf())
                .or_default()
                .push((orig_src.clone(), moved_dst.clone()));
        }
    }
    let mut partial_errors: Vec<anyhow::Error> = Vec::new();
    let mut any_moved = false;
    for (dir, group) in groups {
        if tracker.cancel.load(Ordering::Relaxed) {
            if any_moved {
                let unrestored: Vec<UndoUnrestoredItem> = group
                    .iter()
                    .map(|(orig_src, moved_dst)| UndoUnrestoredItem {
                        original_src: orig_src.clone(),
                        current_location: moved_dst.clone(),
                    })
                    .collect();
                let recovery_path =
                    write_undo_recovery_manifest(group.len(), true, None, &[], &[], &unrestored);
                partial_errors.push(
                    PartialUndoError {
                        expected_total: group.len(),
                        exact_restored: Vec::new(),
                        rename_issues: Vec::new(),
                        unrestored,
                        cancelled: true,
                        transfer_error: None,
                        recovery_path,
                    }
                    .into(),
                );
            }
            break;
        }
        let items: Vec<PathBuf> = group.iter().map(|(_, dst)| dst.clone()).collect();
        let sub = non_clobbering_tracker(&tracker);
        let step_res =
            transfer_with_volume_check(Transfer::Move, &items, &dir, sub.clone(), &is_same_vol);
        let mut landed = sub.results.lock().unwrap().clone();
        if !landed.is_empty() {
            any_moved = true;
        }
        let finalize_res = finalize_undo_group(&group, &mut landed, &step_res);
        tracker.results.lock().unwrap().extend(landed);
        match (step_res, finalize_res) {
            (Ok(true), Ok(())) => {}
            (Ok(false), Ok(())) => break,
            (_, Err(e)) => {
                partial_errors.push(e);
                break;
            }
            (Err(e), Ok(())) => {
                partial_errors.push(e);
                break;
            }
        }
    }
    if let Some(first_err) = partial_errors.into_iter().next() {
        return Err(first_err);
    }
    Ok(!tracker.cancel.load(Ordering::Relaxed))
}

/// Finalizes one directory group of an undo move (`B02-11`):
/// - Updates `pairs` in place when a fallback-named item (`rapor (2).txt`) is atomically renamed
///   back to an unoccupied `orig_src` (`rapor.txt`) via non-replacing `MoveFileExW(..., 0)`.
/// - Never overwrites an occupant at `orig_src`; retains the actual landed fallback path in `pairs`.
/// - Writes an undo recovery JSON manifest and returns [`PartialUndoError`] whenever any item's
///   original name is occupied, its rename fails, or items remain unrestored after partial
///   cancellation or transfer error (preserving `Ok(())` on a clean 0-item pre-transfer cancel).
pub fn finalize_undo_group(
    expected: &[(PathBuf, PathBuf)],
    pairs: &mut Vec<(PathBuf, PathBuf)>,
    transfer_res: &anyhow::Result<bool>,
) -> anyhow::Result<()> {
    let mut exact_restored: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut rename_issues: Vec<UndoRenameIssue> = Vec::new();

    for (moved_dst, actual_in_parent) in pairs.iter_mut() {
        let Some((orig_src, _)) = expected.iter().find(|(_, d)| key(d) == key(moved_dst)) else {
            continue;
        };
        if key(actual_in_parent) == key(orig_src) {
            exact_restored.push((orig_src.clone(), actual_in_parent.clone()));
            continue;
        }
        match std::fs::symlink_metadata(orig_src) {
            Ok(_) => {
                rename_issues.push(UndoRenameIssue {
                    original_src: orig_src.clone(),
                    moved_dst: moved_dst.clone(),
                    actual_landed: actual_in_parent.clone(),
                    kind: UndoIssueKind::OriginalNameOccupied,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(test)]
                run_pre_undo_rename_hook(actual_in_parent, orig_src);
                match rename_non_replacing_by_handle(actual_in_parent, orig_src) {
                    Ok(()) => {
                        *actual_in_parent = orig_src.clone();
                        exact_restored.push((orig_src.clone(), orig_src.clone()));
                    }
                    Err(win_err) => {
                        let hr = win_err.code().0 as u32;
                        let kind = if hr == 0x8007_0050 || hr == 0x8007_00B7 {
                            UndoIssueKind::OriginalNameOccupied
                        } else {
                            log::warn!(
                                "fastcopy: undo rename {} -> {} failed: {win_err}",
                                actual_in_parent.display(),
                                orig_src.display()
                            );
                            UndoIssueKind::RenameFailed {
                                error: win_err.to_string(),
                            }
                        };
                        rename_issues.push(UndoRenameIssue {
                            original_src: orig_src.clone(),
                            moved_dst: moved_dst.clone(),
                            actual_landed: actual_in_parent.clone(),
                            kind,
                        });
                    }
                }
            }
            Err(e) => {
                log::warn!(
                    "fastcopy: undo target probe {} failed: {e}",
                    orig_src.display()
                );
                rename_issues.push(UndoRenameIssue {
                    original_src: orig_src.clone(),
                    moved_dst: moved_dst.clone(),
                    actual_landed: actual_in_parent.clone(),
                    kind: UndoIssueKind::TargetProbeFailed {
                        error: e.to_string(),
                    },
                });
            }
        }
    }

    let landed_moved_keys: HashSet<String> = pairs.iter().map(|(m, _)| key(m)).collect();
    let unrestored: Vec<UndoUnrestoredItem> = expected
        .iter()
        .filter(|(_, moved_dst)| !landed_moved_keys.contains(&key(moved_dst)))
        .map(|(orig_src, moved_dst)| UndoUnrestoredItem {
            original_src: orig_src.clone(),
            current_location: moved_dst.clone(),
        })
        .collect();

    let cancelled = matches!(transfer_res, Ok(false));
    let transfer_error = transfer_res.as_ref().err().map(|e| format!("{e:#}"));

    if matches!(transfer_res, Ok(true)) && rename_issues.is_empty() && unrestored.is_empty() {
        return Ok(());
    }
    if cancelled && pairs.is_empty() && rename_issues.is_empty() {
        return Ok(());
    }

    let recovery_path = write_undo_recovery_manifest(
        expected.len(),
        cancelled,
        transfer_error.as_deref(),
        &exact_restored,
        &rename_issues,
        &unrestored,
    );
    Err(PartialUndoError {
        expected_total: expected.len(),
        exact_restored,
        rename_issues,
        unrestored,
        cancelled,
        transfer_error,
        recovery_path,
    }
    .into())
}

/// Restores original filenames after a completed undo move into `orig_src.parent()`, updating
/// `landed` in place with final paths and returning [`PartialUndoError`] if any original name was
/// occupied, any rename failed, or any expected item failed to land (`B02-11`).
pub fn restore_undo_basenames(
    expected: &[(PathBuf, PathBuf)],
    landed: &mut Vec<(PathBuf, PathBuf)>,
) -> anyhow::Result<()> {
    finalize_undo_group(expected, landed, &Ok(true))
}

/// Transfers shell fallback items into `target_dir` while preventing any item from replacing a
/// destination path already claimed in `reserved` by an earlier input of this logical operation.
fn transfer_fallback_items(
    kind: Transfer,
    items: &[PathBuf],
    target_dir: &Path,
    tracker: Arc<Tracker>,
    reserved: &mut HashSet<String>,
    left: &mut usize,
) -> anyhow::Result<bool> {
    let mut clean_batch: Vec<PathBuf> = Vec::new();
    let mut collide_batch: Vec<PathBuf> = Vec::new();
    for item in items {
        let target_key = item.file_name().map(|n| key(&target_dir.join(n)));
        let collides = target_key.as_ref().is_some_and(|k| reserved.contains(k));
        if let Some(k) = target_key {
            reserved.insert(k);
        }
        if collides {
            collide_batch.push(item.clone());
        } else {
            clean_batch.push(item.clone());
        }
    }
    let mut ok = true;
    if !clean_batch.is_empty() {
        ok &= absorb_no_shell(
            crate::fileops::transfer_tracked_opts(
                kind,
                &clean_batch,
                target_dir,
                tracker.clone(),
                false,
            ),
            clean_batch.len(),
            left,
        )?;
    }
    // Colliding items run one by one with FOF_RENAMEONCOLLISION so neither an earlier engine
    // output nor an earlier colliding fallback sibling can ever be overwritten.
    for item in collide_batch {
        if tracker.cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        ok &= absorb_no_shell(
            crate::fileops::transfer_tracked_opts(
                kind,
                std::slice::from_ref(&item),
                target_dir,
                tracker.clone(),
                true,
            ),
            1,
            left,
        )?;
    }
    Ok(ok)
}

/// After our engine: the shell for the leftovers, verification, and for moves the removal of
/// what was moved.
fn finish(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: &Arc<Tracker>,
    out: Outcome,
) -> anyhow::Result<bool> {
    let mut reserved = HashSet::new();
    for (_, dst) in &out.undo {
        reserved.insert(key(dst));
    }
    finish_with_reserved(kind, sources, dest_dir, tracker, out, &mut reserved)
}

#[cfg(test)]
thread_local! {
    static POST_VERIFY_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_post_verify_hook() {
    let hook = POST_VERIFY_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(f) = hook {
        f();
    }
}

fn write_move_recovery_manifest(
    dest_dir: &Path,
    report: &crate::fastdelete::CleanupReport,
    unverified: &[PathBuf],
    plan_errors: &[(PathBuf, String)],
    dir_errors: &[(PathBuf, PathBuf, String)],
    safety_errors: &[(PathBuf, PathBuf, String)],
    stream_errors: &[StreamPreservationIssue],
    journal_errors: &[String],
) -> Option<PathBuf> {
    let dir = JOURNAL_DIR
        .get()
        .cloned()
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&dir);
    static REC_N: AtomicUsize = AtomicUsize::new(0);
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let path = dir.join(format!(
        "rf-move-recovery-{}-{stamp}-{}.json",
        std::process::id(),
        REC_N.fetch_add(1, Ordering::Relaxed)
    ));
    let payload = serde_json::json!({
        "dest_dir": dest_dir,
        "unverified_sources": unverified,
        "plan_errors": plan_errors,
        "dir_errors": dir_errors,
        "safety_errors": safety_errors,
        "stream_errors": stream_errors,
        "journal_errors": journal_errors,
        "cleanup": report,
    });
    match serde_json::to_vec_pretty(&payload)
        .ok()
        .and_then(|bytes| std::fs::write(&path, bytes).ok())
    {
        Some(()) => Some(path),
        None => None,
    }
}

fn source_root_for(target: &Path, sources: &[PathBuf]) -> PathBuf {
    sources
        .iter()
        .find(|s| inside(target, s))
        .cloned()
        .unwrap_or_else(|| {
            target
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| target.to_path_buf())
        })
}

fn finish_with_reserved(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: &Arc<Tracker>,
    out: Outcome,
    reserved: &mut HashSet<String>,
) -> anyhow::Result<bool> {
    finish_with_reserved_inner(
        kind,
        sources,
        dest_dir,
        tracker,
        out,
        reserved,
        #[cfg(test)]
        crate::fastdelete::CleanupTestHooks::default(),
    )
}

fn finish_with_reserved_inner(
    kind: Transfer,
    sources: &[PathBuf],
    dest_dir: &Path,
    tracker: &Arc<Tracker>,
    out: Outcome,
    reserved: &mut HashSet<String>,
    #[cfg(test)] cleanup_hooks: crate::fastdelete::CleanupTestHooks<'_>,
) -> anyhow::Result<bool> {
    for (_, dst) in &out.undo {
        reserved.insert(key(dst));
    }
    let has_hard_safety_or_journal = !out.safety_errors.is_empty()
        || !out.stream_errors.is_empty()
        || !out.journal_errors.is_empty();
    if (out.cancelled || tracker.cancel.load(Ordering::Relaxed)) && !has_hard_safety_or_journal {
        // Record only undo pairs that were already renamed/copied before cancellation for Copy,
        // or same-volume renames (`out.copied` items on a cancelled cross-volume Move keep their sources).
        let copied_srcs: HashSet<&Path> = out.copied.iter().map(|c| c.src.as_path()).collect();
        let completed_undo = out
            .undo
            .iter()
            .filter(|(s, _)| kind != Transfer::Move || !copied_srcs.contains(s.as_path()))
            .cloned();
        tracker.results.lock().unwrap().extend(completed_undo);
        return Ok(false);
    }
    // our byte counting is over: what follows (the shell's leftovers, the check, the removal of
    // a move's sources) reports other units on this tracker, and a byte count left standing at
    // its last value would read as a speed of 0 with no time left while the percentage moves
    tracker.bytes.set(0, 0);
    let mut ok = true;
    // Leftovers go to the shell's engine. With no shell it refuses them, and our engine has ALREADY copied the rest: the refusal is
    // counted and the verification and (for a move) the removal of the verified sources still happen, then the user is told how many
    // items are left (`PartlyDone`), instead of being told nothing changed while the copies sit at the destination.
    let mut left = 0usize;
    if !out.whole.is_empty() {
        ok &= transfer_fallback_items(
            kind,
            &out.whole,
            dest_dir,
            tracker.clone(),
            reserved,
            &mut left,
        )?;
    }
    // failed single files: one shell call per destination folder
    let mut by_dir: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    for (f, d) in &out.failed {
        match by_dir.iter_mut().find(|(x, _)| x == d) {
            Some((_, v)) => v.push(f.clone()),
            None => by_dir.push((d.clone(), vec![f.clone()])),
        }
    }
    for (d, fs) in by_dir {
        let t = leftover_tracker(tracker);
        ok &= transfer_fallback_items(kind, &fs, &d, t, reserved, &mut left)?;
    }
    // Destructive cross-volume `Transfer::Move` ALWAYS requires full content + handle-identity
    // verification (`Verify::Full`) before any source file may be deleted.
    let mode = match (tracker.verify_mode(), kind) {
        (_, Transfer::Move) => Verify::Full,
        (m, _) => m,
    };
    let (bad, verified_sources) = verify_copied_items(
        &out.copied,
        sources,
        dest_dir,
        mode,
        kind == Transfer::Move,
        tracker,
    );
    #[cfg(test)]
    run_post_verify_hook();
    if tracker.cancel.load(Ordering::Relaxed) {
        let copied_srcs: HashSet<&Path> = out.copied.iter().map(|c| c.src.as_path()).collect();
        let completed_undo = out
            .undo
            .iter()
            .filter(|(s, _)| kind != Transfer::Move || !copied_srcs.contains(s.as_path()))
            .cloned();
        tracker.results.lock().unwrap().extend(completed_undo);
        return Ok(false);
    }
    if kind == Transfer::Move {
        // Strictly remove ONLY directories recorded during planning (`out.src_dirs`) whose
        // subtrees suffered zero planning or destination-directory failures, never walking the
        // live source tree post-copy.
        let mut dirs: Vec<PathBuf> = out
            .src_dirs
            .iter()
            .filter(|dir| {
                let tainted_by_plan = out
                    .plan_errors
                    .iter()
                    .any(|(ep, _)| inside(ep, dir) || inside(dir, ep));
                let tainted_by_dir = out.dir_errors.iter().any(|(es, ed, _)| {
                    (!es.as_os_str().is_empty() && (inside(es, dir) || inside(dir, es)))
                        || out.src_to_dst_dirs.get(*dir).is_some_and(|mapped_dst| {
                            inside(ed, mapped_dst) || inside(mapped_dst, ed)
                        })
                });
                let tainted_by_safety = out.safety_errors.iter().any(|(ss, sd, _)| {
                    inside(ss, dir)
                        || inside(dir, ss)
                        || out.src_to_dst_dirs.get(*dir).is_some_and(|mapped_dst| {
                            inside(sd, mapped_dst) || inside(mapped_dst, sd)
                        })
                });
                let tainted_by_stream = out.stream_errors.iter().any(|se| {
                    inside(&se.src, dir)
                        || inside(dir, &se.src)
                        || out.src_to_dst_dirs.get(*dir).is_some_and(|mapped_dst| {
                            inside(&se.dst, mapped_dst) || inside(mapped_dst, &se.dst)
                        })
                });
                !tainted_by_plan
                    && !tainted_by_dir
                    && !tainted_by_safety
                    && !tainted_by_stream
                    && out.journal_errors.is_empty()
            })
            .cloned()
            .collect();
        dirs.sort_by_key(|d| d.components().count());
        dirs.dedup();
        let verified_dirs: Vec<crate::fastdelete::VerifiedDir> = dirs
            .into_iter()
            .map(|dir| {
                let src_root = source_root_for(&dir, sources);
                let expected_id = out.src_dir_ids.get(&dir).copied();
                let dst_dir = out.src_to_dst_dirs.get(&dir).cloned();
                let expected_dst_id = dst_dir
                    .as_ref()
                    .and_then(|d| out.verified_dst_dirs.get(d).copied());
                crate::fastdelete::VerifiedDir {
                    dir,
                    src_root,
                    dst_root: dest_dir.to_path_buf(),
                    expected_id,
                    dst_dir,
                    expected_dst_id,
                }
            })
            .collect();
        #[cfg(test)]
        let report = crate::fastdelete::remove_verified_items_with_hooks(
            &verified_sources,
            &verified_dirs,
            cleanup_hooks,
        );
        #[cfg(not(test))]
        let report = crate::fastdelete::remove_verified_items(&verified_sources, &verified_dirs);
        let removed_srcs = report.removed_source_set();
        let removed_dirs: HashSet<&Path> = report
            .dirs
            .iter()
            .filter_map(|(d, o)| {
                matches!(o, crate::fastdelete::DirCleanupOutcome::Removed).then_some(d.as_path())
            })
            .collect();
        let copied_srcs: HashSet<&Path> = out.copied.iter().map(|c| c.src.as_path()).collect();
        let planned_src_dirs: HashSet<&Path> = out.src_dirs.iter().map(PathBuf::as_path).collect();
        let completed_undo = out
            .undo
            .iter()
            .filter(|(s, _)| {
                if copied_srcs.contains(s.as_path()) {
                    removed_srcs.contains(s)
                } else if planned_src_dirs.contains(s.as_path()) || s.is_dir() {
                    let all_child_files_removed = !out
                        .copied
                        .iter()
                        .any(|c| inside(&c.src, s) && !removed_srcs.contains(&c.src));
                    let dir_cleaned = removed_dirs.contains(s.as_path());
                    all_child_files_removed && dir_cleaned
                } else {
                    true
                }
            })
            .cloned();
        tracker.results.lock().unwrap().extend(completed_undo);

        if report.has_failures()
            || !bad.is_empty()
            || !out.plan_errors.is_empty()
            || !out.dir_errors.is_empty()
            || !out.safety_errors.is_empty()
            || !out.stream_errors.is_empty()
            || !out.journal_errors.is_empty()
        {
            let recovery_path = write_move_recovery_manifest(
                dest_dir,
                &report,
                &bad,
                &out.plan_errors,
                &out.dir_errors,
                &out.safety_errors,
                &out.stream_errors,
                &out.journal_errors,
            );
            return Err(MoveCleanupError {
                report,
                unverified: bad,
                plan_errors: out.plan_errors,
                dir_errors: out.dir_errors,
                safety_errors: out.safety_errors,
                stream_errors: out.stream_errors,
                journal_errors: out.journal_errors,
                recovery_path,
                journal_path: None,
            }
            .into());
        }
    } else {
        tracker
            .results
            .lock()
            .unwrap()
            .extend(out.undo.iter().cloned());
        if !out.journal_errors.is_empty() {
            return Err(JournalPersistenceError {
                journal_errors: out.journal_errors,
                journal_path: None,
            }
            .into());
        }
        if !out.stream_errors.is_empty() {
            return Err(StreamPreservationError {
                stream_errors: out.stream_errors,
                journal_path: None,
            }
            .into());
        }
        if !out.safety_errors.is_empty() {
            return Err(TransferSafetyError {
                safety_errors: out.safety_errors,
                journal_path: None,
            }
            .into());
        }
        if !out.plan_errors.is_empty() || !out.dir_errors.is_empty() {
            anyhow::bail!(
                "Copy directory/enumeration error ({} planning error(s), {} directory error(s))",
                out.plan_errors.len(),
                out.dir_errors.len()
            );
        }
        if !bad.is_empty() {
            let names: Vec<String> = bad
                .iter()
                .take(5)
                .filter_map(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .collect();
            anyhow::bail!("{}: {} ({})", NOT_VERIFIED, bad.len(), names.join(", "));
        }
    }
    if left > 0 {
        let op = if kind == Transfer::Copy {
            crate::engine_guard::Op::Copy
        } else {
            crate::engine_guard::Op::Move
        };
        return Err(crate::engine_guard::PartlyDone {
            op,
            left: Some(left),
        }
        .into());
    }
    Ok(ok)
}

/// The tracker for the single files our engine could not write, handed to the shell's engine. Its results stay its own (the shell
/// reports them; those files' undo is covered by their folder), but its progress goes to the operation's card and the card's Pause and
/// Stop hold it. WHY (issue 1498): a file pasted into the root of C: is refused to our engine (administrators only) and copied by the
/// shell's engine after Windows' prompt; with a tracker of its own the card stood at 0 % until the end and Pause did nothing.
fn leftover_tracker(main: &Arc<Tracker>) -> Arc<Tracker> {
    let to = main.clone();
    let mut t = Tracker::new(
        Box::new(move |total, done, name| (to.on_progress)(total, done, name)),
        main.cancel.clone(),
    );
    t.paused = main.paused.clone();
    Arc::new(t)
}

/// Child [`Tracker`] for undo moves (`B02-11`): forwards progress, bytes, pause, cancel, speed
/// limit, verify mode, `in_use`, and `retitle` to `main`, while answering every conflict with
/// [`Resolve::KeepBoth`] so an occupant at `orig_src` can never be overwritten.
pub fn non_clobbering_tracker(main: &Arc<Tracker>) -> Arc<Tracker> {
    let to_prog = main.clone();
    let mut t = Tracker::new(
        Box::new(move |total, done, name| (to_prog.on_progress)(total, done, name)),
        main.cancel.clone(),
    );
    t.bytes = main.bytes.clone();
    t.paused = main.paused.clone();
    t.limit
        .store(main.limit.load(Ordering::Relaxed), Ordering::Relaxed);
    t.set_verify(main.verify_mode());
    t.ask = Some(Box::new(|conflicts| {
        Some(vec![Resolve::KeepBoth; conflicts.len()])
    }));
    if main.in_use.is_some() {
        let to_in_use = main.clone();
        t.in_use = Some(Box::new(move |items, held| {
            to_in_use.in_use.as_ref().is_some_and(|f| f(items, held))
        }));
    }
    if main.retitle.is_some() {
        let to_title = main.clone();
        t.retitle = Some(Box::new(move |title| {
            if let Some(f) = &to_title.retitle {
                f(title);
            }
        }));
    }
    if main.no_room.is_some() {
        let to_room = main.clone();
        t.no_room = Some(Box::new(move |dir, need, free| {
            to_room
                .no_room
                .as_ref()
                .map_or(NoRoom::Cancel, |f| f(dir, need, free))
        }));
    }
    Arc::new(t)
}

/// The answer of a leftover hand-over to the shell's engine, with "no shell is running" turned into a count of items left (`false`: not
/// everything is done) and every other error passed on as it was.
fn absorb_no_shell(
    r: anyhow::Result<bool>,
    items: usize,
    left: &mut usize,
) -> anyhow::Result<bool> {
    match r {
        Err(e)
            if e.downcast_ref::<crate::engine_guard::NoShellEngine>()
                .is_some() =>
        {
            *left += items;
            Ok(false)
        }
        other => other,
    }
}

// ---------------------------------------------------------------- crash-safe job journal
//
// One file per running plan in the journal folder, records (see `journal`):
//   B kind(c|m) rename(0|1) verify(0|1|2) dest sources…   the job
//   D dir · N src dst · S src_dir · SI … · M … · W whole  the plan's folders and shell items
//   J op(c|r) replace(0|1) size src dst src_id target_id  one per job, in run order
//   P                                                     the plan is complete (synced)
//   T index part_path vol:hi:lo                           owned staging partial (synced)
//   TR index old_part new_part vol:hi:lo                  partial relocation intent (synced BEFORE rename)
//   RA index dst aside_path target_id attrs commit_id     replace move-aside intent (synced BEFORE rename)
//   RC index                                              replace move-aside resolved (synced)
//   F index dst_id                                        job `index` finished (batched)
// A journal without P never started copying. Closing a journal deletes it, so what's left in the
// folder is exactly the jobs that were cut off.

static JOURNAL_DIR: OnceLock<PathBuf> = OnceLock::new();
static LEGACY_JOURNAL_DIRS: OnceLock<Vec<PathBuf>> = OnceLock::new();
/// Finished-file records are flushed to disk at most this often (a lost one only means that
/// file is checked again on resume).
const JOURNAL_SYNC: Duration = Duration::from_millis(250);

/// Where journals live; set once at startup. Without it nothing is journaled.
pub fn set_journal_dir(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let _ = JOURNAL_DIR.set(dir);
}

/// Sets the durable local `Recovery\` directory and optional backward-compatible legacy CE journal dirs.
pub fn set_recovery_dirs(primary: PathBuf, legacy: Vec<PathBuf>) {
    let _ = std::fs::create_dir_all(&primary);
    let _ = JOURNAL_DIR.set(primary);
    let _ = LEGACY_JOURNAL_DIRS.set(legacy);
}

/// Returns the active durable recovery directory, if configured.
pub fn journal_dir() -> Option<PathBuf> {
    JOURNAL_DIR.get().cloned()
}

/// Counts unresolved recovery journal files (`.jrn` and `.rnj`) in `dir`, **failing closed** on any
/// directory metadata, reparse-point, or `read_dir` / entry enumeration error (Codex A19).
pub fn unresolved_recovery_count_strict(dir: &Path) -> Result<usize, String> {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("cannot stat recovery dir '{}': {e}", dir.display())),
    };
    if is_reparse(&meta) {
        return Err(format!(
            "recovery dir '{}' is a reparse point / symlink",
            dir.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!(
            "recovery path '{}' is not a directory",
            dir.display()
        ));
    }
    let rd = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read recovery dir '{}': {e}", dir.display()))?;
    let mut count = 0usize;
    for entry in rd {
        let e = entry
            .map_err(|e| format!("failed enumerating recovery dir '{}': {e}", dir.display()))?;
        let p = e.path();
        if matches!(
            p.extension().and_then(|x| x.to_str()),
            Some("jrn") | Some("rnj") | Some("rec")
        ) {
            count += 1;
        }
    }
    Ok(count)
}

/// Counts unresolved recovery journal files (`.jrn` and `.rnj`) in `dir` (best-effort UI wrapper).
pub fn unresolved_recovery_count(dir: &Path) -> usize {
    unresolved_recovery_count_strict(dir).unwrap_or(1)
}

/// Fail-closed count of unresolved recovery records across primary `Recovery\` and legacy CE dirs.
/// Returns `Err` on any metadata, reparse-point, or enumeration error so uninstallers never wipe
/// `Recovery\` when inspection failed (Codex A19).
pub fn total_unresolved_recovery_count_strict() -> Result<usize, String> {
    let mut seen = HashSet::new();
    let mut count = 0usize;
    let mut check_dir = |dir: &Path| -> Result<(), String> {
        let meta = match std::fs::symlink_metadata(dir) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("cannot stat recovery dir '{}': {e}", dir.display())),
        };
        if is_reparse(&meta) {
            return Err(format!(
                "recovery dir '{}' is a reparse point / symlink",
                dir.display()
            ));
        }
        if !meta.is_dir() {
            return Err(format!(
                "recovery path '{}' is not a directory",
                dir.display()
            ));
        }
        let rd = std::fs::read_dir(dir)
            .map_err(|e| format!("cannot read recovery dir '{}': {e}", dir.display()))?;
        for entry in rd {
            let e = entry
                .map_err(|e| format!("failed enumerating recovery dir '{}': {e}", dir.display()))?;
            let p = e.path();
            if matches!(
                p.extension().and_then(|x| x.to_str()),
                Some("jrn") | Some("rnj")
            ) {
                let key = p.canonicalize().unwrap_or(p);
                if seen.insert(key) {
                    count += 1;
                }
            }
        }
        Ok(())
    };
    if let Some(dir) = JOURNAL_DIR.get() {
        check_dir(dir)?;
    }
    if let Some(legacy) = LEGACY_JOURNAL_DIRS.get() {
        for dir in legacy {
            check_dir(dir)?;
        }
    }
    Ok(count)
}

/// Returns total unresolved recovery records across primary `Recovery\` and legacy CE dirs.
/// Fails closed (returns >= 1) on inspection errors.
pub fn total_unresolved_recovery_count() -> usize {
    total_unresolved_recovery_count_strict().unwrap_or(1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeIdentity {
    File(crate::fastdelete::FileIdentity),
    Dir((u32, u32, u32)),
}

impl NodeIdentity {
    fn as_file(self) -> Option<crate::fastdelete::FileIdentity> {
        match self {
            NodeIdentity::File(f) => Some(f),
            NodeIdentity::Dir(_) => None,
        }
    }

    fn same_inode(self, other: Self) -> bool {
        match (self, other) {
            (NodeIdentity::File(a), NodeIdentity::File(b)) => {
                (a.volume_serial, a.file_index_high, a.file_index_low)
                    == (b.volume_serial, b.file_index_high, b.file_index_low)
            }
            (NodeIdentity::Dir(a), NodeIdentity::Dir(b)) => a == b,
            _ => false,
        }
    }
}

fn capture_node_identity(p: &Path) -> Option<NodeIdentity> {
    let m = std::fs::symlink_metadata(p).ok()?;
    if is_reparse(&m) {
        return None;
    }
    if m.is_dir() {
        crate::fastdelete::dir_identity(p)
            .ok()
            .map(NodeIdentity::Dir)
    } else {
        crate::fastdelete::file_identity(p)
            .ok()
            .map(NodeIdentity::File)
    }
}

fn encode_opt_node_id(id: Option<NodeIdentity>) -> String {
    match id {
        Some(NodeIdentity::File(x)) => {
            format!(
                "{}:{}:{}:{}:{}",
                x.volume_serial, x.file_index_high, x.file_index_low, x.size, x.write_time
            )
        }
        Some(NodeIdentity::Dir((vol, hi, lo))) => format!("d:{vol}:{hi}:{lo}"),
        None => "-".to_string(),
    }
}

fn decode_opt_node_id(s: &str) -> Option<NodeIdentity> {
    if s == "-" || s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("d:") {
        let mut it = rest.split(':');
        return Some(NodeIdentity::Dir((
            it.next()?.parse().ok()?,
            it.next()?.parse().ok()?,
            it.next()?.parse().ok()?,
        )));
    }
    decode_opt_id(s).map(NodeIdentity::File)
}

fn encode_opt_id(id: Option<crate::fastdelete::FileIdentity>) -> String {
    match id {
        Some(x) => format!(
            "{}:{}:{}:{}:{}",
            x.volume_serial, x.file_index_high, x.file_index_low, x.size, x.write_time
        ),
        None => "-".to_string(),
    }
}

fn decode_opt_id(s: &str) -> Option<crate::fastdelete::FileIdentity> {
    if s == "-" || s.is_empty() {
        return None;
    }
    let mut it = s.split(':');
    Some(crate::fastdelete::FileIdentity {
        volume_serial: it.next()?.parse().ok()?,
        file_index_high: it.next()?.parse().ok()?,
        file_index_low: it.next()?.parse().ok()?,
        size: it.next()?.parse().ok()?,
        write_time: it.next()?.parse().ok()?,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeIssue {
    SourceAccessError {
        path: PathBuf,
        error: String,
    },
    DestinationAccessError {
        path: PathBuf,
        error: String,
    },
    SourceMissing {
        path: PathBuf,
    },
    SourceChanged {
        path: PathBuf,
    },
    DestinationConflict {
        src: PathBuf,
        dst: PathBuf,
    },
    ApprovedTargetChanged {
        src: PathBuf,
        dst: PathBuf,
    },
    FinishedDestinationModified {
        src: PathBuf,
        dst: PathBuf,
    },
    MissingVerificationIdentity {
        src: PathBuf,
        dst: PathBuf,
        reason: String,
    },
    StrandedReplacementTarget {
        src: PathBuf,
        dst: PathBuf,
        retained_aside_path: PathBuf,
        reason: String,
    },
}

#[derive(Clone, Debug)]
pub struct ResumeError {
    pub journal: PathBuf,
    pub issues: Vec<ResumeIssue>,
}

impl std::fmt::Display for ResumeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.issues.first() {
            Some(ResumeIssue::StrandedReplacementTarget {
                src,
                dst,
                retained_aside_path,
                reason,
            }) => write!(
                f,
                "Resume blocked on {} item(s) (StrandedReplacementTarget {{ src: {}, dst: {}, retained_aside_path: {}, reason: {} }}); journal retained at {}",
                self.issues.len(),
                src.display(),
                dst.display(),
                retained_aside_path.display(),
                reason,
                self.journal.display()
            ),
            other => write!(
                f,
                "Resume blocked on {} item(s) ({:?}); journal retained at {}",
                self.issues.len(),
                other,
                self.journal.display()
            ),
        }
    }
}

impl std::error::Error for ResumeError {}

enum ProbeState {
    Present(std::fs::Metadata, Option<NodeIdentity>),
    NotFound,
    AccessOrIoError(std::io::Error),
}

fn probe_path(p: &Path, need_read_data: bool) -> ProbeState {
    match std::fs::symlink_metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ProbeState::NotFound,
        Err(e) => ProbeState::AccessOrIoError(e),
        Ok(m) => {
            if is_reparse(&m) {
                return ProbeState::Present(m, None);
            }
            if m.is_dir() {
                return match crate::fastdelete::dir_identity(p) {
                    Ok(dir_id) => ProbeState::Present(m, Some(NodeIdentity::Dir(dir_id))),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => ProbeState::NotFound,
                    Err(e) => ProbeState::AccessOrIoError(e),
                };
            }
            if need_read_data {
                match std::fs::File::open(p) {
                    Ok(f) => match crate::fastdelete::file_identity_of_handle(&f) {
                        Ok(id) => ProbeState::Present(m, Some(NodeIdentity::File(id))),
                        Err(e) => ProbeState::AccessOrIoError(e),
                    },
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => ProbeState::NotFound,
                    Err(e) => ProbeState::AccessOrIoError(e),
                }
            } else {
                match crate::fastdelete::file_identity(p) {
                    Ok(id) => ProbeState::Present(m, Some(NodeIdentity::File(id))),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => ProbeState::NotFound,
                    Err(e) => ProbeState::AccessOrIoError(e),
                }
            }
        }
    }
}

struct Jr {
    w: Arc<Mutex<(crate::journal::Writer, Instant)>>,
    path: PathBuf,
    _sync_guard: crate::shutdown_guard::ActiveSyncGuard,
}

impl Jr {
    fn record_partial_checked(
        &self,
        index: usize,
        part_path: &Path,
        inode: (u32, u32, u32),
    ) -> std::io::Result<()> {
        let mut g = self.w.lock().unwrap();
        let inode_str = format!("{}:{}:{}", inode.0, inode.1, inode.2);
        g.0.record(&["T", &index.to_string(), &ps(part_path), &inode_str])?;
        g.0.sync()?;
        g.1 = Instant::now();
        Ok(())
    }

    fn record_partial_relocation_checked(
        &self,
        index: usize,
        old_part_path: &Path,
        new_part_path: &Path,
        inode: (u32, u32, u32),
    ) -> std::io::Result<()> {
        let mut g = self.w.lock().unwrap();
        let inode_str = format!("{}:{}:{}", inode.0, inode.1, inode.2);
        g.0.record(&[
            "TR",
            &index.to_string(),
            &ps(old_part_path),
            &ps(new_part_path),
            &inode_str,
        ])?;
        g.0.sync()?;
        g.1 = Instant::now();
        Ok(())
    }

    fn record_replace_aside_checked(
        &self,
        index: usize,
        dst_path: &Path,
        aside_path: &Path,
        approved_target_id: NodeIdentity,
        orig_attrs: u32,
        commit_id: NodeIdentity,
    ) -> std::io::Result<()> {
        // Pause before entering a critical replace-aside commit step while WM_QUERYENDSESSION flushes (Codex A17).
        crate::shutdown_guard::wait_if_flushing();
        let mut g = self.w.lock().unwrap();
        let approved_str = encode_opt_node_id(Some(approved_target_id));
        let commit_str = encode_opt_node_id(Some(commit_id));
        g.0.record(&[
            "RA",
            &index.to_string(),
            &ps(dst_path),
            &ps(aside_path),
            &approved_str,
            &orig_attrs.to_string(),
            &commit_str,
        ])?;
        g.0.sync()?;
        g.1 = Instant::now();
        Ok(())
    }

    fn record_replace_cleared_checked(&self, index: usize) -> std::io::Result<()> {
        let mut g = self.w.lock().unwrap();
        g.0.record(&["RC", &index.to_string()])?;
        g.0.sync()?;
        g.1 = Instant::now();
        Ok(())
    }

    fn done_with_id_checked(
        &self,
        index: usize,
        dst_id: Option<crate::fastdelete::FileIdentity>,
    ) -> std::io::Result<()> {
        let mut g = self.w.lock().unwrap();
        let encoded = encode_opt_id(dst_id);
        g.0.record(&["F", &index.to_string(), &encoded])?;
        if g.1.elapsed() >= JOURNAL_SYNC {
            g.0.sync()?;
            g.1 = Instant::now();
        }
        Ok(())
    }

    fn sync_checked(&self) -> std::io::Result<()> {
        self.w.lock().unwrap().0.sync()
    }

    #[cfg(test)]
    fn done(&self, index: usize) {
        self.done_with_id_checked(index, None)
            .expect("test journal done record failed");
    }

    #[cfg(test)]
    fn done_with_id(&self, index: usize, dst_id: Option<crate::fastdelete::FileIdentity>) {
        self.done_with_id_checked(index, dst_id)
            .expect("test journal done_with_id record failed");
    }

    #[cfg(test)]
    fn record_partial(&self, index: usize, part_path: &Path, inode: (u32, u32, u32)) {
        self.record_partial_checked(index, part_path, inode)
            .expect("test journal record_partial failed");
    }

    #[cfg(test)]
    fn sync(&self) {
        self.sync_checked().expect("test journal sync failed");
    }

    /// The job ended cleanly: nothing left to resume.
    fn close(self) {
        let Jr {
            w,
            path,
            _sync_guard,
        } = self;
        drop(_sync_guard);
        drop(w);
        let _ = std::fs::remove_file(&path);
    }
}

fn ps(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn journal_start_checked(
    kind: Transfer,
    rename: bool,
    verify: Verify,
    sources: &[PathBuf],
    dest: &Path,
    p: &Plan,
    #[cfg(test)] stage_hooks: Option<&StageTestHooks<'_>>,
) -> std::io::Result<Option<Jr>> {
    #[cfg(test)]
    if stage_hooks
        .and_then(|h| h.fail_journal_tag)
        .is_some_and(|pred| pred("START"))
    {
        return Err(std::io::Error::other(
            "injected journal 'START' initialization failure",
        ));
    }
    let Some(dir) = JOURNAL_DIR.get() else {
        return Ok(None);
    };
    std::fs::create_dir_all(dir)?;
    static N: AtomicUsize = AtomicUsize::new(0);
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let path = dir.join(format!(
        "{}-{stamp}-{}.jrn",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let mut w = crate::journal::Writer::create(&path)?;
    let b = |x: bool| if x { "1" } else { "0" };
    let written = (|| -> std::io::Result<()> {
        let mut head = vec![
            "B".to_string(),
            (if kind == Transfer::Move { "m" } else { "c" }).into(),
            b(rename).into(),
            (verify as u8).to_string(),
            ps(dest),
        ];
        head.extend(sources.iter().map(|x| ps(x)));
        w.record(&head.iter().map(String::as_str).collect::<Vec<_>>())?;
        for d in &p.dirs {
            w.record(&["D", &ps(d)])?;
        }
        for (a, c) in &p.new_dirs {
            w.record(&["N", &ps(a), &ps(c)])?;
        }
        for d in &p.src_dirs {
            w.record(&["S", &ps(d)])?;
            if let (Some(dst_d), Some(&(vol, hi, lo))) =
                (p.src_to_dst_dirs.get(d), p.src_dir_ids.get(d))
            {
                w.record(&["SI", &ps(d), &ps(dst_d), &format!("{vol}:{hi}:{lo}")])?;
            }
        }
        for (a, c) in &p.merged_dirs {
            w.record(&["M", &ps(a), &ps(c)])?;
        }
        for x in &p.whole {
            w.record(&["W", &ps(x)])?;
        }
        for (ep, em) in &p.plan_errors {
            w.record(&["E", &ps(ep), em])?;
        }
        for j in &p.jobs {
            let src_id = j.expected_src_id.or_else(|| capture_node_identity(&j.src));
            let target_id = if j.replace {
                j.approved_target_id
                    .or_else(|| capture_node_identity(&j.dst))
            } else {
                None
            };
            w.record(&[
                "J",
                if j.op == Op::Copy { "c" } else { "r" },
                b(j.replace),
                &j.size.to_string(),
                &ps(&j.src),
                &ps(&j.dst),
                &encode_opt_node_id(src_id),
                &encode_opt_node_id(target_id),
            ])?;
        }
        w.record(&["P"])?;
        w.sync()
    })();
    if let Err(e) = written {
        log::warn!("journal: {}: {e}", path.display());
        drop(w);
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    let shared_w = Arc::new(Mutex::new((w, Instant::now())));
    let weak_w = Arc::downgrade(&shared_w);
    let _sync_guard = crate::shutdown_guard::register_durable_sync_hook(move |budget| {
        let Some(arc) = weak_w.upgrade() else {
            return Ok(());
        };
        let deadline = Instant::now() + budget;
        loop {
            match arc.try_lock() {
                Ok(mut g) => {
                    return g
                        .0
                        .sync()
                        .map_err(|e| format!("fastcopy journal FlushFileBuffers failed: {e}"));
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(
                            "fastcopy journal writer lock busy past shutdown deadline".to_string()
                        );
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return Err(
                        "fastcopy journal writer mutex poisoned during shutdown".to_string()
                    );
                }
            }
        }
    });
    Ok(Some(Jr {
        w: shared_w,
        path,
        _sync_guard,
    }))
}

#[cfg(test)]
fn journal_start(
    kind: Transfer,
    rename: bool,
    verify: Verify,
    sources: &[PathBuf],
    dest: &Path,
    p: &Plan,
) -> Option<Jr> {
    journal_start_checked(kind, rename, verify, sources, dest, p, None)
        .expect("test journal_start_checked failed")
}

/// A job that was cut off (the app closed or crashed while it ran).
#[derive(Clone, Debug)]
pub struct Interrupted {
    pub journal: PathBuf,
    pub kind: Transfer,
    pub verify: Verify,
    pub sources: Vec<PathBuf>,
    pub dest: PathBuf,
    /// Jobs in the plan, and how many were recorded as finished.
    pub files: usize,
    pub done: usize,
    /// True when the journal could not be read cleanly, was truncated, or had a corrupt CRC tail.
    /// Such journals are preserved on disk and never auto-deleted during discovery (Codex A05).
    pub corrupt_or_incomplete: bool,
}

struct Loaded {
    info: Interrupted,
    rename: bool,
    records: Vec<Vec<String>>,
}

/// Validates complete structural, arity, ordering, `B`/`P` presence, job-index, and identity
/// consistency of a fastcopy `.jrn` record stream BEFORE any resume or discard action (A05).
fn validate_journal_structure(records: &[Vec<String>], path: &Path) -> Result<(), String> {
    validate_journal_structure_inner(records, path, true)
}

fn validate_journal_structure_inner(
    records: &[Vec<String>],
    path: &Path,
    require_plan_jobs: bool,
) -> Result<(), String> {
    if records.is_empty() {
        return Err(format!("journal '{}' is empty", path.display()));
    }
    let head = &records[0];
    if head.len() < 6
        || head[0] != "B"
        || !matches!(head[1].as_str(), "c" | "m")
        || !matches!(head[2].as_str(), "0" | "1")
        || !matches!(head[3].as_str(), "0" | "1" | "2")
        || head[4].is_empty()
    {
        return Err(format!(
            "journal '{}' has invalid B header record",
            path.display()
        ));
    }
    let parse_triple = |s: &str| -> bool {
        let mut it = s.split(':');
        matches!(
            (
                it.next().and_then(|x| x.parse::<u32>().ok()),
                it.next().and_then(|x| x.parse::<u32>().ok()),
                it.next().and_then(|x| x.parse::<u32>().ok()),
                it.next(),
            ),
            (Some(_), Some(_), Some(_), None)
        )
    };
    let mut plan_sealed = false;
    let mut job_count = 0usize;
    let mut job_replace_flags: Vec<bool> = Vec::new();
    let mut job_paths: Vec<(String, String)> = Vec::new();
    let mut open_ra: HashSet<usize> = HashSet::new();
    let is_owned_stage_path = |p: &str, src: &str, dst: &str| -> bool {
        !p.is_empty()
            && !p.eq_ignore_ascii_case(src)
            && !p.eq_ignore_ascii_case(dst)
            && (p.contains(".rfstage-") || p.ends_with(".rfpart"))
    };

    for (line_no, r) in records.iter().enumerate().skip(1) {
        let Some(tag) = r.first().map(String::as_str) else {
            return Err(format!(
                "journal '{}' record {line_no} is empty",
                path.display()
            ));
        };
        match tag {
            "B" => {
                return Err(format!(
                    "journal '{}' has duplicate B header at record {line_no}",
                    path.display()
                ));
            }
            "P" => {
                if r.len() != 1 || plan_sealed {
                    return Err(format!(
                        "journal '{}' has invalid or duplicate P record at {line_no}",
                        path.display()
                    ));
                }
                plan_sealed = true;
            }
            "D" | "S" | "W" => {
                if plan_sealed || r.len() != 2 || r[1].is_empty() {
                    return Err(format!(
                        "journal '{}' has invalid {tag} record at {line_no}",
                        path.display()
                    ));
                }
            }
            "N" | "M" => {
                if plan_sealed || r.len() != 3 || r[1].is_empty() || r[2].is_empty() {
                    return Err(format!(
                        "journal '{}' has invalid {tag} record at {line_no}",
                        path.display()
                    ));
                }
            }
            "SI" => {
                if plan_sealed
                    || r.len() != 4
                    || r[1].is_empty()
                    || r[2].is_empty()
                    || !parse_triple(&r[3])
                {
                    return Err(format!(
                        "journal '{}' has invalid SI record at {line_no}",
                        path.display()
                    ));
                }
            }
            "E" => {
                if plan_sealed || r.len() != 3 || r[1].is_empty() {
                    return Err(format!(
                        "journal '{}' has invalid E record at {line_no}",
                        path.display()
                    ));
                }
            }
            "J" => {
                let ok_arity = r.len() == 6 || r.len() == 8;
                let ok_fields = ok_arity
                    && matches!(r[1].as_str(), "c" | "r")
                    && matches!(r[2].as_str(), "0" | "1")
                    && r[3].parse::<u64>().is_ok()
                    && !r[4].is_empty()
                    && !r[5].is_empty();
                let ok_ids = r.len() == 6
                    || (decode_opt_node_id(&r[6]).is_some() || r[6] == "-")
                        && (decode_opt_node_id(&r[7]).is_some() || r[7] == "-");
                if plan_sealed || !ok_fields || !ok_ids {
                    return Err(format!(
                        "journal '{}' has invalid J record at {line_no}",
                        path.display()
                    ));
                }
                job_replace_flags.push(r[2] == "1");
                job_paths.push((r[4].clone(), r[5].clone()));
                job_count += 1;
            }
            "T" => {
                if !plan_sealed || r.len() != 4 {
                    return Err(format!(
                        "journal '{}' has invalid T record at {line_no}",
                        path.display()
                    ));
                }
                let Ok(ix) = r[1].parse::<usize>() else {
                    return Err(format!(
                        "journal '{}' has non-numeric T index at {line_no}",
                        path.display()
                    ));
                };
                if !parse_triple(&r[3])
                    || r[2].is_empty()
                    || !(r[2].contains(".rfstage-") || r[2].ends_with(".rfpart"))
                {
                    return Err(format!(
                        "journal '{}' has invalid T staging path at {line_no}",
                        path.display()
                    ));
                }
                if (require_plan_jobs || job_count > 0)
                    && (ix >= job_count
                        || !is_owned_stage_path(&r[2], &job_paths[ix].0, &job_paths[ix].1))
                {
                    return Err(format!(
                        "journal '{}' has out-of-range or unowned T staging path at {line_no}",
                        path.display()
                    ));
                }
            }
            "TR" => {
                if !plan_sealed || r.len() != 5 {
                    return Err(format!(
                        "journal '{}' has invalid TR record at {line_no}",
                        path.display()
                    ));
                }
                let Ok(ix) = r[1].parse::<usize>() else {
                    return Err(format!(
                        "journal '{}' has non-numeric TR index at {line_no}",
                        path.display()
                    ));
                };
                if !parse_triple(&r[4])
                    || r[2].is_empty()
                    || r[3].is_empty()
                    || !(r[2].contains(".rfstage-") || r[2].ends_with(".rfpart"))
                    || !(r[3].contains(".rfstage-") || r[3].ends_with(".rfpart"))
                {
                    return Err(format!(
                        "journal '{}' has invalid TR staging path at {line_no}",
                        path.display()
                    ));
                }
                if (require_plan_jobs || job_count > 0)
                    && (ix >= job_count
                        || !is_owned_stage_path(&r[2], &job_paths[ix].0, &job_paths[ix].1)
                        || !is_owned_stage_path(&r[3], &job_paths[ix].0, &job_paths[ix].1))
                {
                    return Err(format!(
                        "journal '{}' has out-of-range or unowned TR staging path at {line_no}",
                        path.display()
                    ));
                }
            }
            "RA" => {
                if !plan_sealed || r.len() != 7 {
                    return Err(format!(
                        "journal '{}' has invalid RA record at {line_no}",
                        path.display()
                    ));
                }
                let Ok(ix) = r[1].parse::<usize>() else {
                    return Err(format!(
                        "journal '{}' has non-numeric RA index at {line_no}",
                        path.display()
                    ));
                };
                let dst_parent = Path::new(&r[2]).parent();
                let aside_parent = Path::new(&r[3]).parent();
                let parent_ok = aside_parent == dst_parent
                    || (aside_parent.is_some_and(is_rfstage_dir)
                        && aside_parent.and_then(Path::parent) == dst_parent);
                let prev_id_ok = r[6] == "-" || decode_opt_node_id(&r[6]).is_some();
                let plan_ok = if require_plan_jobs || job_count > 0 {
                    ix < job_count
                        && job_replace_flags[ix]
                        && r[2].eq_ignore_ascii_case(&job_paths[ix].1)
                        && !r[3].eq_ignore_ascii_case(&job_paths[ix].0)
                } else {
                    true
                };
                if !plan_ok
                    || r[2].is_empty()
                    || r[3].is_empty()
                    || r[3].eq_ignore_ascii_case(&r[2])
                    || !parent_ok
                    || decode_opt_node_id(&r[4]).is_none()
                    || r[5].parse::<u32>().is_err()
                    || !prev_id_ok
                {
                    return Err(format!(
                        "journal '{}' has inconsistent RA record at {line_no}",
                        path.display()
                    ));
                }
                open_ra.insert(ix);
            }
            "RC" => {
                if !plan_sealed || r.len() != 2 {
                    return Err(format!(
                        "journal '{}' has invalid RC record at {line_no}",
                        path.display()
                    ));
                }
                let Ok(ix) = r[1].parse::<usize>() else {
                    return Err(format!(
                        "journal '{}' has non-numeric RC index at {line_no}",
                        path.display()
                    ));
                };
                if require_plan_jobs && (ix >= job_count || !open_ra.remove(&ix)) {
                    return Err(format!(
                        "journal '{}' has RC without matching RA at {line_no}",
                        path.display()
                    ));
                }
            }
            "F" => {
                if !plan_sealed || (r.len() != 2 && r.len() != 3) {
                    return Err(format!(
                        "journal '{}' has invalid F record at {line_no}",
                        path.display()
                    ));
                }
                let Ok(ix) = r[1].parse::<usize>() else {
                    return Err(format!(
                        "journal '{}' has non-numeric F index at {line_no}",
                        path.display()
                    ));
                };
                if require_plan_jobs && ix >= job_count {
                    return Err(format!(
                        "journal '{}' has out-of-range F index at {line_no}",
                        path.display()
                    ));
                }
            }
            other => {
                return Err(format!(
                    "journal '{}' has unknown record tag '{other}' at {line_no}",
                    path.display()
                ));
            }
        }
    }
    if !plan_sealed {
        return Err(format!(
            "journal '{}' missing plan seal (P) record",
            path.display()
        ));
    }
    Ok(())
}

fn load_checked(path: &Path) -> Result<Loaded, String> {
    let report = crate::journal::read_checked(path)
        .map_err(|e| format!("failed reading journal '{}': {e}", path.display()))?;
    let records = report.records;
    let struct_err = validate_journal_structure(&records, path).err();
    let head = records
        .first()
        .filter(|r| r.len() >= 5 && r[0] == "B")
        .ok_or_else(|| format!("journal '{}' missing valid header record", path.display()))?;
    let has_plan = records.iter().any(|r| r[0] == "P");
    let kind = if head[1] == "m" {
        Transfer::Move
    } else {
        Transfer::Copy
    };
    let verify = match head[3].as_str() {
        "1" => Verify::Quick,
        "2" => Verify::Full,
        _ => Verify::Off,
    };
    let files = records.iter().filter(|r| r[0] == "J").count();
    let done = records
        .iter()
        .filter(|r| r[0] == "F")
        .filter_map(|r| r.get(1)?.parse::<usize>().ok())
        .collect::<HashSet<_>>()
        .len();
    Ok(Loaded {
        rename: head[2] == "1",
        info: Interrupted {
            journal: path.to_path_buf(),
            kind,
            verify,
            sources: head[5..].iter().map(PathBuf::from).collect(),
            dest: PathBuf::from(&head[4]),
            files,
            done,
            corrupt_or_incomplete: report.has_corrupt_tail || !has_plan || struct_err.is_some(),
        },
        records,
    })
}

fn load(path: &Path) -> Option<Loaded> {
    let loaded = load_checked(path).ok()?;
    (!loaded.info.corrupt_or_incomplete).then_some(loaded)
}

/// Jobs left unfinished by an earlier run. **Non-destructive (Codex A05):** corrupt, truncated, or
/// unreadable `.jrn` files are NEVER deleted during discovery; they are preserved and surfaced with
/// `corrupt_or_incomplete = true`.
pub fn interrupted_in(dirs: &[PathBuf]) -> Vec<Interrupted> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for e in rd.flatten() {
            let path = e.path();
            if path.extension().and_then(|x| x.to_str()) != Some("jrn")
                || crate::journal::in_use(&path)
            {
                continue;
            }
            let key = path.canonicalize().unwrap_or_else(|_| path.clone());
            if !seen.insert(key) {
                continue;
            }
            match load_checked(&path) {
                Ok(l) => out.push(l.info),
                Err(_) => {
                    // Fail-closed: preserve corrupt/unreadable journal on disk so recovery state is never lost.
                    out.push(Interrupted {
                        journal: path,
                        kind: Transfer::Copy,
                        verify: Verify::Off,
                        sources: Vec::new(),
                        dest: PathBuf::new(),
                        files: 0,
                        done: 0,
                        corrupt_or_incomplete: true,
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| a.journal.cmp(&b.journal));
    out
}

/// Scans both the primary durable `Recovery\` dir and legacy CE journal dirs without deleting any file.
pub fn interrupted() -> Vec<Interrupted> {
    let mut dirs = Vec::new();
    if let Some(dir) = JOURNAL_DIR.get() {
        dirs.push(dir.clone());
    }
    if let Some(legacy) = LEGACY_JOURNAL_DIRS.get() {
        for d in legacy {
            if !dirs.contains(d) {
                dirs.push(d.clone());
            }
        }
    }
    if dirs.is_empty() {
        return Vec::new();
    }
    interrupted_in(&dirs)
}

/// Outcome of [`discard_safely`] when rolling back and cleaning up an interrupted journal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscardOutcome {
    pub already_gone: bool,
    pub rolled_back: usize,
    pub committed_via_rc: usize,
    pub cleaned_partials: usize,
    pub pruned_stage_dirs: usize,
    /// True when the journal had a truncated line or invalid CRC32 tail; `.jrn` is kept.
    pub has_corrupt_tail: bool,
    /// Uncommitted `"RA"` replace-aside files that vanished without `"RC"` or restored `dst`.
    pub missing_uncommitted_aside: Vec<PathBuf>,
    /// Pairs `(original_dst, preserved_copy)` where destination changed since interruption so both
    /// versions were kept untouched instead of overwriting.
    pub preserved_conflicts: Vec<(PathBuf, PathBuf)>,
    /// Any errors encountered; when non-empty the `.jrn` file is KEPT so recovery state is never lost.
    pub errors: Vec<String>,
    pub journal_removed: bool,
}

fn free_sibling_recovery_path(dst: &Path) -> PathBuf {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let stem = dst
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("recovered");
    let ext = dst.extension().and_then(|e| e.to_str());
    for n in 1..10_000u32 {
        let name = match ext {
            Some(e) if !e.is_empty() => format!("{stem}.rf-recovered-{n}.{e}"),
            _ => format!("{stem}.rf-recovered-{n}"),
        };
        let cand = parent.join(name);
        if std::fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }
    parent.join(format!("{stem}.rf-recovered-{}", std::process::id()))
}

fn is_rfstage_dir(p: &Path) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|s| s.starts_with(".rfstage-"))
}

/// Single-handle TOCTOU-free `.rfpart` verification & deletion (Codex A06).
/// Opens the parent folder first to reject reparse-point parents, opens `cand` ONCE with
/// `DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES` + `FILE_FLAG_OPEN_REPARSE_POINT`,
/// verifies `NodeIdentity` and non-reparse status on THAT handle, and marks delete via
/// `SetFileInformationByHandle` on THAT same handle.
fn cleanup_partial_single_handle(
    cand: &Path,
    expected_inode: (u32, u32, u32),
) -> Result<bool, String> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        GetFileInformationByHandle,
    };
    const DELETE_RAW: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_WRITE_ATTRIBUTES_RAW: u32 = 0x0100;
    const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    let Some(parent) = cand.parent() else {
        return Err(format!(
            "rfpart '{}' has no parent directory",
            cand.display()
        ));
    };
    let parent_handle = match std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES_RAW)
        .share_mode(1 | 2 | 4)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(parent)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(format!(
                "cannot open parent dir '{}' for rfpart '{}': {e}",
                parent.display(),
                cand.display()
            ));
        }
    };
    let mut pinfo = BY_HANDLE_FILE_INFORMATION::default();
    if let Err(e) =
        unsafe { GetFileInformationByHandle(HANDLE(parent_handle.as_raw_handle()), &mut pinfo) }
    {
        return Err(format!(
            "cannot verify parent dir '{}': {e}",
            parent.display()
        ));
    }
    if (pinfo.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
        || (pinfo.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    {
        return Err(format!(
            "parent dir '{}' is not a real non-reparse directory",
            parent.display()
        ));
    }

    let h = match std::fs::OpenOptions::new()
        .access_mode(DELETE_RAW | FILE_READ_ATTRIBUTES_RAW | FILE_WRITE_ATTRIBUTES_RAW)
        .share_mode(1)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(cand)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(format!(
                "cannot open rfpart '{}' for single-handle cleanup: {e}",
                cand.display()
            ));
        }
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if let Err(e) = unsafe { GetFileInformationByHandle(HANDLE(h.as_raw_handle()), &mut info) } {
        return Err(format!(
            "cannot query identity of rfpart '{}': {e}",
            cand.display()
        ));
    }
    if (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0)) != 0
    {
        return Err(format!(
            "rfpart '{}' is unexpectedly a directory or reparse point; preserved",
            cand.display()
        ));
    }
    let actual = (
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    );
    if actual != expected_inode {
        return Err(format!(
            "rfpart '{}' inode mismatch (expected {:?}, found {:?}); substituted file preserved",
            cand.display(),
            expected_inode,
            actual
        ));
    }
    dispose_handle_checked(&h, info.dwFileAttributes)
        .map_err(|e| format!("failed deleting verified rfpart '{}': {e}", cand.display()))?;
    drop(parent_handle);
    Ok(true)
}

/// Safely discard an interrupted job (fail-closed per Codex A05 & single-handle TOCTOU-free per A06):
/// - Idempotent: returns `already_gone = true` if the journal no longer exists.
/// - Detects corrupt/truncated CRC tails and records `has_corrupt_tail = true`.
/// - Distinguishes `CommittedViaRc`, `RestoredToTarget`, `ConflictNeedsUser`, and `MissingUncommittedAside`.
/// - When `dst` changed or is occupied, keeps the aside file intact in place (never renaming into a new
///   random sibling file) so repeated calls are byte-for-byte idempotent.
/// - Deletes owned `.rfpart` partials via single-handle inode verification and `SetFileInformationByHandle`.
/// - Deletes `.jrn` and prunes `.rfstage-*` ONLY when `errors.is_empty() && preserved_conflicts.is_empty()
///   && !has_corrupt_tail && missing_uncommitted_aside.is_empty()`.
pub fn discard_safely(journal: &Path) -> DiscardOutcome {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    const FILE_READ_DATA_RAW: u32 = 0x0001;
    const DELETE_RAW: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_WRITE_ATTRIBUTES_RAW: u32 = 0x0100;
    const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    let mut out = DiscardOutcome::default();
    if let Err(e) = std::fs::symlink_metadata(journal) {
        if e.kind() == std::io::ErrorKind::NotFound {
            out.already_gone = true;
        } else {
            out.errors
                .push(format!("cannot stat journal '{}': {e}", journal.display()));
        }
        return out;
    }
    let report = match crate::journal::read_checked(journal) {
        Ok(r) => r,
        Err(e) => {
            out.errors.push(format!(
                "failed reading journal '{}': {e}",
                journal.display()
            ));
            return out;
        }
    };
    out.has_corrupt_tail = report.has_corrupt_tail;
    let records = report.records;
    if let Err(struct_err) = validate_journal_structure_inner(&records, journal, false) {
        out.errors.push(format!(
            "refusing destructive discard of structurally invalid journal: {struct_err}"
        ));
        return out;
    }
    if report.has_corrupt_tail {
        out.errors.push(format!(
            "refusing destructive discard of truncated/corrupt-tail journal '{}'",
            journal.display()
        ));
        return out;
    }

    let mut pending_ra: HashMap<usize, (PathBuf, PathBuf, NodeIdentity, u32)> = HashMap::new();
    let mut recorded_partials: HashMap<usize, (Vec<PathBuf>, (u32, u32, u32))> = HashMap::new();
    let mut stage_dirs: HashSet<PathBuf> = HashSet::new();

    for r in &records {
        match (r.first().map(String::as_str), r.len()) {
            (Some("RA"), 7) => {
                let _ = decode_opt_node_id(&r[6]);
                if let (Ok(ix), Some(approved_target_id), Ok(orig_attrs)) = (
                    r[1].parse::<usize>(),
                    decode_opt_node_id(&r[4]),
                    r[5].parse::<u32>(),
                ) {
                    let dst = PathBuf::from(&r[2]);
                    let aside_path = PathBuf::from(&r[3]);
                    if let Some(p) = aside_path.parent().filter(|p| is_rfstage_dir(p)) {
                        stage_dirs.insert(p.to_path_buf());
                    }
                    pending_ra.insert(ix, (dst, aside_path, approved_target_id, orig_attrs));
                } else {
                    out.errors.push(format!(
                        "malformed RA record in journal '{}'",
                        journal.display()
                    ));
                }
            }
            (Some("RC"), 2) => {
                if let Ok(ix) = r[1].parse::<usize>() {
                    if pending_ra.remove(&ix).is_some() {
                        out.committed_via_rc += 1;
                    }
                } else {
                    out.errors.push(format!(
                        "malformed RC record in journal '{}'",
                        journal.display()
                    ));
                }
            }
            (Some("T"), 4) => {
                if let Ok(ix) = r[1].parse::<usize>() {
                    let mut it = r[3].split(':');
                    if let (Some(Ok(vol)), Some(Ok(hi)), Some(Ok(lo))) = (
                        it.next().map(str::parse),
                        it.next().map(str::parse),
                        it.next().map(str::parse),
                    ) {
                        let p = PathBuf::from(&r[2]);
                        if let Some(parent) = p.parent().filter(|d| is_rfstage_dir(d)) {
                            stage_dirs.insert(parent.to_path_buf());
                        }
                        recorded_partials.insert(ix, (vec![p], (vol, hi, lo)));
                    }
                }
            }
            (Some("TR"), 5) => {
                if let Ok(ix) = r[1].parse::<usize>() {
                    let mut it = r[4].split(':');
                    if let (Some(Ok(vol)), Some(Ok(hi)), Some(Ok(lo))) = (
                        it.next().map(str::parse),
                        it.next().map(str::parse),
                        it.next().map(str::parse),
                    ) {
                        let new_p = PathBuf::from(&r[3]);
                        let old_p = PathBuf::from(&r[2]);
                        for cand in [&new_p, &old_p] {
                            if let Some(parent) = cand.parent().filter(|d| is_rfstage_dir(d)) {
                                stage_dirs.insert(parent.to_path_buf());
                            }
                        }
                        recorded_partials.insert(ix, (vec![new_p, old_p], (vol, hi, lo)));
                    }
                }
            }
            _ => {}
        }
    }

    // 1. Roll back unresolved "RA" replace-aside originals (fail-closed; never overwrite changed destination).
    let mut ra_entries: Vec<_> = pending_ra.into_iter().collect();
    ra_entries.sort_by_key(|(ix, _)| *ix);
    for (_ix, (dst, aside_path, approved_target_id, orig_attrs)) in ra_entries {
        let aside_open = std::fs::OpenOptions::new()
            .access_mode(
                FILE_READ_DATA_RAW
                    | DELETE_RAW
                    | FILE_READ_ATTRIBUTES_RAW
                    | FILE_WRITE_ATTRIBUTES_RAW,
            )
            .share_mode(1)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
            .open(&aside_path);

        let aside_handle = match aside_open {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Verify whether an earlier partial discard already restored the original inode to `dst`.
                if capture_node_identity(&dst) == Some(approved_target_id) {
                    out.rolled_back += 1;
                } else {
                    out.missing_uncommitted_aside.push(aside_path);
                }
                continue;
            }
            Err(e) => {
                out.errors.push(format!(
                    "could not open replace-aside original '{}' for rollback: {e}",
                    aside_path.display()
                ));
                continue;
            }
            Ok(f) => f,
        };

        let actual_id = match node_identity_of_handle(&aside_handle) {
            Ok(id) => id,
            Err(e) => {
                out.errors.push(format!(
                    "could not verify identity of replace-aside '{}': {e}",
                    aside_path.display()
                ));
                continue;
            }
        };
        if actual_id != approved_target_id {
            out.preserved_conflicts.push((dst, aside_path));
            continue;
        }

        let mut aside_info = BY_HANDLE_FILE_INFORMATION::default();
        let cur_attrs = if unsafe {
            GetFileInformationByHandle(HANDLE(aside_handle.as_raw_handle()), &mut aside_info)
        }
        .is_ok()
        {
            aside_info.dwFileAttributes
        } else {
            orig_attrs
        };

        match probe_path(&dst, false) {
            ProbeState::NotFound => {
                if let Err(ce) = clear_readonly_on_handle_checked(&aside_handle, cur_attrs) {
                    out.errors.push(format!(
                        "failed clearing readonly on '{}': {ce}",
                        aside_path.display()
                    ));
                    continue;
                }
                match rename_handle_no_replace(&aside_handle, &dst) {
                    Ok(()) => {
                        let _ = set_file_attributes_on_handle_checked(&aside_handle, orig_attrs);
                        out.rolled_back += 1;
                    }
                    Err(re) => {
                        let _ = set_file_attributes_on_handle_checked(&aside_handle, orig_attrs);
                        out.errors.push(format!(
                            "failed restoring '{}' to '{}': {re}",
                            aside_path.display(),
                            dst.display()
                        ));
                    }
                }
            }
            _ => {
                // Destination exists (changed/occupied since interruption).
                // Keep BOTH versions untouched in place so repeated discard_safely calls are idempotent.
                out.preserved_conflicts.push((dst, aside_path));
            }
        }
    }

    // 2. Clean up owned `.rfpart` partials via single-handle TOCTOU-free identity verification.
    let mut partial_entries: Vec<_> = recorded_partials.into_iter().collect();
    partial_entries.sort_by_key(|(ix, _)| *ix);
    for (_ix, (cands, expected_inode)) in partial_entries {
        for cand in cands {
            match cleanup_partial_single_handle(&cand, expected_inode) {
                Ok(true) => out.cleaned_partials += 1,
                Ok(false) => {}
                Err(e) => out.errors.push(e),
            }
        }
    }

    let clean_to_finalize = out.errors.is_empty()
        && out.preserved_conflicts.is_empty()
        && !out.has_corrupt_tail
        && out.missing_uncommitted_aside.is_empty();

    if clean_to_finalize {
        // 3. Remove empty `.rfstage-*` staging directories non-recursively.
        for dir in stage_dirs {
            if std::fs::remove_dir(&dir).is_ok() {
                out.pruned_stage_dirs += 1;
            }
        }

        // 4. Remove `.jrn` ONLY when every recovery invariant succeeded cleanly.
        match std::fs::remove_file(journal) {
            Ok(()) => out.journal_removed = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                out.already_gone = true;
                out.journal_removed = true;
            }
            Err(e) => {
                out.errors.push(format!(
                    "failed removing journal '{}': {e}",
                    journal.display()
                ));
            }
        }
    }
    out
}

/// Forget an interrupted job safely (rolls back `"RA"` originals and cleans owned `.rfpart` files).
pub fn discard(journal: &Path) {
    let _ = discard_safely(journal);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JournalRecordKind {
    Legacy6,
    Modern8,
}

#[derive(Clone, Debug)]
struct JournaledJob {
    job: Job,
    record_kind: JournalRecordKind,
    expected_src_id: Option<NodeIdentity>,
    approved_target_id: Option<NodeIdentity>,
}

#[derive(Clone, Debug)]
struct PendingReplaceAside {
    aside_path: PathBuf,
    approved_target_id: NodeIdentity,
    orig_attrs: u32,
    commit_id: NodeIdentity,
}

enum ReplaceAsideReconcile {
    ContinueNormal { record_rc: bool },
    AlreadyCompleted { copied: Option<CopiedFile> },
    Blocked(ResumeIssue),
}

fn set_file_attributes_on_handle_checked(file: &std::fs::File, attrs: u32) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_NORMAL, FILE_BASIC_INFO, FileBasicInfo, SetFileInformationByHandle,
    };
    let effective = if attrs == 0 {
        FILE_ATTRIBUTE_NORMAL.0
    } else {
        attrs
    };
    let basic = FILE_BASIC_INFO {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: 0,
        ChangeTime: 0,
        FileAttributes: effective,
    };
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileBasicInfo,
            (&basic as *const FILE_BASIC_INFO).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    }
    .map_err(|e| e.to_string())
}

fn clear_readonly_on_handle_checked(file: &std::fs::File, cur_attrs: u32) -> Result<(), String> {
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
    if (cur_attrs & FILE_ATTRIBUTE_READONLY.0) == 0 {
        return Ok(());
    }
    let mut cleared = cur_attrs & !FILE_ATTRIBUTE_READONLY.0;
    if (cur_attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0 && cleared == 0 {
        cleared = FILE_ATTRIBUTE_NORMAL.0;
    }
    set_file_attributes_on_handle_checked(file, cleared)
}

fn dispose_handle_checked(file: &std::fs::File, cur_attrs: u32) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
    };
    clear_readonly_on_handle_checked(file, cur_attrs)?;
    let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&disp as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .map_err(|e| e.to_string())
}

fn reconcile_pending_replace_aside_on_resume(
    ra: &PendingReplaceAside,
    jj: &JournaledJob,
    kind: Transfer,
    sources: &[PathBuf],
    dest_root: &Path,
    finished_dst_id: Option<Option<crate::fastdelete::FileIdentity>>,
) -> ReplaceAsideReconcile {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    const FILE_READ_DATA_RAW: u32 = 0x0001;
    const DELETE_RAW: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_WRITE_ATTRIBUTES_RAW: u32 = 0x0100;
    const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    let j = &jj.job;
    let aside_open = std::fs::OpenOptions::new()
        .access_mode(
            FILE_READ_DATA_RAW | DELETE_RAW | FILE_READ_ATTRIBUTES_RAW | FILE_WRITE_ATTRIBUTES_RAW,
        )
        .share_mode(1)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(&ra.aside_path);

    let aside_handle = match aside_open {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let ProbeState::Present(_, Some(cur_dst_id)) = probe_path(&j.dst, false) {
                if cur_dst_id == ra.approved_target_id {
                    // Crashed after syncing `"RA"` and before `rename_handle_no_replace`: restore
                    // original `READONLY` attributes if they had been cleared right before crash.
                    if (ra.orig_attrs & FILE_ATTRIBUTE_READONLY.0) != 0 {
                        match std::fs::OpenOptions::new()
                            .access_mode(FILE_READ_ATTRIBUTES_RAW | FILE_WRITE_ATTRIBUTES_RAW)
                            .share_mode(1)
                            .custom_flags(
                                FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW,
                            )
                            .open(&j.dst)
                        {
                            Ok(h)
                                if node_identity_of_handle(&h).ok()
                                    == Some(ra.approved_target_id) =>
                            {
                                if let Err(ae) =
                                    set_file_attributes_on_handle_checked(&h, ra.orig_attrs)
                                {
                                    return ReplaceAsideReconcile::Blocked(
                                        ResumeIssue::DestinationAccessError {
                                            path: j.dst.clone(),
                                            error: format!(
                                                "failed restoring original attributes on '{}': {ae}",
                                                j.dst.display()
                                            ),
                                        },
                                    );
                                }
                            }
                            Ok(_) => {}
                            Err(oe) => {
                                return ReplaceAsideReconcile::Blocked(
                                    ResumeIssue::DestinationAccessError {
                                        path: j.dst.clone(),
                                        error: oe.to_string(),
                                    },
                                );
                            }
                        }
                    }
                    return ReplaceAsideReconcile::ContinueNormal { record_rc: true };
                }
                if cur_dst_id.same_inode(ra.commit_id) && j.op == Op::Copy {
                    // Crashed after publishing `commit_id` and disposing `aside_path`, before `"RC"`/`"F"`.
                    match probe_path(&j.src, true) {
                        ProbeState::NotFound
                            if kind == Transfer::Move
                                && jj.expected_src_id.is_some()
                                && finished_dst_id
                                    .flatten()
                                    .is_some_and(|exp| NodeIdentity::File(exp) == cur_dst_id) =>
                        {
                            return ReplaceAsideReconcile::ContinueNormal { record_rc: true };
                        }
                        ProbeState::Present(_, Some(NodeIdentity::File(sid)))
                            if jj.expected_src_id == Some(NodeIdentity::File(sid)) =>
                        {
                            if let NodeIdentity::File(did) = cur_dst_id {
                                let candidate = CopiedFile {
                                    src: j.src.clone(),
                                    dst: j.dst.clone(),
                                    src_id: Some(sid),
                                    src_parent_id: j
                                        .src
                                        .parent()
                                        .and_then(|pr| crate::fastdelete::dir_identity(pr).ok()),
                                    dst_id: Some(did),
                                    dst_parent_id: j
                                        .dst
                                        .parent()
                                        .and_then(|pr| crate::fastdelete::dir_identity(pr).ok()),
                                    omit_wsl_zone_identifier: DROP_WSL_ZONE.load(Ordering::Relaxed)
                                        && on_wsl(&j.dst),
                                };
                                let src_root = source_root_for(&j.src, sources);
                                if sid.size == did.size
                                    && sid.write_time == did.write_time
                                    && verify_full_pair(&candidate, &src_root, dest_root, true)
                                        .is_some()
                                {
                                    return ReplaceAsideReconcile::AlreadyCompleted {
                                        copied: Some(candidate),
                                    };
                                }
                                return ReplaceAsideReconcile::Blocked(
                                    ResumeIssue::FinishedDestinationModified {
                                        src: j.src.clone(),
                                        dst: j.dst.clone(),
                                    },
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
            return ReplaceAsideReconcile::ContinueNormal { record_rc: true };
        }
        Err(e) => {
            return ReplaceAsideReconcile::Blocked(ResumeIssue::StrandedReplacementTarget {
                src: j.src.clone(),
                dst: j.dst.clone(),
                retained_aside_path: ra.aside_path.clone(),
                reason: format!("unable to lock move-aside target for recovery: {e}"),
            });
        }
        Ok(f) => f,
    };

    let Ok(actual_aside_id) = node_identity_of_handle(&aside_handle) else {
        return ReplaceAsideReconcile::Blocked(ResumeIssue::StrandedReplacementTarget {
            src: j.src.clone(),
            dst: j.dst.clone(),
            retained_aside_path: ra.aside_path.clone(),
            reason: "move-aside target became unreadable or a reparse point".into(),
        });
    };
    if actual_aside_id != ra.approved_target_id {
        return ReplaceAsideReconcile::Blocked(ResumeIssue::StrandedReplacementTarget {
            src: j.src.clone(),
            dst: j.dst.clone(),
            retained_aside_path: ra.aside_path.clone(),
            reason: format!(
                "move-aside target identity changed (expected {:?}, found {:?}); left untouched",
                ra.approved_target_id, actual_aside_id
            ),
        });
    }

    let mut aside_info = BY_HANDLE_FILE_INFORMATION::default();
    if let Err(e) =
        unsafe { GetFileInformationByHandle(HANDLE(aside_handle.as_raw_handle()), &mut aside_info) }
    {
        return ReplaceAsideReconcile::Blocked(ResumeIssue::StrandedReplacementTarget {
            src: j.src.clone(),
            dst: j.dst.clone(),
            retained_aside_path: ra.aside_path.clone(),
            reason: format!("failed reading attributes on move-aside target: {e}"),
        });
    }
    let cur_aside_attrs = aside_info.dwFileAttributes;

    let rollback_aside_to_dst = |aside_h: std::fs::File| -> ReplaceAsideReconcile {
        if let Err(ce) = clear_readonly_on_handle_checked(&aside_h, cur_aside_attrs) {
            return ReplaceAsideReconcile::Blocked(ResumeIssue::StrandedReplacementTarget {
                src: j.src.clone(),
                dst: j.dst.clone(),
                retained_aside_path: ra.aside_path.clone(),
                reason: format!("failed clearing temporary readonly before rollback: {ce}"),
            });
        }
        if let Err(re) = rename_handle_no_replace(&aside_h, &j.dst) {
            let attr_note = match set_file_attributes_on_handle_checked(&aside_h, ra.orig_attrs) {
                Ok(()) => String::new(),
                Err(ae) => format!("; restoring original attributes also failed: {ae}"),
            };
            return ReplaceAsideReconcile::Blocked(ResumeIssue::StrandedReplacementTarget {
                src: j.src.clone(),
                dst: j.dst.clone(),
                retained_aside_path: ra.aside_path.clone(),
                reason: format!(
                    "rollback rename to '{}' blocked ({re}){attr_note}",
                    j.dst.display()
                ),
            });
        }
        if let Err(ae) = set_file_attributes_on_handle_checked(&aside_h, ra.orig_attrs) {
            return ReplaceAsideReconcile::Blocked(ResumeIssue::DestinationAccessError {
                path: j.dst.clone(),
                error: format!(
                    "restored approved target to '{}' but restoring original attributes failed: {ae}",
                    j.dst.display()
                ),
            });
        }
        drop(aside_h);
        ReplaceAsideReconcile::ContinueNormal { record_rc: true }
    };

    match probe_path(&j.dst, false) {
        ProbeState::NotFound => rollback_aside_to_dst(aside_handle),
        ProbeState::Present(_, Some(cur_dst_id)) if cur_dst_id.same_inode(ra.commit_id) => {
            if j.op == Op::Rename {
                if matches!(probe_path(&j.src, false), ProbeState::NotFound)
                    && jj
                        .expected_src_id
                        .is_some_and(|exp| exp.same_inode(cur_dst_id))
                {
                    if let Err(de) = dispose_handle_checked(&aside_handle, cur_aside_attrs) {
                        let attr_note = match set_file_attributes_on_handle_checked(
                            &aside_handle,
                            ra.orig_attrs,
                        ) {
                            Ok(()) => String::new(),
                            Err(ae) => format!("; restoring attributes also failed: {ae}"),
                        };
                        return ReplaceAsideReconcile::Blocked(
                            ResumeIssue::StrandedReplacementTarget {
                                src: j.src.clone(),
                                dst: j.dst.clone(),
                                retained_aside_path: ra.aside_path.clone(),
                                reason: format!(
                                    "published rename verified at '{}', but disposing superseded target failed ({de}){attr_note}",
                                    j.dst.display()
                                ),
                            },
                        );
                    }
                    drop(aside_handle);
                    return ReplaceAsideReconcile::AlreadyCompleted { copied: None };
                }
            } else if let ProbeState::Present(_, Some(NodeIdentity::File(sid))) =
                probe_path(&j.src, true)
            {
                if jj.expected_src_id == Some(NodeIdentity::File(sid)) {
                    if let NodeIdentity::File(did) = cur_dst_id {
                        let candidate = CopiedFile {
                            src: j.src.clone(),
                            dst: j.dst.clone(),
                            src_id: Some(sid),
                            src_parent_id: j
                                .src
                                .parent()
                                .and_then(|pr| crate::fastdelete::dir_identity(pr).ok()),
                            dst_id: Some(did),
                            dst_parent_id: j
                                .dst
                                .parent()
                                .and_then(|pr| crate::fastdelete::dir_identity(pr).ok()),
                            omit_wsl_zone_identifier: DROP_WSL_ZONE.load(Ordering::Relaxed)
                                && on_wsl(&j.dst),
                        };
                        let src_root = source_root_for(&j.src, sources);
                        if sid.size == did.size
                            && sid.write_time == did.write_time
                            && verify_full_pair(&candidate, &src_root, dest_root, true).is_some()
                        {
                            if let Err(de) = dispose_handle_checked(&aside_handle, cur_aside_attrs)
                            {
                                let attr_note = match set_file_attributes_on_handle_checked(
                                    &aside_handle,
                                    ra.orig_attrs,
                                ) {
                                    Ok(()) => String::new(),
                                    Err(ae) => format!("; restoring attributes also failed: {ae}"),
                                };
                                return ReplaceAsideReconcile::Blocked(
                                    ResumeIssue::StrandedReplacementTarget {
                                        src: j.src.clone(),
                                        dst: j.dst.clone(),
                                        retained_aside_path: ra.aside_path.clone(),
                                        reason: format!(
                                            "published copy verified at '{}', but disposing superseded target failed ({de}){attr_note}",
                                            j.dst.display()
                                        ),
                                    },
                                );
                            }
                            drop(aside_handle);
                            return ReplaceAsideReconcile::AlreadyCompleted {
                                copied: Some(candidate),
                            };
                        }

                        // Published our `ra.commit_id` staging inode before final timestamp apply,
                        // and both `j.src` and `aside_handle` are intact: dispose the incomplete
                        // `ra.commit_id` handle (verified by inode!) and roll `aside_handle` back.
                        if let Ok(inc_h) = std::fs::OpenOptions::new()
                            .access_mode(
                                DELETE_RAW | FILE_READ_ATTRIBUTES_RAW | FILE_WRITE_ATTRIBUTES_RAW,
                            )
                            .share_mode(1)
                            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
                            .open(&j.dst)
                        {
                            if node_identity_of_handle(&inc_h)
                                .ok()
                                .is_some_and(|id| id.same_inode(ra.commit_id))
                            {
                                let mut inc_info = BY_HANDLE_FILE_INFORMATION::default();
                                let inc_attrs = if unsafe {
                                    GetFileInformationByHandle(
                                        HANDLE(inc_h.as_raw_handle()),
                                        &mut inc_info,
                                    )
                                }
                                .is_ok()
                                {
                                    inc_info.dwFileAttributes
                                } else {
                                    0
                                };
                                if dispose_handle_checked(&inc_h, inc_attrs).is_ok() {
                                    drop(inc_h);
                                    return rollback_aside_to_dst(aside_handle);
                                }
                            }
                        }
                    }
                }
            }
            let attr_note =
                match set_file_attributes_on_handle_checked(&aside_handle, ra.orig_attrs) {
                    Ok(()) => String::new(),
                    Err(ae) => {
                        format!(" (restoring attributes on retained target also failed: {ae})")
                    }
                };
            ReplaceAsideReconcile::Blocked(ResumeIssue::StrandedReplacementTarget {
                src: j.src.clone(),
                dst: j.dst.clone(),
                retained_aside_path: ra.aside_path.clone(),
                reason: format!(
                    "interrupted published target at '{}' could not be reconciled safely; approved target retained at '{}'{}",
                    j.dst.display(),
                    ra.aside_path.display(),
                    attr_note
                ),
            })
        }
        _ => {
            // Unrelated occupant or access error at `j.dst`: keep `j.dst` 100% untouched, restore
            // original attributes on `aside_handle` at `ra.aside_path`, and report explicitly!
            let attr_note =
                match set_file_attributes_on_handle_checked(&aside_handle, ra.orig_attrs) {
                    Ok(()) => String::new(),
                    Err(ae) => format!(
                        " (restoring original attributes on retained target also failed: {ae})"
                    ),
                };
            drop(aside_handle);
            ReplaceAsideReconcile::Blocked(ResumeIssue::StrandedReplacementTarget {
                src: j.src.clone(),
                dst: j.dst.clone(),
                retained_aside_path: ra.aside_path.clone(),
                reason: format!(
                    "unrelated occupant or access error at '{}' prevented restoring approved target; unrelated occupant left intact and approved target retained at '{}'{}",
                    j.dst.display(),
                    ra.aside_path.display(),
                    attr_note
                ),
            })
        }
    }
}

fn resolve_verified_owned_partial(
    recorded_partials: &std::collections::HashMap<usize, (Vec<PathBuf>, (u32, u32, u32))>,
    ix: usize,
) -> Option<(PathBuf, (u32, u32, u32))> {
    let (candidates, expected_inode) = recorded_partials.get(&ix)?;
    for cand in candidates {
        if plain_file_inode(cand).ok() == Some(*expected_inode) {
            return Some((cand.clone(), *expected_inode));
        }
    }
    None
}

/// Acquires a continuous write-, delete-, and rename-blocking handle (`FILE_READ_DATA | DELETE`,
/// `share_mode(FILE_SHARE_READ)`) on a `"T"`-recorded partial (`B03-02`):
/// - Returns `Ok(None)` without touching attributes or bytes if `part_path` vanished or was
///   swapped for a different inode.
/// - Returns `Err(io_err)` if `part_path` still carries `expected_inode` (our own partial)
///   but cannot be locked against concurrent writers/deleters (so `resume()` aborts safely and
///   retains `.jrn`).
fn open_verified_owned_partial_locked(
    part_path: &Path,
    expected_inode: (u32, u32, u32),
) -> std::io::Result<Option<LockedResumedPartial>> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    const FILE_READ_DATA_RAW: u32 = 0x0001;
    const DELETE_RAW: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_WRITE_ATTRIBUTES_RAW: u32 = 0x0100;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    match plain_file_inode(part_path) {
        Ok(actual) if actual == expected_inode => {}
        _ => return Ok(None),
    }

    let mut restore_readonly_attrs: Option<u32> = None;
    let hold = match std::fs::OpenOptions::new()
        .access_mode(
            FILE_READ_DATA_RAW | DELETE_RAW | FILE_READ_ATTRIBUTES_RAW | FILE_WRITE_ATTRIBUTES_RAW,
        )
        .share_mode(1) // FILE_SHARE_READ ONLY — blocks concurrent write, delete, and rename!
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(part_path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            // On Windows NT, `CreateFileW` with `DELETE` desired access fails with `ERROR_ACCESS_DENIED`
            // when a file carries `FILE_ATTRIBUTE_READONLY`. Verify `expected_inode` on a write-blocking
            // attribute handle first; only if it is genuinely OUR `"T"`-recorded partial with `READONLY`
            // set, temporarily clear `READONLY` to acquire the `DELETE` relocation handle and record
            // `orig_attrs` so `READONLY` is restored right after handle-based relocation (`B03-02`).
            let attr_h = match std::fs::OpenOptions::new()
                .access_mode(
                    FILE_READ_DATA_RAW | FILE_READ_ATTRIBUTES_RAW | FILE_WRITE_ATTRIBUTES_RAW,
                )
                .share_mode(1 | 4)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
                .open(part_path)
            {
                Ok(f) => f,
                Err(_) => {
                    if plain_file_inode(part_path).ok() != Some(expected_inode) {
                        return Ok(None);
                    }
                    return Err(e);
                }
            };
            if plain_file_inode_of_handle(&attr_h).ok() != Some(expected_inode) {
                return Ok(None);
            }
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            if unsafe { GetFileInformationByHandle(HANDLE(attr_h.as_raw_handle()), &mut info) }
                .is_err()
                || (info.dwFileAttributes & FILE_ATTRIBUTE_READONLY.0) == 0
            {
                return Err(e);
            }
            if clear_readonly_on_handle_checked(&attr_h, info.dwFileAttributes).is_err() {
                return Err(e);
            }
            match std::fs::OpenOptions::new()
                .access_mode(
                    FILE_READ_DATA_RAW
                        | DELETE_RAW
                        | FILE_READ_ATTRIBUTES_RAW
                        | FILE_WRITE_ATTRIBUTES_RAW,
                )
                .share_mode(1)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
                .open(part_path)
            {
                Ok(f) => {
                    drop(attr_h);
                    restore_readonly_attrs = Some(info.dwFileAttributes);
                    f
                }
                Err(reopen_err) => {
                    let _ = set_file_attributes_on_handle_checked(&attr_h, info.dwFileAttributes);
                    return Err(reopen_err);
                }
            }
        }
        Err(e) => {
            if plain_file_inode(part_path).ok() != Some(expected_inode) {
                return Ok(None);
            }
            return Err(e);
        }
    };
    match plain_file_inode_of_handle(&hold) {
        Ok(actual) if actual == expected_inode => Ok(Some(LockedResumedPartial {
            path: part_path.to_path_buf(),
            inode: expected_inode,
            hold,
            restore_readonly_attrs,
        })),
        _ => {
            if let Some(ro_attrs) = restore_readonly_attrs {
                let _ = set_file_attributes_on_handle_checked(&hold, ro_attrs);
            }
            Ok(None)
        }
    }
}

/// Carries an interrupted job on with its original plan while strictly binding journal entries to
/// exclusively created, `"T"`-inode-verified `.rfpart` partials and recorded node identities:
/// - Never touches, modifies attributes on, or deletes any unidentified or swapped `.rfpart` file.
/// - Requires recorded identity for `Op::Rename` and `Replace` (never auto-replacing or claiming
///   silent completion on legacy 6-field records or missing 8-field `"-"` IDs).
/// - Distinguishes `NotFound` from `PermissionDenied`/sharing/I/O errors and mutated sources.
/// - Retains the `.jrn` recovery journal whenever partial errors, missing identities, or unresolved
///   conflicts remain.
pub fn resume(journal: &Path, tracker: Arc<Tracker>) -> anyhow::Result<bool> {
    resume_inner(
        journal,
        tracker,
        #[cfg(test)]
        None,
    )
}

#[cfg(test)]
fn resume_with_stage_hooks(
    journal: &Path,
    tracker: Arc<Tracker>,
    stage_hooks: Option<&StageTestHooks<'_>>,
) -> anyhow::Result<bool> {
    resume_inner(journal, tracker, stage_hooks)
}

fn resume_inner(
    journal: &Path,
    tracker: Arc<Tracker>,
    #[cfg(test)] stage_hooks: Option<&StageTestHooks<'_>>,
) -> anyhow::Result<bool> {
    // A05: NEVER auto-discard or return Ok(true) when a recovery journal fails validation or load!
    let l = load_checked(journal).map_err(|e| {
        anyhow::anyhow!(
            "Cannot resume recovery journal '{}': {e}; journal and staging files preserved for inspection",
            journal.display()
        )
    })?;
    if l.info.corrupt_or_incomplete {
        anyhow::bail!(
            "Cannot resume corrupt, truncated, or structurally invalid recovery journal '{}'; journal and staging files preserved for inspection",
            journal.display()
        );
    }
    let mut p = Plan {
        is_resumed: true,
        ..Default::default()
    };
    let mut finished: std::collections::HashMap<usize, Option<crate::fastdelete::FileIdentity>> =
        std::collections::HashMap::new();
    let mut recorded_partials: std::collections::HashMap<usize, (Vec<PathBuf>, (u32, u32, u32))> =
        std::collections::HashMap::new();
    let mut pending_replace_asides: std::collections::HashMap<usize, PendingReplaceAside> =
        std::collections::HashMap::new();
    let mut completed_replace_commits: std::collections::HashMap<usize, NodeIdentity> =
        std::collections::HashMap::new();
    let mut all_recorded_aside_paths: Vec<PathBuf> = Vec::new();
    let mut jjobs: Vec<JournaledJob> = Vec::new();
    for r in &l.records {
        match (r[0].as_str(), r.len()) {
            ("D", 2) => p.dirs.push(PathBuf::from(&r[1])),
            ("N", 3) => p
                .new_dirs
                .push((PathBuf::from(&r[1]), PathBuf::from(&r[2]))),
            ("S", 2) => p.src_dirs.push(PathBuf::from(&r[1])),
            ("SI", 4) => {
                let s_dir = PathBuf::from(&r[1]);
                let d_dir = PathBuf::from(&r[2]);
                p.src_to_dst_dirs.insert(s_dir.clone(), d_dir);
                let mut it = r[3].split(':');
                if let (Some(Ok(vol)), Some(Ok(hi)), Some(Ok(lo))) = (
                    it.next().map(str::parse),
                    it.next().map(str::parse),
                    it.next().map(str::parse),
                ) {
                    p.src_dir_ids.insert(s_dir, (vol, hi, lo));
                }
            }
            ("M", 3) => p
                .merged_dirs
                .push((PathBuf::from(&r[1]), PathBuf::from(&r[2]))),
            ("W", 2) => p.whole.push(PathBuf::from(&r[1])),
            ("E", 3) => p.plan_errors.push((PathBuf::from(&r[1]), r[2].clone())),
            ("J", 6) => jjobs.push(JournaledJob {
                job: Job {
                    op: if r[1] == "r" { Op::Rename } else { Op::Copy },
                    replace: r[2] == "1",
                    size: r[3].parse().unwrap_or(0),
                    src: PathBuf::from(&r[4]),
                    dst: PathBuf::from(&r[5]),
                    resume: false,
                    expected_src_id: None,
                    approved_target_id: None,
                },
                record_kind: JournalRecordKind::Legacy6,
                expected_src_id: None,
                approved_target_id: None,
            }),
            ("J", 8) => {
                let expected_src_id = decode_opt_node_id(&r[6]);
                let approved_target_id = decode_opt_node_id(&r[7]);
                jjobs.push(JournaledJob {
                    job: Job {
                        op: if r[1] == "r" { Op::Rename } else { Op::Copy },
                        replace: r[2] == "1",
                        size: r[3].parse().unwrap_or(0),
                        src: PathBuf::from(&r[4]),
                        dst: PathBuf::from(&r[5]),
                        resume: false,
                        expected_src_id,
                        approved_target_id,
                    },
                    record_kind: JournalRecordKind::Modern8,
                    expected_src_id,
                    approved_target_id,
                });
            }
            ("T", 4) => {
                if let Ok(i) = r[1].parse::<usize>() {
                    let mut it = r[3].split(':');
                    if let (Some(Ok(vol)), Some(Ok(hi)), Some(Ok(lo))) = (
                        it.next().map(str::parse),
                        it.next().map(str::parse),
                        it.next().map(str::parse),
                    ) {
                        recorded_partials.insert(i, (vec![PathBuf::from(&r[2])], (vol, hi, lo)));
                    }
                }
            }
            ("TR", 5) => {
                if let Ok(i) = r[1].parse::<usize>() {
                    let mut it = r[4].split(':');
                    if let (Some(Ok(vol)), Some(Ok(hi)), Some(Ok(lo))) = (
                        it.next().map(str::parse),
                        it.next().map(str::parse),
                        it.next().map(str::parse),
                    ) {
                        recorded_partials.insert(
                            i,
                            (
                                vec![PathBuf::from(&r[3]), PathBuf::from(&r[2])],
                                (vol, hi, lo),
                            ),
                        );
                    }
                }
            }
            ("RA", 7) => {
                if let (Ok(i), Some(approved_target_id), Ok(orig_attrs), Some(commit_id)) = (
                    r[1].parse::<usize>(),
                    decode_opt_node_id(&r[4]),
                    r[5].parse::<u32>(),
                    decode_opt_node_id(&r[6]),
                ) {
                    let aside_path = PathBuf::from(&r[3]);
                    all_recorded_aside_paths.push(aside_path.clone());
                    pending_replace_asides.insert(
                        i,
                        PendingReplaceAside {
                            aside_path,
                            approved_target_id,
                            orig_attrs,
                            commit_id,
                        },
                    );
                }
            }
            ("RC", 2) => {
                if let Ok(i) = r[1].parse::<usize>() {
                    if let Some(ra) = pending_replace_asides.remove(&i) {
                        completed_replace_commits.insert(i, ra.commit_id);
                    }
                }
            }
            ("F", 2) => {
                if let Ok(i) = r[1].parse() {
                    finished.insert(i, None);
                }
            }
            ("F", 3) => {
                if let Ok(i) = r[1].parse() {
                    finished.insert(i, decode_opt_id(&r[2]));
                }
            }
            _ => {}
        }
    }

    for jj in &jjobs {
        p.taken.insert(key(&jj.job.dst));
    }

    let mut already = Vec::new();
    let mut index = Vec::new();
    let mut issues: Vec<ResumeIssue> = Vec::new();
    let mut to_reconfirm: Vec<(usize, Conflict, Job)> = Vec::new();
    let mut resolved_ra_indices: Vec<usize> = Vec::new();

    for (i, jj) in jjobs.into_iter().enumerate() {
        if let Some(ra) = pending_replace_asides.get(&i) {
            match reconcile_pending_replace_aside_on_resume(
                ra,
                &jj,
                l.info.kind,
                &l.info.sources,
                &l.info.dest,
                finished.get(&i).copied(),
            ) {
                ReplaceAsideReconcile::ContinueNormal { record_rc } => {
                    if record_rc {
                        resolved_ra_indices.push(i);
                    }
                }
                ReplaceAsideReconcile::AlreadyCompleted { copied } => {
                    resolved_ra_indices.push(i);
                    if let Some((part_path, part_inode)) =
                        resolve_verified_owned_partial(&recorded_partials, i)
                    {
                        remove_verified_part_by_inode(&part_path, part_inode);
                    }
                    if let Some(candidate) = copied {
                        p.undo.push((jj.job.src.clone(), jj.job.dst.clone()));
                        already.push(candidate);
                    }
                    continue;
                }
                ReplaceAsideReconcile::Blocked(issue) => {
                    issues.push(issue);
                    continue;
                }
            }
        }
        let mut j = jj.job;
        let need_read = j.op == Op::Copy;
        let src_state = probe_path(&j.src, need_read);
        let dst_state = probe_path(&j.dst, false);

        match j.op {
            Op::Rename => match src_state {
                ProbeState::AccessOrIoError(e) => {
                    issues.push(ResumeIssue::SourceAccessError {
                        path: j.src,
                        error: e.to_string(),
                    });
                    continue;
                }
                ProbeState::NotFound => match dst_state {
                    ProbeState::AccessOrIoError(e) => {
                        issues.push(ResumeIssue::DestinationAccessError {
                            path: j.dst,
                            error: e.to_string(),
                        });
                        continue;
                    }
                    ProbeState::Present(_, cur_dst_id) => {
                        // A same-volume rename preserves the exact NTFS object inode (`same_inode`).
                        // Never assume silent completion when `expected_src_id` is absent or when an
                        // unrelated pre-existing file/folder stands at `j.dst`!
                        match (jj.expected_src_id, cur_dst_id) {
                            (Some(exp_src), Some(actual_dst)) if exp_src.same_inode(actual_dst) => {
                                continue; // genuinely renamed before the cut
                            }
                            (None, _) => {
                                issues.push(ResumeIssue::MissingVerificationIdentity {
                                    src: j.src,
                                    dst: j.dst,
                                    reason: "rename source is missing and journal lacks recorded source identity".into(),
                                });
                                continue;
                            }
                            _ => {
                                issues.push(ResumeIssue::SourceMissing { path: j.src });
                                continue;
                            }
                        }
                    }
                    ProbeState::NotFound => {
                        issues.push(ResumeIssue::SourceMissing { path: j.src });
                        continue;
                    }
                },
                ProbeState::Present(src_meta, cur_src_id) => {
                    match jj.expected_src_id {
                        Some(exp_src) => {
                            if cur_src_id != Some(exp_src) {
                                issues.push(ResumeIssue::SourceChanged { path: j.src });
                                continue;
                            }
                        }
                        None => {
                            // Destructive `Op::Rename` requires recorded source identity unconditionally
                            // (even when `tracker.ask` is `Some(...)` and `dst_state` is `NotFound`),
                            // so a legacy 6-field or missing-ID record never renames an unverified
                            // or replaced source (`AUDIT-B02-03A`).
                            issues.push(ResumeIssue::MissingVerificationIdentity {
                                src: j.src,
                                dst: j.dst,
                                reason: format!(
                                    "rename record ({:?}) lacks recorded source identity",
                                    jj.record_kind
                                ),
                            });
                            continue;
                        }
                    }
                    if let ProbeState::AccessOrIoError(e) = dst_state {
                        issues.push(ResumeIssue::DestinationAccessError {
                            path: j.dst,
                            error: e.to_string(),
                        });
                        continue;
                    }
                    if let ProbeState::Present(dst_meta, cur_dst_id) = dst_state {
                        let target_still_approved = j.replace
                            && jj.expected_src_id.is_some()
                            && jj.approved_target_id.is_some()
                            && cur_dst_id == jj.approved_target_id;
                        if !target_still_approved {
                            if tracker.ask.is_some() {
                                use std::os::windows::fs::MetadataExt;
                                let c = Conflict {
                                    src: j.src.clone(),
                                    dst: j.dst.clone(),
                                    src_dir: src_meta.is_dir(),
                                    dst_dir: dst_meta.is_dir(),
                                    src_size: if src_meta.is_dir() { 0 } else { src_meta.len() },
                                    dst_size: if dst_meta.is_dir() {
                                        0
                                    } else {
                                        dst_meta.file_size()
                                    },
                                    src_time: src_meta.modified().ok(),
                                    dst_time: dst_meta.modified().ok(),
                                };
                                to_reconfirm.push((
                                    i,
                                    c,
                                    Job {
                                        replace: false,
                                        expected_src_id: cur_src_id,
                                        approved_target_id: cur_dst_id,
                                        ..j
                                    },
                                ));
                            } else if j.replace && jj.approved_target_id.is_none() {
                                issues.push(ResumeIssue::MissingVerificationIdentity {
                                    src: j.src,
                                    dst: j.dst,
                                    reason: "replace rename lacks recorded target identity".into(),
                                });
                            } else if j.replace {
                                issues.push(ResumeIssue::ApprovedTargetChanged {
                                    src: j.src,
                                    dst: j.dst,
                                });
                            } else {
                                issues.push(ResumeIssue::DestinationConflict {
                                    src: j.src,
                                    dst: j.dst,
                                });
                            }
                            continue;
                        }
                    } else if j.replace {
                        j.replace = false;
                        j.approved_target_id = None;
                    }
                    p.undo.push((j.src.clone(), j.dst.clone()));
                    index.push(i);
                    p.jobs.push(j);
                }
            },
            Op::Copy => {
                let verified_owned_part = resolve_verified_owned_partial(&recorded_partials, i);
                let cur_src = match src_state {
                    ProbeState::AccessOrIoError(e) => {
                        issues.push(ResumeIssue::SourceAccessError {
                            path: j.src,
                            error: e.to_string(),
                        });
                        continue;
                    }
                    ProbeState::NotFound => {
                        // A move that already verified and deleted `j.src` before crashing MUST prove
                        // BOTH that `expected_src_id` was recorded AND that `"F"` recorded a concrete
                        // `dst_id` matching the surviving destination file!
                        if l.info.kind == Transfer::Move
                            && jj.expected_src_id.is_some()
                            && finished.contains_key(&i)
                        {
                            match dst_state {
                                ProbeState::Present(_, cur_dst_id)
                                    if finished.get(&i).copied().flatten().is_some_and(|exp| {
                                        Some(NodeIdentity::File(exp)) == cur_dst_id
                                    }) =>
                                {
                                    if let Some((part_path, part_inode)) = verified_owned_part {
                                        remove_verified_part_by_inode(&part_path, part_inode);
                                    }
                                    continue;
                                }
                                ProbeState::AccessOrIoError(e) => {
                                    issues.push(ResumeIssue::DestinationAccessError {
                                        path: j.dst,
                                        error: e.to_string(),
                                    });
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        if jj.expected_src_id.is_none() {
                            issues.push(ResumeIssue::MissingVerificationIdentity {
                                src: j.src,
                                dst: j.dst,
                                reason: "copy/move source missing and journal lacks recorded source identity".into(),
                            });
                        } else {
                            issues.push(ResumeIssue::SourceMissing { path: j.src });
                        }
                        continue;
                    }
                    ProbeState::Present(m, id) => {
                        let cur_file_id = id.and_then(NodeIdentity::as_file);
                        match jj.expected_src_id {
                            Some(NodeIdentity::File(exp_src)) => {
                                if cur_file_id != Some(exp_src) {
                                    issues.push(ResumeIssue::SourceChanged { path: j.src });
                                    continue;
                                }
                            }
                            Some(NodeIdentity::Dir(_)) => {
                                issues.push(ResumeIssue::SourceChanged { path: j.src });
                                continue;
                            }
                            None => {
                                if l.info.kind == Transfer::Move
                                    || (j.replace && tracker.ask.is_none())
                                {
                                    issues.push(ResumeIssue::MissingVerificationIdentity {
                                        src: j.src,
                                        dst: j.dst,
                                        reason: format!("copy/move record ({:?}) lacks recorded source identity", jj.record_kind),
                                    });
                                    continue;
                                }
                            }
                        }
                        (m, cur_file_id)
                    }
                };
                if j.expected_src_id.is_none() {
                    j.expected_src_id = cur_src.1.map(NodeIdentity::File);
                }

                if let ProbeState::AccessOrIoError(e) = dst_state {
                    issues.push(ResumeIssue::DestinationAccessError {
                        path: j.dst,
                        error: e.to_string(),
                    });
                    continue;
                }

                // 1. Journal recorded completion `"F"`: require recorded source identity + destination identity + full bytes!
                if let Some(&recorded_dst_id) = finished.get(&i) {
                    if let ProbeState::Present(dst_meta, cur_dst_node) = &dst_state {
                        let cur_dst_id = cur_dst_node.and_then(NodeIdentity::as_file);
                        let id_matches = jj.expected_src_id.is_some()
                            && match recorded_dst_id {
                                Some(exp) => cur_dst_id == Some(exp),
                                // Allow 2-field `"F"` ONLY on non-destructive `Transfer::Copy` when `!j.replace` and full bytes match
                                None => {
                                    l.info.kind == Transfer::Copy
                                        && !j.replace
                                        && cur_dst_id.is_some()
                                }
                            };
                        let candidate = CopiedFile {
                            src: j.src.clone(),
                            dst: j.dst.clone(),
                            src_id: cur_src.1,
                            src_parent_id: j
                                .src
                                .parent()
                                .and_then(|pr| crate::fastdelete::dir_identity(pr).ok()),
                            dst_id: cur_dst_id,
                            dst_parent_id: j
                                .dst
                                .parent()
                                .and_then(|pr| crate::fastdelete::dir_identity(pr).ok()),
                            omit_wsl_zone_identifier: DROP_WSL_ZONE.load(Ordering::Relaxed)
                                && on_wsl(&j.dst),
                        };
                        let src_root = source_root_for(&j.src, &l.info.sources);
                        if id_matches
                            && verify_full_pair(&candidate, &src_root, &l.info.dest, true).is_some()
                        {
                            if let Some((part_path, part_inode)) = verified_owned_part {
                                remove_verified_part_by_inode(&part_path, part_inode);
                            }
                            p.undo.push((j.src.clone(), j.dst.clone()));
                            already.push(candidate);
                            continue;
                        }
                        // Another party modified or replaced `j.dst` after `"F"` was recorded!
                        if tracker.ask.is_some() {
                            use std::os::windows::fs::MetadataExt;
                            let c = Conflict {
                                src: j.src.clone(),
                                dst: j.dst.clone(),
                                src_dir: cur_src.0.is_dir(),
                                dst_dir: dst_meta.is_dir(),
                                src_size: cur_src.0.len(),
                                dst_size: dst_meta.file_size(),
                                src_time: cur_src.0.modified().ok(),
                                dst_time: dst_meta.modified().ok(),
                            };
                            to_reconfirm.push((
                                i,
                                c,
                                Job {
                                    replace: false,
                                    expected_src_id: j.expected_src_id,
                                    approved_target_id: *cur_dst_node,
                                    ..j
                                },
                            ));
                        } else {
                            issues.push(ResumeIssue::FinishedDestinationModified {
                                src: j.src,
                                dst: j.dst,
                            });
                        }
                        continue;
                    }
                }

                // 2. Unrecorded `"F"`, `!j.replace`, modern `expected_src_id` present, and `j.dst` exists:
                //    check if `j.dst` is our own completed copy that landed right before crash within
                //    the 250 ms journal flush window (exact 100ns write_time + size + full byte match,
                //    and no owned `.rfpart` left).
                if let ProbeState::Present(dst_meta, cur_dst_node) = &dst_state {
                    let cur_dst_id = cur_dst_node.and_then(NodeIdentity::as_file);
                    let committed_our_replace = j.replace
                        && completed_replace_commits.get(&i).is_some_and(|cid| {
                            cur_dst_node.is_some_and(|actual| cid.same_inode(actual))
                        });
                    if (!j.replace || committed_our_replace)
                        && jj.expected_src_id.is_some()
                        && verified_owned_part.is_none()
                    {
                        if let (Some(sid), Some(did)) = (cur_src.1, cur_dst_id) {
                            let candidate = CopiedFile {
                                src: j.src.clone(),
                                dst: j.dst.clone(),
                                src_id: Some(sid),
                                src_parent_id: j
                                    .src
                                    .parent()
                                    .and_then(|pr| crate::fastdelete::dir_identity(pr).ok()),
                                dst_id: Some(did),
                                dst_parent_id: j
                                    .dst
                                    .parent()
                                    .and_then(|pr| crate::fastdelete::dir_identity(pr).ok()),
                                omit_wsl_zone_identifier: DROP_WSL_ZONE.load(Ordering::Relaxed)
                                    && on_wsl(&j.dst),
                            };
                            let src_root = source_root_for(&j.src, &l.info.sources);
                            if sid.size == did.size
                                && sid.write_time == did.write_time
                                && verify_full_pair(&candidate, &src_root, &l.info.dest, true)
                                    .is_some()
                            {
                                p.undo.push((j.src.clone(), j.dst.clone()));
                                already.push(candidate);
                                continue;
                            }
                        }
                    }

                    // Otherwise `j.dst` exists before an unfinished copy: NEVER auto-replace when
                    // `approved_target_id` or `expected_src_id` is `None` (6-field legacy journal or
                    // failed 8-field ID probe)! Proceed without reconfirmation ONLY when `j.replace`
                    // was approved AND `j.dst` STILL matches `Some(approved_target_id)`.
                    let target_still_approved = j.replace
                        && jj.expected_src_id.is_some()
                        && jj.approved_target_id.is_some()
                        && *cur_dst_node == jj.approved_target_id;
                    if !target_still_approved {
                        if tracker.ask.is_some() {
                            use std::os::windows::fs::MetadataExt;
                            let c = Conflict {
                                src: j.src.clone(),
                                dst: j.dst.clone(),
                                src_dir: cur_src.0.is_dir(),
                                dst_dir: dst_meta.is_dir(),
                                src_size: cur_src.0.len(),
                                dst_size: dst_meta.file_size(),
                                src_time: cur_src.0.modified().ok(),
                                dst_time: dst_meta.modified().ok(),
                            };
                            to_reconfirm.push((
                                i,
                                c,
                                Job {
                                    replace: false,
                                    expected_src_id: j.expected_src_id,
                                    approved_target_id: *cur_dst_node,
                                    ..j
                                },
                            ));
                        } else if j.replace
                            && (jj.approved_target_id.is_none() || jj.expected_src_id.is_none())
                        {
                            issues.push(ResumeIssue::MissingVerificationIdentity {
                                src: j.src,
                                dst: j.dst,
                                reason: "replace record lacks recorded source or target identity"
                                    .into(),
                            });
                        } else if j.replace {
                            issues.push(ResumeIssue::ApprovedTargetChanged {
                                src: j.src,
                                dst: j.dst,
                            });
                        } else {
                            issues.push(ResumeIssue::DestinationConflict {
                                src: j.src,
                                dst: j.dst,
                            });
                        }
                        continue;
                    }
                } else if j.replace {
                    // If `j.replace` was set on a record lacking `expected_src_id` and `j.dst` has
                    // vanished meanwhile, `to_reconfirm` will not fire — fail closed rather than
                    // copying an unverified source without identity or user reconfirmation!
                    if jj.expected_src_id.is_none() {
                        issues.push(ResumeIssue::MissingVerificationIdentity {
                            src: j.src,
                            dst: j.dst,
                            reason: format!(
                                "replace copy record ({:?}) lacks recorded source identity and target vanished",
                                jj.record_kind
                            ),
                        });
                        continue;
                    }
                    // Verified source whose approved replacement target was removed meanwhile: copy cleanly
                    j.replace = false;
                    j.approved_target_id = None;
                }

                // 3. Stage strictly through an inode-verified operation-owned `.rfpart` partial pinned
                //    by open `HANDLE` across resume validation and staging relocation (`B03-02`), or
                //    leave any foreign/swapped `.rfpart` untouched!
                if let Some((part_path, part_inode)) = verified_owned_part {
                    if copies_restartably(true, j.size, &j.src, &j.dst) {
                        match open_verified_owned_partial_locked(&part_path, part_inode) {
                            Ok(Some(locked)) => {
                                j.resume = true;
                                p.resumed_partials.insert(j.dst.clone(), locked);
                            }
                            Ok(None) => {}
                            Err(e) => {
                                issues.push(ResumeIssue::DestinationAccessError {
                                    path: part_path,
                                    error: format!("owned partial could not be locked exclusively for resume: {e}"),
                                });
                                continue;
                            }
                        }
                    } else {
                        remove_verified_part_by_inode(&part_path, part_inode);
                    }
                }
                p.undo.push((j.src.clone(), j.dst.clone()));
                index.push(i);
                p.jobs.push(j);
            }
        }
    }

    // Reconfirm any new, mutated, or legacy/missing-ID destination conflicts when `tracker.ask` is provided
    if !to_reconfirm.is_empty() {
        let conflicts: Vec<Conflict> = to_reconfirm.iter().map(|(_, c, _)| c.clone()).collect();
        let Some(ask) = &tracker.ask else {
            for (_, c, _) in to_reconfirm {
                issues.push(ResumeIssue::DestinationConflict {
                    src: c.src,
                    dst: c.dst,
                });
            }
            return Err(ResumeError {
                journal: journal.to_path_buf(),
                issues,
            }
            .into());
        };
        let Some(answers) = ask(&conflicts) else {
            // User cancelled at conflict reconfirmation: keep recovery journal and partials untouched!
            return Ok(false);
        };
        for ((orig_ix, c, mut job), ans) in to_reconfirm.into_iter().zip(answers) {
            let verified_owned_part = resolve_verified_owned_partial(&recorded_partials, orig_ix);
            let ans = if ans == Resolve::Replace && c.mismatched() {
                Resolve::KeepBoth
            } else {
                ans
            };
            match ans {
                Resolve::Skip => {}
                Resolve::Replace => {
                    job.replace = true;
                    if job.approved_target_id.is_none() {
                        issues.push(ResumeIssue::MissingVerificationIdentity {
                            src: job.src,
                            dst: job.dst,
                            reason: "reconfirmed replacement target could not be identified".into(),
                        });
                        continue;
                    }
                    if job.op == Op::Copy {
                        if let Some((part_path, part_inode)) = verified_owned_part {
                            if copies_restartably(true, job.size, &job.src, &job.dst) {
                                match open_verified_owned_partial_locked(&part_path, part_inode) {
                                    Ok(Some(locked)) => {
                                        job.resume = true;
                                        p.resumed_partials.insert(job.dst.clone(), locked);
                                    }
                                    Ok(None) => {}
                                    Err(e) => {
                                        issues.push(ResumeIssue::DestinationAccessError {
                                            path: part_path,
                                            error: format!(
                                                "owned partial could not be locked exclusively for resume: {e}"
                                            ),
                                        });
                                        continue;
                                    }
                                }
                            } else {
                                remove_verified_part_by_inode(&part_path, part_inode);
                            }
                        }
                    }
                    p.taken.insert(key(&job.dst));
                    p.undo.push((job.src.clone(), job.dst.clone()));
                    index.push(orig_ix);
                    p.jobs.push(job);
                }
                Resolve::KeepBoth | Resolve::As(_) => {
                    let wanted = match &ans {
                        Resolve::As(name) if plain_name(name) => Some(c.dst.with_file_name(name)),
                        _ => None,
                    };
                    let new_dst = match wanted {
                        Some(w)
                            if !p.taken.contains(&key(&w))
                                && std::fs::symlink_metadata(&w).is_err() =>
                        {
                            w
                        }
                        Some(w) => p.free_name(&w, c.src_dir),
                        None => p.free_name(&c.dst, c.src_dir),
                    };
                    if let Some((part_path, part_inode)) = verified_owned_part {
                        remove_verified_part_by_inode(&part_path, part_inode);
                    }
                    job.dst = new_dst.clone();
                    job.replace = false;
                    job.approved_target_id = None;
                    job.resume = false;
                    p.taken.insert(key(&new_dst));
                    p.undo.push((job.src.clone(), new_dst));
                    index.push(orig_ix);
                    p.jobs.push(job);
                }
            }
        }
    }

    if !l.rename && l.info.kind == Transfer::Move {
        for (src_dir, dst_dir) in &p.new_dirs {
            if !p.src_dirs.contains(src_dir) {
                p.src_dirs.push(src_dir.clone());
            }
            p.src_to_dst_dirs
                .entry(src_dir.clone())
                .or_insert_with(|| dst_dir.clone());
        }
        // Never backfill missing `p.src_dir_ids` from live `dir_identity(src_dir)` at resume time
        // (`AUDIT-B02-02A` / `AUDIT-B02-03B`): if `"SI"` was absent (e.g. a legacy `"S"` record)
        // and the empty source directory was replaced while crashed, stamping the replacement's
        // live ID would delete an unverified folder. Leaving `expected_id: None` causes
        // `remove_verified_dir` to fail closed (`SkippedChangedIdentity`) and retain `.jrn`.
    }

    // If preflight found access errors, mutated sources, or unresolved destination conflicts without
    // an interactive `ask` callback, abort before mutating ambiguous items and retain the journal!
    if !issues.is_empty() {
        return Err(ResumeError {
            journal: journal.to_path_buf(),
            issues,
        }
        .into());
    }

    let resume_tag = journal
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut clean_records = l.records;
    for rc_ix in resolved_ra_indices {
        clean_records.push(vec!["RC".to_string(), rc_ix.to_string()]);
    }
    // a clean journal (no torn tail) to go on recording into
    let w = crate::journal::rewrite(journal, &clean_records)?;
    let shared_w = Arc::new(Mutex::new((w, Instant::now())));
    let weak_w = Arc::downgrade(&shared_w);
    let _sync_guard = crate::shutdown_guard::register_durable_sync_hook(move |budget| {
        let Some(arc) = weak_w.upgrade() else {
            return Ok(());
        };
        let deadline = Instant::now() + budget;
        loop {
            match arc.try_lock() {
                Ok(mut g) => {
                    return g.0.sync().map_err(|e| {
                        format!("resumed fastcopy journal FlushFileBuffers failed: {e}")
                    });
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(
                            "resumed fastcopy journal writer lock busy past shutdown deadline"
                                .to_string(),
                        );
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return Err(
                        "resumed fastcopy journal writer mutex poisoned during shutdown"
                            .to_string(),
                    );
                }
            }
        }
    });
    let jr = Jr {
        w: shared_w,
        path: journal.to_path_buf(),
        _sync_guard,
    };
    tracker.set_verify(l.info.verify);
    let threads = if l.rename {
        4
    } else {
        threads_for(&l.info.sources, &l.info.dest)
    };
    let kind = if l.rename {
        Transfer::Move
    } else {
        l.info.kind
    };
    let out = run_jobs_inner(
        p,
        kind,
        &l.info.sources,
        &l.info.dest,
        &tracker,
        threads,
        Some((&jr, index)),
        already,
        #[cfg(test)]
        stage_hooks,
    );
    let has_engine_failures = !out.failed.is_empty()
        || !out.safety_errors.is_empty()
        || !out.stream_errors.is_empty()
        || !out.journal_errors.is_empty();
    let mut r = finish(kind, &l.info.sources, &l.info.dest, &tracker, out);
    // Retain the journal when any error or partial/failed leftover occurred so recovery data is
    // preserved and the user can safely retry `resume` once the obstacle is resolved.
    match &r {
        Ok(true) if !has_engine_failures => {
            for (cand_paths, _) in recorded_partials.values() {
                for old_part in cand_paths {
                    try_prune_empty_crashed_stage_parent(old_part, &resume_tag);
                }
            }
            for aside_p in &all_recorded_aside_paths {
                try_prune_empty_crashed_stage_parent(aside_p, &resume_tag);
            }
            jr.close();
        }
        _ => {
            if let Err(se) = jr.sync_checked() {
                if r.is_ok() {
                    r = Err(JournalPersistenceError {
                        journal_errors: vec![format!(
                            "failed syncing retained resume journal '{}': {se}",
                            journal.display()
                        )],
                        journal_path: Some(journal.to_path_buf()),
                    }
                    .into());
                }
            }
            attach_retained_journal_path(&mut r, journal.to_path_buf());
        }
    }
    notify_folders(
        l.info.sources.iter().filter_map(|s| s.parent()),
        &l.info.dest,
    );
    r
}

/// Error text for copies that didn't verify (translated by the app).
pub const NOT_VERIFIED: &str = "Doğrulanamayan dosyalar";
/// Shown while copies are read back.
pub const VERIFYING: &str = "Doğrulanıyor…";

fn write_time_within_2s(a_100ns: u64, b_100ns: u64) -> bool {
    const TWO_SECS_100NS: u64 = 20_000_000;
    a_100ns.abs_diff(b_100ns) <= TWO_SECS_100NS
}

/// Verifies `items` according to `mode` and, when `bind_identity` is true (cross-volume moves),
/// binds each verified item to its exact handle-verified [`crate::fastdelete::VerifiedSource`].
fn verify_copied_items(
    items: &[CopiedFile],
    sources: &[PathBuf],
    dest_dir: &Path,
    mode: Verify,
    bind_identity: bool,
    tracker: &Tracker,
) -> (Vec<PathBuf>, Vec<crate::fastdelete::VerifiedSource>) {
    if mode == Verify::Off || items.is_empty() {
        return (Vec::new(), Vec::new());
    }
    if mode == Verify::Full {
        (tracker.on_progress)(1000, 0, Some(VERIFYING.to_string()));
    }
    let next = AtomicUsize::new(0);
    let bad = Mutex::new(Vec::new());
    let good = Mutex::new(Vec::new());
    let threads = items
        .first()
        .map_or(2, |c| threads_for(std::slice::from_ref(&c.src), &c.dst))
        .min(8);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    if tracker.cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { return };
                    let src_root = source_root_for(&item.src, sources);
                    let verified = match mode {
                        Verify::Off => None,
                        Verify::Quick => same_meta(&item.src, &item.dst)
                            .then(|| {
                                let dst_id = crate::fastdelete::file_identity(&item.dst).ok();
                                crate::fastdelete::file_identity(&item.src).ok().map(|id| {
                                    crate::fastdelete::VerifiedSource {
                                        src: item.src.clone(),
                                        dst: item.dst.clone(),
                                        src_root,
                                        dst_root: dest_dir.to_path_buf(),
                                        id,
                                        parent_id: item.src_parent_id,
                                        dst_id,
                                        dst_parent_id: item.dst_parent_id,
                                        omit_wsl_zone_identifier: item.omit_wsl_zone_identifier,
                                    }
                                })
                            })
                            .flatten(),
                        Verify::Full => verify_full_pair(item, &src_root, dest_dir, bind_identity),
                    };
                    match verified {
                        Some(v) => good.lock().unwrap().push((i, v)),
                        None => {
                            log::warn!(
                                "fastcopy: {} does not verify against {}",
                                item.dst.display(),
                                item.src.display()
                            );
                            bad.lock().unwrap().push(item.src.clone());
                        }
                    }
                    if mode == Verify::Full && i % 16 == 0 {
                        (tracker.on_progress)(1000, (i * 1000 / items.len()) as u32, None);
                    }
                }
            });
        }
    });
    let mut good_vec = good.into_inner().unwrap();
    good_vec.sort_by_key(|(i, _)| *i);
    (
        bad.into_inner().unwrap(),
        good_vec.into_iter().map(|(_, v)| v).collect(),
    )
}

fn verify_full_pair(
    item: &CopiedFile,
    src_root: &Path,
    dest_dir: &Path,
    bind_identity: bool,
) -> Option<crate::fastdelete::VerifiedSource> {
    use std::os::windows::fs::OpenOptionsExt;
    const CHUNK: usize = 1 << 20;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;

    if crate::fastdelete::has_reparse_between(src_root, &item.src)
        || (!dest_dir.as_os_str().is_empty()
            && crate::fastdelete::has_reparse_between(dest_dir, &item.dst))
    {
        return None;
    }
    if bind_identity {
        if let Some(parent_path) = item.src.parent() {
            let Some(expected_parent) = item.src_parent_id else {
                return None;
            };
            if crate::fastdelete::dir_identity(parent_path).ok() != Some(expected_parent) {
                return None;
            }
        }
        if let Some(dst_parent) = item.dst.parent() {
            let Some(expected_dst_parent) = item.dst_parent_id else {
                return None;
            };
            if crate::fastdelete::dir_identity(dst_parent).ok() != Some(expected_dst_parent) {
                return None;
            }
        }
    }

    struct Aligned(*mut u8, std::alloc::Layout);
    impl Drop for Aligned {
        fn drop(&mut self) {
            unsafe { std::alloc::dealloc(self.0, self.1) }
        }
    }

    const FILE_SHARE_READ_ONLY: u32 = 0x0000_0001;
    let mut fa = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ_ONLY)
        .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(&item.src)
        .ok()?;
    let mut fb = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ_ONLY)
        .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(&item.dst)
        .ok()?;

    let cur_src_id = crate::fastdelete::file_identity_of_handle(&fa).ok()?;
    let cur_dst_id = crate::fastdelete::file_identity_of_handle(&fb).ok()?;

    if bind_identity {
        let (Some(expected_src), Some(expected_dst)) = (item.src_id, item.dst_id) else {
            return None;
        };
        if cur_src_id != expected_src || cur_dst_id != expected_dst {
            return None;
        }
    }

    if cur_src_id.size != cur_dst_id.size
        || !write_time_within_2s(cur_src_id.write_time, cur_dst_id.write_time)
    {
        return None;
    }

    let layout = std::alloc::Layout::from_size_align(CHUNK, 4096).expect("layout");
    let buf = Aligned(unsafe { std::alloc::alloc(layout) }, layout);
    if buf.0.is_null() {
        return None;
    }
    let bb = unsafe { std::slice::from_raw_parts_mut(buf.0, CHUNK) };
    let mut ba = vec![0u8; CHUNK];
    if !same_readers(&mut fa, &mut fb, &mut ba, bb).unwrap_or(false) {
        return None;
    }

    let src_inode = (
        cur_src_id.volume_serial,
        cur_src_id.file_index_high,
        cur_src_id.file_index_low,
    );
    let dst_inode = (
        cur_dst_id.volume_serial,
        cur_dst_id.file_index_high,
        cur_dst_id.file_index_low,
    );
    if let Err(reason) = crate::fastdelete::verify_matching_named_streams(
        &fa,
        &item.src,
        src_inode,
        &fb,
        &item.dst,
        dst_inode,
        item.omit_wsl_zone_identifier,
    ) {
        log::warn!(
            "fastcopy: named-stream verification failed for '{}' -> '{}': {reason}",
            item.src.display(),
            item.dst.display()
        );
        return None;
    }

    Some(crate::fastdelete::VerifiedSource {
        src: item.src.clone(),
        dst: item.dst.clone(),
        src_root: src_root.to_path_buf(),
        dst_root: dest_dir.to_path_buf(),
        id: cur_src_id,
        parent_id: item.src_parent_id.or_else(|| {
            item.src
                .parent()
                .and_then(|p| crate::fastdelete::dir_identity(p).ok())
        }),
        dst_id: Some(cur_dst_id),
        dst_parent_id: item.dst_parent_id.or_else(|| {
            item.dst
                .parent()
                .and_then(|p| crate::fastdelete::dir_identity(p).ok())
        }),
        omit_wsl_zone_identifier: item.omit_wsl_zone_identifier,
    })
}

/// Sources whose copy doesn't match (test helper preserving slice signature).
#[cfg(test)]
fn check(pairs: &[(PathBuf, PathBuf)], mode: Verify, tracker: &Tracker) -> Vec<PathBuf> {
    let items: Vec<CopiedFile> = pairs
        .iter()
        .map(|(a, b)| CopiedFile {
            src: a.clone(),
            dst: b.clone(),
            src_id: None,
            src_parent_id: None,
            dst_id: None,
            dst_parent_id: None,
            omit_wsl_zone_identifier: DROP_WSL_ZONE.load(Ordering::Relaxed) && on_wsl(b),
        })
        .collect();
    let roots: Vec<PathBuf> = pairs.iter().map(|(a, _)| a.clone()).collect();
    verify_copied_items(&items, &roots, Path::new(""), mode, false, tracker).0
}

/// Same size and modification time (CopyFile2 keeps it; 2 s of slack for FAT/exFAT sticks).
fn same_meta(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    match (ma.modified(), mb.modified()) {
        (Ok(x), Ok(y)) => x
            .duration_since(y)
            .or_else(|_| y.duration_since(x))
            .is_ok_and(|d| d <= Duration::from_secs(2)),
        _ => false,
    }
}

fn same_readers(
    fa: &mut impl std::io::Read,
    fb: &mut impl std::io::Read,
    ba: &mut [u8],
    bb: &mut [u8],
) -> std::io::Result<bool> {
    loop {
        let n = fb.read(bb)?;
        if n == 0 {
            return Ok(fa.read(&mut ba[..1])? == 0);
        }
        let mut m = 0;
        while m < n {
            let k = fa.read(&mut ba[m..n])?;
            if k == 0 {
                return Ok(false);
            }
            m += k;
        }
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
    }
}

/// `inner` is `outer` or inside it, comparing like Windows does (case-insensitive, either
/// separator).
fn inside(inner: &Path, outer: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    let (i, o) = (norm(inner), norm(outer));
    i == o
        || i.strip_prefix(&o)
            .is_some_and(|rest| rest.starts_with('\\'))
}

/// Same drive letter or same `\\server\share`: a move there is a rename.
fn same_volume(a: &Path, b: &Path) -> bool {
    use std::path::Component;
    let root = |p: &Path| match p.components().next() {
        Some(Component::Prefix(x)) => Some(x.as_os_str().to_string_lossy().to_lowercase()),
        _ => None,
    };
    root(a).is_some() && root(a) == root(b)
}

/// The kinds chosen by hand for drives (Settings › Advanced), by volume key ("E:"): they win over what Windows reports.
static DISK_OVERRIDES: std::sync::RwLock<Vec<(String, crate::drives::DiskKind)>> =
    std::sync::RwLock::new(Vec::new());

/// Sets the hand-chosen disk kinds (the app, before each transfer).
pub fn set_disk_overrides(list: Vec<(String, crate::drives::DiskKind)>) {
    *DISK_OVERRIDES.write().unwrap_or_else(|e| e.into_inner()) = list;
}

/// The kind of disk the engine sizes its work for at `p`: the one chosen by hand, or what Windows reports.
pub fn kind_for(p: &Path) -> crate::drives::DiskKind {
    let key = volume_key(p);
    let chosen = DISK_OVERRIDES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(&key))
        .map(|(_, kind)| *kind);
    chosen.unwrap_or_else(|| crate::drives::disk_kind(p))
}

/// How many files at once on a kind of disk, with `cores` processor threads. A spinning disk takes one (two make its head jump
/// between them); removable media, network shares and unknown disks two; a SATA SSD up to 8; an NVMe SSD up to 16. A DRAM-less NVMe
/// drive takes as many as one with DRAM: measured with 10,000 small files on one (WD Blue SN5000), 16 at once was fastest (4.1 s,
/// 8 at once 5.7 s, 4 at once 9.5 s).
pub fn threads_for_kind(kind: crate::drives::DiskKind, cores: usize) -> usize {
    use crate::drives::DiskKind::*;
    match kind {
        Hdd | UsbStick => 1,
        Network | Unknown => 2,
        SataSsd => cores.clamp(4, 8),
        NvmeSsd | DramlessSsd => cores.clamp(4, 16),
    }
}

/// Parallel copies pay off on SSDs. A spinning disk on either side copies ONE file at a time: two at once already make its head
/// jump between them, and the copy turns from sequential into random reads (issue 679: an HDD and an HDD-backed NAS were much slower
/// than Explorer). So does a USB disk that does not say what it is (most likely a spinning one in an enclosure). Network shares
/// (whose disks we can't ask about) and USB sticks take two.
fn threads_for(sources: &[PathBuf], dest: &Path) -> usize {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let paths = sources
        .iter()
        .map(PathBuf::as_path)
        .chain(std::iter::once(dest));
    // the fewest any side allows; once per drive or share (5,000 files selected in one folder asked the same disk 5,000 times,
    // each a volume open and a query, before the first byte)
    let mut most = cores.clamp(4, 16);
    let mut seen = std::collections::HashSet::new();
    for p in paths {
        if !seen.insert(volume_key(p)) {
            continue;
        }
        most = most.min(threads_for_kind(kind_for(p), cores));
    }
    most
}

/// The drive (`C:`) or share (`\\server\share`) a path is on, to ask about each once.
fn volume_key(p: &Path) -> String {
    let s = p.to_string_lossy();
    let s = s
        .strip_prefix(r"\\?\UNC\")
        .map(|r| format!(r"\\{r}"))
        .unwrap_or_else(|| s.strip_prefix(r"\\?\").unwrap_or(&s).to_string());
    if s.len() >= 2 && s.as_bytes()[1] == b':' {
        return s[..2].to_ascii_uppercase();
    }
    if let Some(rest) = s.strip_prefix(r"\\") {
        let mut parts = rest.split('\\');
        return format!(
            r"\\{}\{}",
            parts.next().unwrap_or(""),
            parts.next().unwrap_or("")
        )
        .to_lowercase();
    }
    s
}

/// Whether `p` is on a local or network file system path we can copy into directly (not a
/// shell namespace, library, phone, …).
fn local_fs(p: &Path) -> bool {
    let s = p.to_string_lossy();
    (s.len() >= 3 && s.as_bytes()[1] == b':') || s.starts_with(r"\\") && !s.starts_with(r"\\?\")
}

#[cfg(test)]
mod leftover_tests {
    use super::*;

    #[test]
    fn the_shells_leftovers_report_on_the_operations_card_and_obey_its_pause() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = seen.clone();
        let main = Arc::new(Tracker::new(
            Box::new(move |t, d, n| s.lock().unwrap().push((t, d, n))),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ));
        let t = leftover_tracker(&main);
        (t.on_progress)(10, 4, Some("big.iso".into()));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(10, 4, Some("big.iso".to_string()))]
        );
        main.paused.store(true, Ordering::Relaxed);
        assert!(
            t.paused.load(Ordering::Relaxed),
            "the card's Pause holds the shell's part"
        );
        main.cancel.store(true, Ordering::Relaxed);
        assert!(t.cancel.load(Ordering::Relaxed));
        t.results.lock().unwrap().push(("a".into(), "b".into()));
        assert!(
            main.results.lock().unwrap().is_empty(),
            "its results stay its own"
        );
    }
}

#[cfg(test)]
mod tests {

    /// Issue 938: Windows uses the faster plain copy when either end is on SMB.
    #[test]
    fn only_big_journaled_copies_between_local_paths_are_restartable() {
        use std::path::Path;
        let big = super::RESTARTABLE_MIN;
        let local = std::env::temp_dir().join("big.bin");
        assert!(super::copies_restartably(true, big, &local, &local));
        assert!(
            !super::copies_restartably(true, big - 1, &local, &local),
            "under 2 GB: plain"
        );
        assert!(
            !super::copies_restartably(false, big, &local, &local),
            "no journal: plain"
        );
        for network in [
            Path::new(r"\\server\share\big.bin"),
            Path::new(r"\\?\UNC\server\share\big.bin"),
        ] {
            assert!(!super::copies_restartably(true, big, network, &local));
            assert!(!super::copies_restartably(true, big, &local, network));
        }
    }

    /// Issue 608: while a file is copied it can't be deleted or renamed away, and can still be read and copied.
    #[test]
    fn a_file_being_copied_cannot_be_deleted() {
        let dir = std::env::temp_dir().join(format!("rf-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.bin");
        std::fs::write(&src, vec![7u8; 4096]).unwrap();
        let held = hold_source(&src).expect("held");
        assert_eq!(
            std::fs::remove_file(&src).unwrap_err().raw_os_error(),
            Some(32),
            "in use"
        );
        assert!(std::fs::rename(&src, dir.join("b.bin")).is_err());
        assert_eq!(std::fs::read(&src).unwrap().len(), 4096);
        let (s, d) = (long_path(&src), long_path(&dir.join("c.bin")));
        unsafe { CopyFile2(PCWSTR(s.as_ptr()), PCWSTR(d.as_ptr()), None) }.unwrap();
        drop(held);
        std::fs::remove_file(&src).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn each_kind_of_disk_gets_its_number_of_files_at_once() {
        use crate::drives::DiskKind::*;
        assert_eq!(super::threads_for_kind(Hdd, 32), 1);
        assert_eq!(super::threads_for_kind(UsbStick, 32), 1);
        assert_eq!(super::threads_for_kind(Network, 32), 2);
        assert_eq!(super::threads_for_kind(SataSsd, 32), 8);
        assert_eq!(super::threads_for_kind(NvmeSsd, 32), 16);
        assert_eq!(super::threads_for_kind(DramlessSsd, 2), 4);
        // a kind chosen by hand wins over what Windows says
        super::set_disk_overrides(vec![("Q:".into(), Hdd)]);
        assert_eq!(super::kind_for(std::path::Path::new(r"q:\x\y")), Hdd);
        super::set_disk_overrides(Vec::new());
    }

    #[test]
    fn volume_keys_group_by_drive_and_share() {
        use super::volume_key;
        use std::path::Path;
        assert_eq!(volume_key(Path::new(r"c:\a\b.txt")), "C:");
        assert_eq!(volume_key(Path::new(r"\\?\C:\uzun\yol")), "C:");
        assert_eq!(
            volume_key(Path::new(r"\\NAS\Paylaşım\x")),
            r"\\nas\paylaşım"
        );
        assert_eq!(
            volume_key(Path::new(r"\\?\UNC\nas\paylaşım\y")),
            r"\\nas\paylaşım"
        );
    }

    use super::*;

    #[test]
    fn wsl_paths_and_their_download_mark_files() {
        assert!(on_wsl(Path::new(r"\\wsl.localhost\Ubuntu\home\me\a.jpg")));
        assert!(on_wsl(Path::new(r"\\WSL$\Ubuntu\tmp")));
        assert!(on_wsl(Path::new(r"\\?\UNC\wsl.localhost\Debian\x")));
        assert!(!on_wsl(Path::new(r"C:\wsl.localhost\x")));
        assert!(!on_wsl(Path::new(r"\\nas\wsl.localhost")));
        let [a, b] = wsl_zone_files(Path::new(r"\\wsl.localhost\Ubuntu\a.jpg"));
        assert_eq!(
            a,
            Path::new(r"\\wsl.localhost\Ubuntu\a.jpg:Zone.Identifier")
        );
        assert_eq!(
            b.to_string_lossy(),
            "\\\\wsl.localhost\\Ubuntu\\a.jpg\u{F03A}Zone.Identifier"
        );
    }

    /// The same file by two spellings is one file; two files are two.
    #[test]
    fn same_file_through_another_path() {
        let dir = std::env::temp_dir().join(format!("rf-samefile-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        std::fs::write(&a, "x").unwrap();
        std::fs::write(&b, "x").unwrap();
        assert!(same_file(&a, &dir.join("sub").join("..").join("A.TXT")));
        assert!(same_file(&dir, &dir.join("sub").join("..")));
        assert!(!same_file(&a, &b));
        assert!(!same_file(&a, &dir.join("missing")));
        let _ = std::fs::remove_dir_all(&dir);
    }
    use std::sync::atomic::AtomicBool;

    fn tracker() -> Tracker {
        Tracker::new(Box::new(|_, _, _| {}), Arc::new(AtomicBool::new(false)))
    }

    /// A copy cut off half-way (some files finished and recorded, one partial at its real name,
    /// a replace whose temporary copy was left behind), then resumed: the result is the same as
    /// an uncut copy, nothing is asked again, the user's "replace" answer still holds, and the
    /// journal is gone.
    #[test]
    fn resume_after_a_crash() {
        let b = base("resume");
        let src = b.join("kaynak");
        tree(&src);
        let dst = b.join("hedef");
        std::fs::create_dir_all(dst.join("kaynak")).unwrap();
        // an older file the user chose to replace
        std::fs::write(dst.join("kaynak/kök.txt"), b"eski").unwrap();
        set_journal_dir(std::env::temp_dir().join("rf-journals-test"));
        let t = answering(Resolve::Replace);
        let mut p = plan(std::slice::from_ref(&src), &dst, false);
        let list: Vec<Conflict> = p.conflicts.iter().map(|c| c.0.clone()).collect();
        p.resolve(&vec![Resolve::Replace; list.len()]);
        p.jobs = order(std::mem::take(&mut p.jobs));
        let jr = journal_start(
            Transfer::Copy,
            false,
            Verify::Full,
            std::slice::from_ref(&src),
            &dst,
            &p,
        )
        .expect("journal");
        for d in &p.dirs {
            let _ = std::fs::create_dir(d);
        }
        // the "crash": a third of the files done (most recorded), one partial, one torn temp
        let tag = jr.path.file_stem().unwrap().to_string_lossy().into_owned();
        let ix_map: Vec<usize> = (0..p.jobs.len()).collect();
        let run = Run {
            tracker: &t,
            tag: tag.clone(),
            is_move: false,
            dest_root: dst.clone(),
            src_roots: vec![src.clone()],
            restartable: true,
            journal_ctx: Some((&jr, ix_map.as_slice())),
            resumed_partials: Default::default(),
            stage_dirs: Default::default(),
            stage_hooks: None,
            total: 1,
            done: AtomicU64::new(0),
            cancel: AtomicI32::new(0),
            clock: Mutex::new((Instant::now(), 0)),
            last_report: Mutex::new(Instant::now()),
        };
        let n = p.jobs.len();
        for (i, j) in p.jobs.iter().enumerate().take(n / 3) {
            if j.replace {
                continue;
            }
            run_job(j, i, &run).unwrap();
            if i % 4 != 0 {
                jr.done(i); // every 4th finished file's record is lost
            }
        }
        let partial_ix = n / 3;
        let partial = p.jobs[partial_ix].clone();
        let (p1_path, p1_inode) = allocate_owned_part(&partial.dst, &tag).unwrap();
        jr.record_partial(partial_ix, &p1_path, p1_inode);
        std::fs::write(&p1_path, b"yarim").unwrap();
        let (rep_ix, rep_job) = p
            .jobs
            .iter()
            .enumerate()
            .find(|(_, j)| j.replace)
            .expect("the replace job");
        let (p2_path, p2_inode) = allocate_owned_part(&rep_job.dst, &tag).unwrap();
        jr.record_partial(rep_ix, &p2_path, p2_inode);
        std::fs::write(&p2_path, b"yarim").unwrap();
        jr.sync();
        let journal = jr.path.clone();
        drop(run);
        drop(jr); // the process dies: the journal stays
        let found = interrupted()
            .into_iter()
            .find(|i| i.journal == journal)
            .expect("the cut job is found");
        assert_eq!(found.dest, dst);
        assert!(found.done > 0 && found.done < found.files);
        // resume: nothing is asked (an `ask` that panics proves it)
        let mut t2 = tracker();
        t2.ask = Some(Box::new(|_| panic!("resume must not ask")));
        assert!(resume(&journal, Arc::new(t2)).unwrap());
        same(&src, &dst.join("kaynak"));
        assert!(
            !journal.exists(),
            "the journal is removed once the job is done"
        );
        let leftovers = std::fs::read_dir(dst.join("kaynak"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".rfpart"))
            .count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(&b);
    }

    fn answering(r: Resolve) -> Tracker {
        let mut t = tracker();
        t.ask = Some(Box::new(move |c| Some(vec![r.clone(); c.len()])));
        t
    }

    #[test]
    fn copy_as_keeps_the_one_there_and_names_the_arriving_one() {
        let b = base("copyas");
        let (src, dst) = (b.join("src"), b.join("dst"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.txt"), b"yeni").unwrap();
        std::fs::write(dst.join("a.txt"), b"eski").unwrap();
        std::fs::write(dst.join("taken.txt"), b"var").unwrap();
        let one = || vec![src.join("a.txt")];
        transfer(
            Transfer::Copy,
            &one(),
            &dst,
            Arc::new(answering(Resolve::As("b.txt".into()))),
        )
        .unwrap();
        assert_eq!(std::fs::read(dst.join("b.txt")).unwrap(), b"yeni");
        assert_eq!(
            std::fs::read(dst.join("a.txt")).unwrap(),
            b"eski",
            "the one there is kept"
        );
        // a name taken meanwhile: numbered from it, never replaced
        transfer(
            Transfer::Copy,
            &one(),
            &dst,
            Arc::new(answering(Resolve::As("taken.txt".into()))),
        )
        .unwrap();
        assert_eq!(std::fs::read(dst.join("taken.txt")).unwrap(), b"var");
        assert_eq!(std::fs::read(dst.join("taken (2).txt")).unwrap(), b"yeni");
        // not a plain name: it cannot leave the folder; numbered as "keep both"
        transfer(
            Transfer::Copy,
            &one(),
            &dst,
            Arc::new(answering(Resolve::As(r"..\out.txt".into()))),
        )
        .unwrap();
        assert!(!b.join("out.txt").exists());
        assert_eq!(std::fs::read(dst.join("a (2).txt")).unwrap(), b"yeni");
        let _ = std::fs::remove_dir_all(&b);
    }

    fn base(name: &str) -> PathBuf {
        let b = std::env::temp_dir().join(format!("rf-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&b);
        std::fs::create_dir_all(&b).unwrap();
        b
    }

    fn tree(root: &Path) {
        let _ = std::fs::remove_dir_all(root);
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::create_dir_all(root.join("boş klasör")).unwrap();
        std::fs::write(root.join("kök.txt"), b"merhaba").unwrap();
        std::fs::write(root.join("a/boş.dat"), b"").unwrap();
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i * 31 % 251) as u8).collect();
        std::fs::write(root.join("a/b/büyük.bin"), &big).unwrap();
        for i in 0..300 {
            std::fs::write(
                root.join(format!("a/b/c/f{i}.txt")),
                format!("dosya {i}").repeat(i + 1),
            )
            .unwrap();
        }
    }

    fn same(a: &Path, b: &Path) {
        let ma = std::fs::metadata(a).unwrap();
        let mb = std::fs::metadata(b).unwrap();
        assert_eq!(ma.is_dir(), mb.is_dir(), "{}", b.display());
        if ma.is_dir() {
            let mut na: Vec<_> = std::fs::read_dir(a)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            let mut nb: Vec<_> = std::fs::read_dir(b)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            na.sort();
            nb.sort();
            assert_eq!(na, nb, "{}", b.display());
            for n in na {
                same(&a.join(&n), &b.join(&n));
            }
        } else {
            assert_eq!(
                std::fs::read(a).unwrap(),
                std::fs::read(b).unwrap(),
                "{}",
                b.display()
            );
            assert_eq!(
                ma.modified().unwrap(),
                mb.modified().unwrap(),
                "{}",
                b.display()
            );
        }
    }

    fn same_bytes_tree(a: &Path, b: &Path) {
        let mut stack = vec![(a.to_path_buf(), b.to_path_buf())];
        while let Some((x, y)) = stack.pop() {
            for e in std::fs::read_dir(&x).unwrap() {
                let e = e.unwrap();
                let (p, q) = (e.path(), y.join(e.file_name()));
                if p.is_dir() {
                    stack.push((p, q));
                } else {
                    assert_eq!(
                        std::fs::read(&p).unwrap(),
                        std::fs::read(&q).unwrap(),
                        "{}",
                        q.display()
                    );
                }
            }
        }
    }

    #[test]
    fn copies_a_tree_exactly() {
        let base = base("fastcopy");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        tree(&src);
        std::fs::create_dir_all(&dst).unwrap();
        let t = tracker();
        let out = copy(&[src.clone(), src.join("kök.txt")], &dst, &t, 8);
        assert!(out.whole.is_empty() && out.failed.is_empty());
        assert_eq!(out.undo.len(), 2);
        same(&src, &dst.join("kaynak"));
        same(&src.join("kök.txt"), &dst.join("kök.txt"));
        // again into the same place, nobody asked: the folder merges, every file gets a twin
        let out = copy(&[src.clone()], &dst, &t, 8);
        assert!(out.whole.is_empty());
        assert!(dst.join("kaynak/kök (2).txt").exists());
        assert!(dst.join("kaynak/a/b/c/f7 (2).txt").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The byte counts the interface turns into a speed: all of them by the end, never more than the total.
    #[test]
    fn the_tracker_ends_with_every_byte_counted() {
        let base = base("fastcopy-bytes");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.bin"), vec![7u8; 300_000]).unwrap();
        std::fs::write(src.join("b.bin"), vec![9u8; 120_000]).unwrap();
        let t = tracker();
        assert_eq!(t.bytes.get(), (0, 0), "nothing is counted before a report");
        let out = copy(&[src.join("a.bin"), src.join("b.bin")], &dst, &t, 2);
        assert!(out.whole.is_empty() && out.failed.is_empty());
        assert_eq!(t.bytes.get(), (420_000, 420_000));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The whole transfer, not only the copy stage: when our byte counting is over the counter
    /// is cleared so the interface goes on with the units of what follows.
    #[test]
    fn the_byte_count_is_cleared_when_the_copy_stage_is_over() {
        let base = base("fastcopy-bytes-end");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.bin"), vec![7u8; 200_000]).unwrap();
        let t = Arc::new(tracker());
        let ok = transfer(Transfer::Copy, &[src.join("a.bin")], &dst, t.clone()).unwrap();
        assert!(ok);
        assert!(dst.join("a.bin").exists());
        assert_eq!(t.bytes.get(), (0, 0));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn conflicts_replace_skip_keep_both() {
        let base = base("conflicts");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(src.join("alt")).unwrap();
        std::fs::create_dir_all(dst.join("kaynak/alt")).unwrap();
        std::fs::write(src.join("alt/aynı.txt"), b"yeni").unwrap();
        std::fs::write(src.join("alt/yeni.txt"), b"sadece kaynakta").unwrap();
        std::fs::write(dst.join("kaynak/alt/aynı.txt"), b"eski").unwrap();
        std::fs::write(
            dst.join("kaynak/alt/sadece hedefte.txt"),
            "kalır".as_bytes(),
        )
        .unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        // skip: the old file stays, the new one arrives, the merge keeps the rest
        let mut t = tracker();
        let a2 = asked.clone();
        t.ask = Some(Box::new(move |c| {
            a2.lock().unwrap().extend(c.iter().map(|c| c.dst.clone()));
            Some(vec![Resolve::Skip; c.len()])
        }));
        transfer(Transfer::Copy, &[src.clone()], &dst, Arc::new(t)).unwrap();
        assert_eq!(
            *asked.lock().unwrap(),
            vec![dst.join("kaynak/alt/aynı.txt")],
            "only the clashing file is asked"
        );
        assert_eq!(
            std::fs::read(dst.join("kaynak/alt/aynı.txt")).unwrap(),
            b"eski"
        );
        assert_eq!(
            std::fs::read(dst.join("kaynak/alt/yeni.txt")).unwrap(),
            b"sadece kaynakta"
        );
        assert!(dst.join("kaynak/alt/sadece hedefte.txt").exists());
        // keep both
        transfer(
            Transfer::Copy,
            &[src.clone()],
            &dst,
            Arc::new(answering(Resolve::KeepBoth)),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(dst.join("kaynak/alt/aynı (2).txt")).unwrap(),
            b"yeni"
        );
        assert_eq!(
            std::fs::read(dst.join("kaynak/alt/aynı.txt")).unwrap(),
            b"eski"
        );
        // replace (a read-only target included), no temporary file left behind
        let target = dst.join("kaynak/alt/aynı.txt");
        let mut perm = std::fs::metadata(&target).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&target, perm).unwrap();
        transfer(
            Transfer::Copy,
            &[src.clone()],
            &dst,
            Arc::new(answering(Resolve::Replace)),
        )
        .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"yeni");
        let leftovers = std::fs::read_dir(dst.join("kaynak/alt"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".rfpart"))
            .count();
        assert_eq!(leftovers, 0);
        // cancel at the question: nothing written
        let mut t = tracker();
        t.ask = Some(Box::new(|_| None));
        std::fs::write(src.join("alt/başka.txt"), b"x").unwrap();
        assert!(!transfer(Transfer::Copy, &[src.clone()], &dst, Arc::new(t)).unwrap());
        assert!(!dst.join("kaynak/alt/başka.txt").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn keep_both_never_takes_a_planned_name() {
        let base = base("freename");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        // "a (2).txt" is copied in this same run; the clashing "a.txt" must become "a (3).txt"
        std::fs::write(src.join("a.txt"), b"yeni a").unwrap();
        std::fs::write(src.join("a (2).txt"), b"kaynaktaki a (2)").unwrap();
        std::fs::write(dst.join("a.txt"), b"eski a").unwrap();
        transfer(
            Transfer::Copy,
            &[src.join("a.txt"), src.join("a (2).txt")],
            &dst,
            Arc::new(answering(Resolve::KeepBoth)),
        )
        .unwrap();
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"eski a");
        assert_eq!(
            std::fs::read(dst.join("a (2).txt")).unwrap(),
            b"kaynaktaki a (2)"
        );
        assert_eq!(std::fs::read(dst.join("a (3).txt")).unwrap(), b"yeni a");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue 2190: two sources with one name into a folder that already has it. "Replace" to
    /// both must not plan two writes onto one destination (the second would overwrite the first).
    #[test]
    fn two_sources_of_one_name_are_not_planned_onto_one_destination() {
        let base = base("twonames-plan");
        let (a, b, dst) = (base.join("a"), base.join("b"), base.join("hedef"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(a.join("rapor.txt"), b"birinci").unwrap();
        std::fs::write(b.join("rapor.txt"), b"ikinci").unwrap();
        std::fs::write(dst.join("rapor.txt"), b"eski").unwrap();
        let mut p = plan(&[a.join("rapor.txt"), b.join("rapor.txt")], &dst, false);
        let n = p.conflicts.len();
        assert_eq!(n, 2, "both sources clash with the file there");
        p.resolve(&vec![Resolve::Replace; n]);
        let mut dsts: Vec<PathBuf> = p.jobs.iter().map(|j| j.dst.clone()).collect();
        dsts.sort();
        dsts.dedup();
        assert_eq!(
            dsts.len(),
            2,
            "one destination per source: {:?}",
            p.jobs.iter().map(|j| &j.dst).collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue 2190: on a move, "Replace" twice used to leave one file and delete both sources.
    #[test]
    fn a_move_replacing_two_sources_of_one_name_keeps_both() {
        let base = base("twonames-move");
        let (a, b, dst) = (base.join("a"), base.join("b"), base.join("hedef"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let (x, y) = (a.join("rapor.txt"), b.join("rapor.txt"));
        std::fs::write(&x, b"birinci").unwrap();
        std::fs::write(&y, b"ikinci").unwrap();
        std::fs::write(dst.join("rapor.txt"), b"eski").unwrap();
        assert!(
            transfer(
                Transfer::Move,
                &[x.clone(), y.clone()],
                &dst,
                Arc::new(answering(Resolve::Replace))
            )
            .unwrap()
        );
        assert!(!x.exists() && !y.exists(), "both sources moved");
        assert_eq!(std::fs::read(dst.join("rapor.txt")).unwrap(), b"birinci");
        assert_eq!(std::fs::read(dst.join("rapor (2).txt")).unwrap(), b"ikinci");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn moves_on_one_volume_rename_and_merge() {
        let base = base("rename");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        tree(&src);
        std::fs::create_dir_all(dst.join("kaynak/a")).unwrap();
        std::fs::write(dst.join("kaynak/kök.txt"), b"eski").unwrap();
        std::fs::write(dst.join("kaynak/a/hedefte.txt"), "kalır".as_bytes()).unwrap();
        let t = Arc::new(answering(Resolve::Skip));
        assert!(transfer(Transfer::Move, &[src.clone()], &dst, t.clone()).unwrap());
        // merged: the clash skipped (stays in the source), the rest moved
        assert_eq!(std::fs::read(dst.join("kaynak/kök.txt")).unwrap(), b"eski");
        assert_eq!(std::fs::read(src.join("kök.txt")).unwrap(), b"merhaba");
        assert!(dst.join("kaynak/a/b/c/f299.txt").exists());
        assert!(dst.join("kaynak/a/hedefte.txt").exists());
        assert!(!src.join("a").exists(), "emptied folders go");
        assert!(src.exists(), "the source keeps the skipped file");
        // undo pairs name what was moved, never the merged folder itself
        let res = t.results.lock().unwrap().clone();
        assert!(
            !res.iter().any(|(_, d)| *d == dst.join("kaynak")),
            "{res:?}"
        );
        // a plain rename of a whole folder
        let lone = base.join("tek");
        std::fs::create_dir_all(lone.join("iç")).unwrap();
        assert!(transfer(Transfer::Move, &[lone.clone()], &dst, Arc::new(tracker())).unwrap());
        assert!(!lone.exists() && dst.join("tek/iç").is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn undo_moves_back_into_a_folder_the_merge_removed() {
        // issue 1632: a merge move deletes the emptied source folder; Undo then moves the files back into a folder that is gone
        let base = base("undo-merge");
        let (gone, dst) = (base.join("kaynak").join("Fotoğraflar"), base.join("hedef"));
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("resim.jpg"), b"jpg").unwrap();
        assert!(
            transfer(
                Transfer::Move,
                &[dst.join("resim.jpg")],
                &gone,
                Arc::new(tracker())
            )
            .unwrap()
        );
        assert_eq!(std::fs::read(gone.join("resim.jpg")).unwrap(), b"jpg");
        assert!(!dst.join("resim.jpg").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn move_deletes_sources_only_after_everything_arrived() {
        let base = base("fastmove");
        let (src, keep, dst) = (
            base.join("kaynak"),
            base.join("kopya-referans"),
            base.join("hedef"),
        );
        tree(&src);
        tree(&keep);
        std::fs::create_dir_all(&dst).unwrap();
        let lone = base.join("tek dosya.txt");
        std::fs::write(&lone, b"tek").unwrap();
        // the cross-volume path, exercised on one volume
        let t = Arc::new(tracker());
        let (out, jr) = execute(
            Transfer::Move,
            &[src.clone(), lone.clone()],
            &dst,
            &t,
            8,
            false,
        );
        assert!(finish(Transfer::Move, &[src.clone(), lone.clone()], &dst, &t, out).unwrap());
        if let Some(j) = jr {
            j.close();
        }
        assert!(!src.exists() && !lone.exists(), "sources removed");
        same_bytes_tree(&keep, &dst.join("kaynak"));
        assert_eq!(std::fs::read(dst.join("tek dosya.txt")).unwrap(), b"tek");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_catches_a_changed_copy() {
        let base = base("verify");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        tree(&src);
        std::fs::create_dir_all(&dst).unwrap();
        let t = tracker();
        t.set_verify(Verify::Full);
        assert!(
            transfer(Transfer::Copy, &[src.clone()], &dst, Arc::new(t)).unwrap(),
            "a clean copy verifies"
        );
        let pairs = vec![(src.join("a/b/büyük.bin"), dst.join("kaynak/a/b/büyük.bin"))];
        assert!(check(&pairs, Verify::Full, &tracker()).is_empty());
        // flip one byte in the middle, keep size and time
        let f = dst.join("kaynak/a/b/büyük.bin");
        let time = std::fs::metadata(&f).unwrap().modified().unwrap();
        let mut bytes = std::fs::read(&f).unwrap();
        bytes[1_500_000] ^= 0xFF;
        std::fs::write(&f, &bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(time)
            .unwrap();
        assert!(
            check(&pairs, Verify::Quick, &tracker()).is_empty(),
            "size and time still match"
        );
        assert_eq!(
            check(&pairs, Verify::Full, &tracker()),
            vec![src.join("a/b/büyük.bin")]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pause_holds_and_speed_limit_slows() {
        let base = base("pause");
        let src = base.join("kaynak");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(base.join("hedef")).unwrap();
        std::fs::write(src.join("2mb.bin"), vec![1u8; 2 << 20]).unwrap();
        // 4 MB/s limit: 2 MB take ~0.5 s
        let t = tracker();
        t.limit.store(4 << 20, Ordering::Relaxed);
        let start = Instant::now();
        copy(&[src.join("2mb.bin")], &base.join("hedef"), &t, 2);
        assert!(
            start.elapsed() >= Duration::from_millis(350),
            "{:?}",
            start.elapsed()
        );
        // paused: nothing happens until resumed
        let t = Arc::new(tracker());
        t.paused.store(true, Ordering::Relaxed);
        let t2 = t.clone();
        let (s2, d2) = (src.clone(), base.join("hedef2"));
        std::fs::create_dir_all(&d2).unwrap();
        let h = std::thread::spawn(move || copy(&[s2.join("2mb.bin")], &d2, &t2, 2).undo.len());
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            !base.join("hedef2/2mb.bin").exists(),
            "nothing copied while paused"
        );
        t.paused.store(false, Ordering::Relaxed);
        assert_eq!(h.join().unwrap(), 1);
        assert!(base.join("hedef2/2mb.bin").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn order_spreads_small_files_over_folders() {
        let j = |d: &str, f: &str, size: u64| Job {
            src: PathBuf::from(format!("s/{d}/{f}")),
            dst: PathBuf::from(format!("d/{d}/{f}")),
            size,
            op: Op::Copy,
            replace: false,
            resume: false,
            expected_src_id: None,
            approved_target_id: None,
        };
        let jobs = vec![
            j("a", "1", 10),
            j("a", "2", 10),
            j("a", "3", 10),
            j("b", "1", 10),
            j("b", "2", 10),
            j("c", "big", 100 << 20),
        ];
        let order: Vec<String> = order(jobs)
            .iter()
            .map(|j| j.dst.to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(
            order,
            ["d/c/big", "d/a/1", "d/b/1", "d/a/2", "d/b/2", "d/a/3"]
        );
    }

    #[test]
    fn inside_is_case_insensitive() {
        assert!(inside(Path::new(r"c:\a\alt"), Path::new(r"C:\A")));
        assert!(inside(Path::new(r"C:\A"), Path::new(r"c:/a/")));
        assert!(!inside(Path::new(r"C:\ab"), Path::new(r"C:\a")));
    }

    #[test]
    fn volumes_and_self_nesting() {
        assert!(same_volume(Path::new(r"C:\a"), Path::new(r"c:\b\c")));
        assert!(!same_volume(Path::new(r"C:\a"), Path::new(r"D:\a")));
        assert!(same_volume(
            Path::new(r"\\nas\paylaşım\a"),
            Path::new(r"\\NAS\paylaşım\b")
        ));
        assert!(!same_volume(
            Path::new(r"\\nas\a\x"),
            Path::new(r"\\nas\b\x")
        ));
        // a folder into its own subfolder is left to the shell (which refuses it)
        let base = base("fastnest");
        std::fs::create_dir_all(base.join("a/alt")).unwrap();
        let t = tracker();
        let out = copy(&[base.join("a")], &base.join("a/alt"), &t, 2);
        assert!(out.undo.is_empty() && out.whole == vec![base.join("a")]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cancel_stops_without_partial_files() {
        let base = base("fastcopy-c");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        tree(&src);
        std::fs::create_dir_all(&dst).unwrap();
        let t = tracker();
        t.cancel.store(true, Ordering::Relaxed);
        let _ = copy(&[src.clone()], &dst, &t, 4);
        // whatever exists is complete: no file differs from its source
        let mut stack = vec![dst.join("kaynak")];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p.strip_prefix(dst.join("kaynak")).unwrap();
                    assert_eq!(
                        std::fs::read(&p).unwrap(),
                        std::fs::read(src.join(rel)).unwrap()
                    );
                }
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Our engine has done its part; what it could not do goes to the shell's engine, and with no shell that is refused. The user must
    /// then be told what is true: the rest WAS done.
    fn done_by_us(base: &Path) -> (PathBuf, PathBuf, Outcome) {
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(src.join("tree")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("done.txt"), b"copied by our engine").unwrap();
        std::fs::write(
            src.join("locked.txt"),
            b"our engine could not copy this one",
        )
        .unwrap();
        std::fs::copy(src.join("done.txt"), dst.join("done.txt")).unwrap();
        let pair = (src.join("done.txt"), dst.join("done.txt"));
        let copied_item = CopiedFile::capture_existing(pair.0.clone(), pair.1.clone());
        let out = Outcome {
            undo: vec![pair],
            failed: vec![(src.join("locked.txt"), dst.clone())],
            whole: vec![src.join("tree")],
            copied: vec![copied_item],
            src_dirs: Vec::new(),
            cancelled: false,
            ..Default::default()
        };
        (src, dst, out)
    }

    #[test]
    fn a_copy_whose_leftovers_need_a_missing_shell_says_how_many_are_left_and_not_that_nothing_changed()
     {
        let base = base("fastcopy-noshell-copy");
        let (src, dst, out) = done_by_us(&base);
        let t = Arc::new(tracker());
        let sources = [
            src.join("done.txt"),
            src.join("locked.txt"),
            src.join("tree"),
        ];
        let r =
            crate::engine_guard::with_no_shell(|| finish(Transfer::Copy, &sources, &dst, &t, out));
        let e = r.expect_err("two items could not be copied");
        let partly = e
            .downcast_ref::<crate::engine_guard::PartlyDone>()
            .expect("the typed error, not the shell's refusal");
        assert_eq!(
            (partly.op, partly.left),
            (crate::engine_guard::Op::Copy, Some(2))
        );
        assert!(!e.to_string().contains("Nothing was changed"), "{e}");
        assert!(
            dst.join("done.txt").exists(),
            "what our engine copied stays"
        );
        assert_eq!(
            t.results.lock().unwrap().len(),
            1,
            "and its undo pair was recorded"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_move_with_leftovers_the_shell_must_do_still_removes_the_sources_that_were_copied_and_checked()
     {
        let base = base("fastcopy-noshell-move");
        let (src, dst, out) = done_by_us(&base);
        let t = Arc::new(tracker());
        let sources = [
            src.join("done.txt"),
            src.join("locked.txt"),
            src.join("tree"),
        ];
        let r =
            crate::engine_guard::with_no_shell(|| finish(Transfer::Move, &sources, &dst, &t, out));
        let e = r.expect_err("two items could not be moved");
        assert_eq!(
            e.downcast_ref::<crate::engine_guard::PartlyDone>()
                .map(|p| (p.op, p.left)),
            Some((crate::engine_guard::Op::Move, Some(2)))
        );
        assert!(
            !src.join("done.txt").exists(),
            "the move is not left half done: the checked copy's source is gone"
        );
        assert!(dst.join("done.txt").exists());
        assert!(
            src.join("locked.txt").exists() && src.join("tree").exists(),
            "what was not moved stays where it was"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn other_errors_from_the_shell_engine_still_end_the_finish_as_before() {
        let mut left = 0;
        assert!(absorb_no_shell(Err(anyhow::anyhow!("disk full")), 3, &mut left).is_err());
        assert_eq!(left, 0);
        assert!(absorb_no_shell(Ok(true), 3, &mut left).unwrap());
        assert!(
            !absorb_no_shell(
                Err(crate::engine_guard::NoShellEngine {
                    op: crate::engine_guard::Op::Copy
                }
                .into()),
                3,
                &mut left
            )
            .unwrap()
        );
        assert_eq!(left, 3);
    }

    #[test]
    fn cancelled_replace_does_not_record_untouched_undo() {
        let base = base("fastcopy-cancel-replace-undo");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.txt"), b"new").unwrap();
        std::fs::write(dst.join("a.txt"), b"old").unwrap();
        let t = answering(Resolve::Replace);
        t.cancel.store(true, Ordering::Relaxed);
        let t = Arc::new(t);
        let ok = transfer(Transfer::Copy, &[src.join("a.txt")], &dst, t.clone()).unwrap();
        assert!(!ok);
        assert!(
            t.results.lock().unwrap().is_empty(),
            "cancelled replace must not record untouched undo pairs"
        );
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resume_does_not_skip_unrecorded_replace_with_same_meta() {
        let base = base("fastcopy-resume-replace");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let src_file = src.join("a.txt");
        let dst_file = dst.join("a.txt");
        std::fs::write(&src_file, b"AAAA").unwrap();
        std::fs::write(&dst_file, b"BBBB").unwrap();
        let mtime = std::fs::metadata(&src_file).unwrap().modified().unwrap();
        std::fs::File::options()
            .write(true)
            .open(&dst_file)
            .unwrap()
            .set_modified(mtime)
            .unwrap();

        set_journal_dir(std::env::temp_dir().join("rf-journals-test"));
        let mut p = plan(std::slice::from_ref(&src_file), &dst, false);
        let len = p.conflicts.len();
        p.resolve(&vec![Resolve::Replace; len]);
        let jr = journal_start(
            Transfer::Move,
            false,
            Verify::Quick,
            std::slice::from_ref(&src_file),
            &dst,
            &p,
        )
        .expect("journal");
        let journal = jr.path.clone();
        drop(jr);

        assert!(resume(&journal, Arc::new(tracker())).unwrap());
        assert_eq!(
            std::fs::read(&dst_file).unwrap(),
            b"AAAA",
            "unrecorded replace with same size+mtime must not be skipped"
        );
        assert!(
            !src_file.exists(),
            "move deletes verified source after replacing"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resume_cross_volume_move_removes_empty_source_dirs() {
        let base = base("fastcopy-resume-dirs");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("sub/f.txt"), b"data").unwrap();

        set_journal_dir(std::env::temp_dir().join("rf-journals-test"));
        let p = plan(std::slice::from_ref(&src), &dst, false);
        let jr = journal_start(
            Transfer::Move,
            false,
            Verify::Quick,
            std::slice::from_ref(&src),
            &dst,
            &p,
        )
        .expect("journal");
        let journal = jr.path.clone();
        drop(jr);

        assert!(resume(&journal, Arc::new(tracker())).unwrap());
        assert_eq!(
            std::fs::read(dst.join("kaynak/sub/f.txt")).unwrap(),
            b"data"
        );
        assert!(
            !src.exists(),
            "resumed cross-volume move must remove empty source folders"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn same_readers_handles_short_reads() {
        struct ShortReader<'a> {
            data: &'a [u8],
            step: usize,
        }
        impl std::io::Read for ShortReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.data.len().min(buf.len()).min(self.step);
                buf[..n].copy_from_slice(&self.data[..n]);
                self.data = &self.data[n..];
                Ok(n)
            }
        }
        let a: Vec<u8> = (0..100u8).collect();
        let mut b_diff = a.clone();
        b_diff[95] ^= 0xFF;
        let mut ba = [0u8; 64];
        let mut bb = [0u8; 64];

        assert!(
            same_readers(
                &mut ShortReader { data: &a, step: 7 },
                &mut ShortReader { data: &a, step: 13 },
                &mut ba,
                &mut bb
            )
            .unwrap()
        );
        assert!(
            !same_readers(
                &mut ShortReader { data: &a, step: 7 },
                &mut ShortReader {
                    data: &b_diff,
                    step: 13
                },
                &mut ba,
                &mut bb
            )
            .unwrap()
        );
        assert!(
            !same_readers(
                &mut ShortReader { data: &a, step: 7 },
                &mut ShortReader {
                    data: &a[..99],
                    step: 13
                },
                &mut ba,
                &mut bb
            )
            .unwrap()
        );
        assert!(
            !same_readers(
                &mut ShortReader {
                    data: &a[..99],
                    step: 7
                },
                &mut ShortReader { data: &a, step: 13 },
                &mut ba,
                &mut bb
            )
            .unwrap()
        );
    }

    /// Simulated two-volume classifier for Astra-01 tests (single physical volume in isolated workspace):
    /// paths under `vol_b` are treated as residing on Volume B, while `vol_a` and `dest` share Volume A.
    fn simulated_same_vol<'a>(vol_b_root: &'a Path) -> impl Fn(&Path, &Path) -> bool + 'a {
        move |x: &Path, y: &Path| inside(x, vol_b_root) == inside(y, vol_b_root)
    }

    /// Astra-01 (simulated two-volume coverage): Mixed-volume Move of two files sharing the same
    /// basename (`rapor.txt`) with `Resolve::Replace` all, tested in BOTH input orders (`[vol_a, vol_b]`
    /// and `[vol_b, vol_a]`), BOTH with `dest/rapor.txt` pre-existing and absent, followed by Undo.
    #[test]
    fn mixed_volume_move_simulated_preserves_both_inputs_and_undoes_cleanly() {
        let root = base("astra01-mixed-move");
        let bytes_a = b"VOL-A-PAYLOAD-ALPHA-0123456789";
        let bytes_b = b"VOL-B-PAYLOAD-BRAVO-9876543210-DISTINCT";
        let bytes_old = b"PRE-EXISTING-DESTINATION-BYTES";

        for (case_ix, &(a_first, dst_preexisting)) in
            [(true, false), (false, false), (true, true), (false, true)]
                .iter()
                .enumerate()
        {
            let case_dir = root.join(format!("case_{case_ix}"));
            let vol_a = case_dir.join("vol_a");
            let vol_b = case_dir.join("vol_b");
            let dest = case_dir.join("vol_a_dest");
            std::fs::create_dir_all(&vol_a).unwrap();
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dest).unwrap();

            let src_a = vol_a.join("rapor.txt");
            let src_b = vol_b.join("rapor.txt");
            std::fs::write(&src_a, bytes_a).unwrap();
            std::fs::write(&src_b, bytes_b).unwrap();
            if dst_preexisting {
                std::fs::write(dest.join("rapor.txt"), bytes_old).unwrap();
            }

            let sources = if a_first {
                vec![src_a.clone(), src_b.clone()]
            } else {
                vec![src_b.clone(), src_a.clone()]
            };

            let t = Arc::new(answering(Resolve::Replace));
            let is_same_vol = simulated_same_vol(&vol_b);
            assert!(
                transfer_with_volume_check(
                    Transfer::Move,
                    &sources,
                    &dest,
                    t.clone(),
                    &is_same_vol
                )
                .unwrap(),
                "case {case_ix} (a_first={a_first}, dst_preexisting={dst_preexisting})"
            );

            assert!(
                !src_a.exists() && !src_b.exists(),
                "both sources moved in case {case_ix}"
            );
            let d1 = dest.join("rapor.txt");
            let d2 = dest.join("rapor (2).txt");
            assert!(
                d1.is_file() && d2.is_file(),
                "two distinct destinations must exist in case {case_ix}"
            );
            assert_eq!(
                std::fs::read(&d1).unwrap(),
                bytes_a,
                "first moved input preserved at rapor.txt in case {case_ix}"
            );
            assert_eq!(
                std::fs::read(&d2).unwrap(),
                bytes_b,
                "second moved input preserved at rapor (2).txt in case {case_ix}"
            );

            // Undo must restore BOTH files to their original folders under their original basename (`rapor.txt`).
            let pairs = t.results.lock().unwrap().clone();
            assert_eq!(pairs.len(), 2, "both undo pairs recorded in case {case_ix}");
            let undo_tracker = Arc::new(tracker());
            assert!(
                undo_move_with_volume_check(&pairs, undo_tracker, &is_same_vol).unwrap(),
                "undo succeeded in case {case_ix}"
            );
            assert!(
                !d1.exists() && !d2.exists(),
                "destinations emptied after undo in case {case_ix}"
            );
            assert_eq!(
                std::fs::read(&src_a).unwrap(),
                bytes_a,
                "vol_a/rapor.txt restored with exact bytes in case {case_ix}"
            );
            assert_eq!(
                std::fs::read(&src_b).unwrap(),
                bytes_b,
                "vol_b/rapor.txt restored with exact bytes in case {case_ix}"
            );
            assert!(
                !vol_b.join("rapor (2).txt").exists(),
                "collision suffix stripped on undo in case {case_ix}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Astra-01 (simulated two-volume coverage): Folder merge across mixed volumes with Replace-all
    /// preserves colliding files and newly created subfolders from both volumes, and mid-transfer
    /// cancellation never loses either source byte stream.
    #[test]
    fn mixed_volume_folder_merge_and_interruption_never_lose_inputs() {
        let root = base("astra01-merge-cancel");

        // Part 1: Mixed-volume folder merge into pre-existing destination folder with Replace-all
        let merge_dir = root.join("merge");
        let vol_a = merge_dir.join("vol_a");
        let vol_b = merge_dir.join("vol_b");
        let dest = merge_dir.join("vol_a_dest");
        std::fs::create_dir_all(vol_a.join("pkg/sub")).unwrap();
        std::fs::create_dir_all(vol_b.join("pkg/sub")).unwrap();
        std::fs::create_dir_all(dest.join("pkg")).unwrap();

        std::fs::write(vol_a.join("pkg/notes.txt"), b"notes-from-A").unwrap();
        std::fs::write(vol_a.join("pkg/sub/deep.txt"), b"deep-from-A").unwrap();
        std::fs::write(vol_b.join("pkg/notes.txt"), b"notes-from-B").unwrap();
        std::fs::write(vol_b.join("pkg/sub/deep.txt"), b"deep-from-B").unwrap();
        std::fs::write(dest.join("pkg/notes.txt"), b"old-dest-notes").unwrap();

        let is_same_vol = simulated_same_vol(&vol_b);
        let t = Arc::new(answering(Resolve::Replace));
        assert!(
            transfer_with_volume_check(
                Transfer::Move,
                &[vol_b.join("pkg"), vol_a.join("pkg")],
                &dest,
                t,
                &is_same_vol,
            )
            .unwrap()
        );
        assert_eq!(
            std::fs::read(dest.join("pkg/notes.txt")).unwrap(),
            b"notes-from-A"
        );
        assert_eq!(
            std::fs::read(dest.join("pkg/notes (2).txt")).unwrap(),
            b"notes-from-B"
        );
        assert_eq!(
            std::fs::read(dest.join("pkg/sub/deep.txt")).unwrap(),
            b"deep-from-A"
        );
        assert_eq!(
            std::fs::read(dest.join("pkg/sub (2)/deep.txt")).unwrap(),
            b"deep-from-B"
        );

        // Part 2: Mid-operation cancellation during cross-volume stage after same-volume rename completes
        let cancel_dir = root.join("cancel");
        let c_vol_a = cancel_dir.join("vol_a");
        let c_vol_b = cancel_dir.join("vol_b");
        let c_dest = cancel_dir.join("vol_a_dest");
        std::fs::create_dir_all(&c_vol_a).unwrap();
        std::fs::create_dir_all(&c_vol_b).unwrap();
        std::fs::create_dir_all(&c_dest).unwrap();

        let c_src_a = c_vol_a.join("rapor.txt");
        let c_src_b = c_vol_b.join("rapor.txt");
        let big_b = vec![0x42u8; 16 << 20];
        std::fs::write(&c_src_a, b"safe-A-bytes").unwrap();
        std::fs::write(&c_src_b, &big_b).unwrap();
        std::fs::write(c_dest.join("rapor.txt"), b"old-bytes").unwrap();

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cf2 = cancel_flag.clone();
        let named_reports = Arc::new(AtomicUsize::new(0));
        let nr2 = named_reports.clone();
        let mut ct = Tracker::new(
            Box::new(move |_, _, name| {
                // Report #0 is `here`'s completed rename; Report #1+ is `CopyFile2` chunk 1 of `there`.
                if name.as_deref() == Some("rapor.txt") && nr2.fetch_add(1, Ordering::Relaxed) >= 1
                {
                    cf2.store(true, Ordering::Relaxed);
                }
            }),
            cancel_flag.clone(),
        );
        // Only `here` conflicts with pre-existing `c_dest/rapor.txt`; `there` is routed to `rapor (2).txt`
        let cf3 = cancel_flag.clone();
        ct.ask = Some(Box::new(move |conflicts| {
            // Do not cancel during `here`'s prompt; let `here` complete and cancel during `there`
            let _ = &cf3;
            Some(vec![Resolve::Replace; conflicts.len()])
        }));
        let ct = Arc::new(ct);
        let c_same_vol = simulated_same_vol(&c_vol_b);
        let finished = transfer_with_volume_check(
            Transfer::Move,
            &[c_src_a.clone(), c_src_b.clone()],
            &c_dest,
            ct.clone(),
            &c_same_vol,
        )
        .unwrap();
        assert!(!finished, "cancelled mixed-volume move returns Ok(false)");
        // Same-volume `c_src_a` completed before cancellation; cross-volume `c_src_b` MUST survive at source!
        assert_eq!(
            std::fs::read(c_dest.join("rapor.txt")).unwrap(),
            b"safe-A-bytes"
        );
        assert_eq!(
            std::fs::read(&c_src_b).unwrap(),
            big_b,
            "interrupted cross-volume source must never be deleted"
        );

        // Part 3: Cancellation at `here` conflict dialog stops before `there` starts
        let prompt_dir = root.join("prompt_cancel");
        let p_vol_a = prompt_dir.join("vol_a");
        let p_vol_b = prompt_dir.join("vol_b");
        let p_dest = prompt_dir.join("vol_a_dest");
        std::fs::create_dir_all(&p_vol_a).unwrap();
        std::fs::create_dir_all(&p_vol_b).unwrap();
        std::fs::create_dir_all(&p_dest).unwrap();
        std::fs::write(p_vol_a.join("rapor.txt"), b"prompt-A").unwrap();
        std::fs::write(p_vol_b.join("rapor.txt"), b"prompt-B").unwrap();
        std::fs::write(p_dest.join("rapor.txt"), b"prompt-OLD").unwrap();
        let mut pt = tracker();
        pt.ask = Some(Box::new(|_| None));
        let p_same_vol = simulated_same_vol(&p_vol_b);
        assert!(
            !transfer_with_volume_check(
                Transfer::Move,
                &[p_vol_a.join("rapor.txt"), p_vol_b.join("rapor.txt")],
                &p_dest,
                Arc::new(pt),
                &p_same_vol,
            )
            .unwrap()
        );
        assert_eq!(
            std::fs::read(p_vol_a.join("rapor.txt")).unwrap(),
            b"prompt-A"
        );
        assert_eq!(
            std::fs::read(p_vol_b.join("rapor.txt")).unwrap(),
            b"prompt-B"
        );
        assert_eq!(
            std::fs::read(p_dest.join("rapor.txt")).unwrap(),
            b"prompt-OLD"
        );
        assert!(
            !p_dest.join("rapor (2).txt").exists(),
            "`there` must not run after `here` prompt cancel"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Astra-02: Same-size / same-mtime byte mutation on a cross-volume Move (even when caller left
    /// `Verify::Off` or `Verify::Quick`) MUST fail content/identity verification and preserve the source.
    #[test]
    fn move_rejects_same_size_same_mtime_byte_edit_and_keeps_source() {
        let root = base("astra02-samesize-edit");
        for initial_mode in [Verify::Off, Verify::Quick] {
            let sub = root.join(format!("mode_{}", initial_mode as u8));
            let (src_dir, dst_dir) = (sub.join("src"), sub.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            let src_file = src_dir.join("critical.bin");
            let orig_bytes: Vec<u8> = (0..65_536u32).map(|i| (i % 251) as u8).collect();
            std::fs::write(&src_file, &orig_bytes).unwrap();
            let orig_mtime = std::fs::metadata(&src_file).unwrap().modified().unwrap();

            let t = Arc::new(tracker());
            t.set_verify(initial_mode);
            let (mut out, jr) = execute(
                Transfer::Move,
                std::slice::from_ref(&src_file),
                &dst_dir,
                &t,
                1,
                false,
            );
            if let Some(j) = jr {
                j.close();
            }

            // Inject a 1-byte corruption at destination while keeping exact size, mtime, and file index
            let dst_file = dst_dir.join("critical.bin");
            let mut mutated = orig_bytes.clone();
            mutated[32_768] ^= 0x55;
            {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&dst_file)
                    .unwrap();
                f.write_all(&mutated).unwrap();
                f.set_modified(orig_mtime).unwrap();
            }
            // Refresh recorded dst_id to equal the in-place write time so ONLY full byte readback can catch it
            out.copied[0].dst_id = crate::fastdelete::file_identity(&dst_file).ok();
            assert!(
                same_meta(&src_file, &dst_file),
                "size and mtime still match within metadata slack"
            );

            let err = finish(
                Transfer::Move,
                std::slice::from_ref(&src_file),
                &dst_dir,
                &t,
                out,
            )
            .expect_err("same-size/same-mtime byte corruption must fail cross-volume Move");
            let cleanup_err = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert_eq!(cleanup_err.unverified, vec![src_file.clone()]);
            assert!(
                cleanup_err
                    .recovery_path
                    .as_ref()
                    .is_some_and(|p| p.is_file()),
                "recovery record written"
            );
            if let Some(rec) = &cleanup_err.recovery_path {
                let _ = std::fs::remove_file(rec);
            }
            assert_eq!(
                std::fs::read(&src_file).unwrap(),
                orig_bytes,
                "original source bytes MUST survive"
            );
            assert!(
                t.results.lock().unwrap().is_empty(),
                "unverified move must not record completed undo pair"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Astra-02: Post-verification source file replacement, denied deletion, post-verify cancel,
    /// parent junction redirection, and expected retained non-empty folder (skipped sibling).
    #[test]
    fn move_cleanup_enforces_handle_identity_surfaces_failures_and_protects_junction_swaps() {
        use crate::fastdelete::{DirCleanupOutcome, FileCleanupOutcome};
        use std::os::windows::fs::OpenOptionsExt;

        let root = base("astra02-cleanup-guards");
        set_journal_dir(std::env::temp_dir().join("rf-journals-test"));

        // 1. Swap source file AFTER verification completes, BEFORE removal starts
        {
            let case = root.join("post_verify_swap");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            let victim = vol_b.join("report.txt");
            std::fs::write(&victim, b"ORIGINAL-MOVED-CONTENT").unwrap();

            let swap_target = victim.clone();
            let swap_aside = vol_b.join("moved_aside.tmp");
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    // Replace `report.txt` with a brand-new file object holding new unsaved data
                    std::fs::rename(&swap_target, &swap_aside).unwrap();
                    std::fs::write(&swap_target, b"NEW-UNRELATED-FILE-AFTER-VERIFY").unwrap();
                    std::fs::remove_file(&swap_aside).unwrap();
                }));
            });

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&victim),
                &dst,
                t.clone(),
                &is_same_vol,
            )
            .expect_err("post-verify source replacement must not return Ok(true)");
            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert_eq!(ce.report.files.len(), 1);
            assert!(
                matches!(
                    ce.report.files[0].2,
                    FileCleanupOutcome::SkippedChangedIdentity { .. }
                ),
                "expected SkippedChangedIdentity, got {:?}",
                ce.report.files
            );
            assert!(
                ce.recovery_path.as_ref().is_some_and(|p| p.is_file()),
                "recovery JSON preserved"
            );
            assert_eq!(
                std::fs::read(&victim).unwrap(),
                b"NEW-UNRELATED-FILE-AFTER-VERIFY",
                "newly swapped source file MUST NOT be deleted"
            );
            assert_eq!(
                std::fs::read(dst.join("report.txt")).unwrap(),
                b"ORIGINAL-MOVED-CONTENT"
            );
            assert!(t.results.lock().unwrap().is_empty());
        }

        // 2. Denied deletion on one file while sibling succeeds -> item-level outcomes & Err
        {
            let case = root.join("denied_delete");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            let f_ok = vol_b.join("unlocked.txt");
            let f_locked = vol_b.join("locked.txt");
            std::fs::write(&f_ok, b"unlocked-payload").unwrap();
            std::fs::write(&f_locked, b"locked-payload").unwrap();

            // Hold `f_locked` with read+write sharing ONLY (no FILE_SHARE_DELETE): CopyFile2 can read
            // and verify it, while deletion is denied with ERROR_SHARING_VIOLATION.
            let guard_handle = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1 | 2)
                .open(&f_locked)
                .unwrap();

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_volume_check(
                Transfer::Move,
                &[f_ok.clone(), f_locked.clone()],
                &dst,
                t.clone(),
                &is_same_vol,
            )
            .expect_err("denied source deletion must surface MoveCleanupError");
            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(!f_ok.exists(), "unlocked sibling was removed");
            assert_eq!(
                std::fs::read(&f_locked).unwrap(),
                b"locked-payload",
                "undeletable source survived"
            );
            assert_eq!(
                std::fs::read(dst.join("unlocked.txt")).unwrap(),
                b"unlocked-payload"
            );
            assert_eq!(
                std::fs::read(dst.join("locked.txt")).unwrap(),
                b"locked-payload"
            );

            let ok_outcome = ce
                .report
                .files
                .iter()
                .find(|(s, _, _)| s == &f_ok)
                .map(|(_, _, o)| o);
            let locked_outcome = ce
                .report
                .files
                .iter()
                .find(|(s, _, _)| s == &f_locked)
                .map(|(_, _, o)| o);
            assert_eq!(ok_outcome, Some(&FileCleanupOutcome::Removed));
            assert!(
                matches!(locked_outcome, Some(FileCleanupOutcome::Failed { .. })),
                "{locked_outcome:?}"
            );
            assert!(ce.recovery_path.as_ref().is_some_and(|p| p.is_file()));
            // Only the truly completed item (`f_ok`) is recorded on `tracker.results`
            assert_eq!(t.results.lock().unwrap().len(), 1);
            drop(guard_handle);
        }

        // 3. Parent directory replaced with an NTFS junction after verification -> innocent target protected
        {
            let case = root.join("junction_swap");
            let vol_b = case.join("vol_b");
            let src_tree = vol_b.join("pkg");
            let sub = src_tree.join("sub");
            let real_backup = src_tree.join("sub_real");
            let innocent = case.join("innocent_target");
            let dst = case.join("dst");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::create_dir_all(&innocent).unwrap();
            std::fs::create_dir_all(&dst).unwrap();

            std::fs::write(sub.join("data.txt"), b"MOVED-SOURCE-DATA").unwrap();
            std::fs::write(innocent.join("data.txt"), b"INNOCENT-TARGET-MUST-SURVIVE").unwrap();

            let sub_hook = sub.clone();
            let backup_hook = real_backup.clone();
            let innocent_hook = innocent.clone();
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    std::fs::rename(&sub_hook, &backup_hook).unwrap();
                    let out = std::process::Command::new("cmd")
                        .args(["/C", "mklink", "/J"])
                        .arg(&sub_hook)
                        .arg(&innocent_hook)
                        .output()
                        .unwrap();
                    assert!(
                        out.status.success(),
                        "mklink /J failed: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                }));
            });

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&src_tree),
                &dst,
                t,
                &is_same_vol,
            )
            .expect_err("parent junction swap must be caught and reported as failure");
            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(
                matches!(
                    ce.report.files[0].2,
                    FileCleanupOutcome::SkippedChangedIdentity { .. }
                ),
                "file cleanup refused junction redirect: {:?}",
                ce.report.files
            );
            assert!(
                ce.report
                    .dirs
                    .iter()
                    .any(|(d, o)| d == &sub && *o == DirCleanupOutcome::SkippedReparseOrRedirected),
                "dir cleanup refused junction removal: {:?}",
                ce.report.dirs
            );
            assert_eq!(
                std::fs::read(innocent.join("data.txt")).unwrap(),
                b"INNOCENT-TARGET-MUST-SURVIVE",
                "innocent file behind junction MUST remain intact"
            );
            assert_eq!(
                std::fs::read(real_backup.join("data.txt")).unwrap(),
                b"MOVED-SOURCE-DATA"
            );
            let _ = std::process::Command::new("cmd")
                .args(["/C", "rmdir"])
                .arg(&sub)
                .output();
        }

        // 4. Expected retained non-empty folder (skipped sibling in cross-volume folder merge) succeeds cleanly
        {
            let case = root.join("expected_retained_folder");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(vol_b.join("shared")).unwrap();
            std::fs::create_dir_all(dst.join("shared")).unwrap();
            std::fs::write(vol_b.join("shared/move_me.txt"), b"moved-across").unwrap();
            std::fs::write(vol_b.join("shared/skip_me.txt"), b"kept-at-source").unwrap();
            std::fs::write(dst.join("shared/skip_me.txt"), b"kept-at-dest").unwrap();

            let t = Arc::new(answering(Resolve::Skip));
            let is_same_vol = simulated_same_vol(&vol_b);
            assert!(
                transfer_with_volume_check(
                    Transfer::Move,
                    &[vol_b.join("shared")],
                    &dst,
                    t,
                    &is_same_vol
                )
                .unwrap(),
                "legitimately non-empty folder with skipped sibling must return Ok(true)"
            );
            assert!(!vol_b.join("shared/move_me.txt").exists());
            assert_eq!(
                std::fs::read(vol_b.join("shared/skip_me.txt")).unwrap(),
                b"kept-at-source"
            );
            assert_eq!(
                std::fs::read(dst.join("shared/move_me.txt")).unwrap(),
                b"moved-across"
            );
            assert_eq!(
                std::fs::read(dst.join("shared/skip_me.txt")).unwrap(),
                b"kept-at-dest"
            );
        }

        // 5. Cancel right after verification stops before source cleanup
        {
            let case = root.join("cancel_post_verify");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            let f = vol_b.join("stay.txt");
            std::fs::write(&f, b"must-stay-on-cancel").unwrap();

            let t = Arc::new(tracker());
            let cancel_hook = t.cancel.clone();
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    cancel_hook.store(true, Ordering::Relaxed);
                }));
            });
            let is_same_vol = simulated_same_vol(&vol_b);
            assert!(
                !transfer_with_volume_check(
                    Transfer::Move,
                    std::slice::from_ref(&f),
                    &dst,
                    t,
                    &is_same_vol
                )
                .unwrap(),
                "post-verify cancel returns Ok(false)"
            );
            assert_eq!(
                std::fs::read(&f).unwrap(),
                b"must-stay-on-cancel",
                "source untouched on cancel"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Astra-03: Resume binds strictly to operation-owned `.name.<tag>.rfpart` partials and file
    /// identity, protects third-party files placed or modified at destinations during interruption,
    /// distinguishes access errors from `NotFound`, retains recovery journals for safe retry, and
    /// exercises both `CopyFile2` restart paths (`restart = true` success and corrupt-`.rfpart` fallback).
    #[test]
    fn resume_protects_third_party_destinations_handles_access_revocation_and_both_restart_paths() {
        use std::os::windows::fs::OpenOptionsExt;

        // Subprocess helper mode for Case 4 Path A: starts a real `CopyFile2(..., COPY_FILE_RESTARTABLE)`,
        // waits >5 s on chunk 1 so Windows `BaseCopyStream` flushes its `RESTART_STATE` checkpoint on
        // chunk 2, signals the parent, and parks mid-transfer so `child.kill()` produces an authentic
        // mid-stream crash `.rfpart` file.
        if std::env::var_os("RF_TEST_CRASH_MID_COPY_HELPER").is_some() {
            let s_carry = PathBuf::from(std::env::var_os("RF_TEST_CRASH_SRC").expect("SRC"));
            let part_carry = PathBuf::from(std::env::var_os("RF_TEST_CRASH_DST").expect("DST"));
            let sig_path = PathBuf::from(std::env::var_os("RF_TEST_CRASH_SIG").expect("SIG"));
            struct CrashCtx {
                slept_for_checkpoint: AtomicBool,
                sig_path: PathBuf,
            }
            unsafe extern "system" fn park_after_restart_checkpoint(
                msg: *const COPYFILE2_MESSAGE,
                ctx: *const core::ffi::c_void,
            ) -> COPYFILE2_MESSAGE_ACTION {
                let (msg, ctx) = unsafe { (&*msg, &*(ctx as *const CrashCtx)) };
                if msg.Type == COPYFILE2_CALLBACK_CHUNK_FINISHED {
                    let transferred = unsafe { msg.Info.ChunkFinished.uliTotalBytesTransferred };
                    let total = unsafe { msg.Info.ChunkFinished.uliTotalFileSize };
                    if transferred > 0 && transferred < total {
                        if !ctx.slept_for_checkpoint.swap(true, Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(5250));
                            return COPYFILE2_PROGRESS_CONTINUE;
                        }
                        let _ = std::fs::write(&ctx.sig_path, transferred.to_string());
                        std::thread::sleep(Duration::from_secs(30));
                    }
                }
                COPYFILE2_PROGRESS_CONTINUE
            }
            let (sw, dw) = (long_path(&s_carry), long_path(&part_carry));
            let cctx = CrashCtx {
                slept_for_checkpoint: AtomicBool::new(false),
                sig_path,
            };
            let params = COPYFILE2_EXTENDED_PARAMETERS {
                dwSize: std::mem::size_of::<COPYFILE2_EXTENDED_PARAMETERS>() as u32,
                dwCopyFlags: windows::Win32::Storage::FileSystem::COPYFILE_FLAGS(
                    COPY_FILE_RESTARTABLE.0,
                ),
                pfCancel: std::ptr::null_mut(),
                pProgressRoutine: Some(park_after_restart_checkpoint),
                pvCallbackContext: &cctx as *const CrashCtx as *mut core::ffi::c_void,
            };
            let _ = unsafe { CopyFile2(PCWSTR(sw.as_ptr()), PCWSTR(dw.as_ptr()), Some(&params)) };
            std::process::exit(0);
        }

        let root = base("astra03-resume-ownership");
        set_journal_dir(std::env::temp_dir().join("rf-journals-test"));

        // 1. Third-party creates a different file at an originally absent destination while interrupted
        {
            let case = root.join("third_party_new_dst");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let src_file = src_dir.join("invoice.pdf");
            let dst_file = dst_dir.join("invoice.pdf");
            std::fs::write(&src_file, b"OUR-SOURCE-INVOICE").unwrap();

            let p = plan(std::slice::from_ref(&src_file), &dst_dir, false);
            let jr = journal_start(
                Transfer::Move,
                false,
                Verify::Full,
                std::slice::from_ref(&src_file),
                &dst_dir,
                &p,
            )
            .expect("journal");
            let journal = jr.path.clone();
            drop(jr); // simulate crash before copy

            // While interrupted, another party creates `dst/invoice.pdf`!
            std::fs::write(&dst_file, b"THIRD-PARTY-UNRELATED-INVOICE").unwrap();

            // Resume without `ask`: must NOT assume ownership or overwrite; must keep journal & source!
            let err = resume(&journal, Arc::new(tracker()))
                .expect_err("must report destination conflict");
            let re = err
                .downcast_ref::<ResumeError>()
                .expect("typed ResumeError");
            assert!(
                re.issues
                    .iter()
                    .any(|x| matches!(x, ResumeIssue::DestinationConflict { .. })),
                "expected DestinationConflict, got {:?}",
                re.issues
            );
            assert!(
                journal.is_file(),
                "recovery journal retained on unresolved conflict"
            );
            assert_eq!(
                std::fs::read(&dst_file).unwrap(),
                b"THIRD-PARTY-UNRELATED-INVOICE",
                "third-party file intact"
            );
            assert_eq!(
                std::fs::read(&src_file).unwrap(),
                b"OUR-SOURCE-INVOICE",
                "source retained"
            );

            // Safe retry with `KeepBoth` conflict reconfirmation preserves BOTH files and completes!
            let retry_tracker = Arc::new(answering(Resolve::KeepBoth));
            assert!(
                resume(&journal, retry_tracker).unwrap(),
                "safe retry completes after reconfirmation"
            );
            assert!(!journal.exists(), "journal closed after clean retry");
            assert!(
                !src_file.exists(),
                "move source removed after verified KeepBoth destination"
            );
            assert_eq!(
                std::fs::read(&dst_file).unwrap(),
                b"THIRD-PARTY-UNRELATED-INVOICE",
                "third-party file STILL intact"
            );
            assert_eq!(
                std::fs::read(dst_dir.join("invoice (2).pdf")).unwrap(),
                b"OUR-SOURCE-INVOICE"
            );
        }

        // 2. Third-party replaces BOTH an originally approved Replace target AND a `"F"`-completed target
        {
            let case = root.join("third_party_mutated_approved_and_finished");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let s1 = src_dir.join("done_then_edited.txt");
            let s2 = src_dir.join("approved_then_swapped.txt");
            let d1 = dst_dir.join("done_then_edited.txt");
            let d2 = dst_dir.join("approved_then_swapped.txt");
            std::fs::write(&s1, b"SOURCE-1").unwrap();
            std::fs::write(&s2, b"SOURCE-2").unwrap();
            std::fs::write(&d2, b"OLD-APPROVED-TARGET").unwrap();

            let mut p = plan(&[s1.clone(), s2.clone()], &dst_dir, false);
            let n_conf = p.conflicts.len();
            p.resolve(&vec![Resolve::Replace; n_conf]);
            let jr = journal_start(
                Transfer::Move,
                false,
                Verify::Full,
                &[s1.clone(), s2.clone()],
                &dst_dir,
                &p,
            )
            .expect("journal");
            let tag = jr.path.file_stem().unwrap().to_string_lossy().into_owned();
            let ix_map: Vec<usize> = (0..p.jobs.len()).collect();
            let t_run = tracker();
            let run = Run {
                tracker: &t_run,
                tag,
                is_move: true,
                dest_root: dst_dir.clone(),
                src_roots: vec![s1.clone(), s2.clone()],
                restartable: true,
                journal_ctx: Some((&jr, ix_map.as_slice())),
                resumed_partials: Default::default(),
                stage_dirs: Default::default(),
                stage_hooks: None,
                total: 1,
                done: AtomicU64::new(0),
                cancel: AtomicI32::new(0),
                clock: Mutex::new((Instant::now(), 0)),
                last_report: Mutex::new(Instant::now()),
            };
            // Job for `s1` completes and records `"F"` with its destination FileIdentity
            let ix_s1 = p.jobs.iter().position(|j| j.src == s1).unwrap();
            run_job(&p.jobs[ix_s1], ix_s1, &run).unwrap();
            jr.done_with_id(ix_s1, crate::fastdelete::file_identity(&d1).ok());
            jr.sync();
            let journal = jr.path.clone();
            drop(run);
            drop(jr);

            // While interrupted, another party edits `d1` AND replaces `d2`!
            std::fs::write(&d1, b"USER-EDITED-FINISHED-FILE-LATER").unwrap();
            std::fs::remove_file(&d2).unwrap();
            std::fs::write(&d2, b"THIRD-PARTY-NEW-D2").unwrap();

            let err = resume(&journal, Arc::new(tracker()))
                .expect_err("must catch both third-party mutations");
            let re = err
                .downcast_ref::<ResumeError>()
                .expect("typed ResumeError");
            assert!(
                re.issues
                    .iter()
                    .any(|x| matches!(x, ResumeIssue::FinishedDestinationModified { .. })),
                "{:?}",
                re.issues
            );
            assert!(
                re.issues
                    .iter()
                    .any(|x| matches!(x, ResumeIssue::ApprovedTargetChanged { .. })),
                "{:?}",
                re.issues
            );
            assert_eq!(
                std::fs::read(&d1).unwrap(),
                b"USER-EDITED-FINISHED-FILE-LATER"
            );
            assert_eq!(std::fs::read(&d2).unwrap(), b"THIRD-PARTY-NEW-D2");
            assert!(
                s1.is_file() && s2.is_file(),
                "neither source deleted when destination was modified by another party"
            );
            assert!(journal.is_file(), "journal retained");
            discard(&journal);
        }

        // 3. Revoked read access / exclusive lock on source is NOT collapsed into `NotFound`, and retries safely
        {
            let case = root.join("revoked_access");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let s = src_dir.join("secret.bin");
            std::fs::write(&s, b"SECRET-SOURCE-BYTES").unwrap();

            let p = plan(std::slice::from_ref(&s), &dst_dir, false);
            let jr = journal_start(
                Transfer::Move,
                false,
                Verify::Full,
                std::slice::from_ref(&s),
                &dst_dir,
                &p,
            )
            .expect("journal");
            let journal = jr.path.clone();
            drop(jr);

            // Revoke read sharing via an exclusive handle (`share_mode(0)` -> `ERROR_SHARING_VIOLATION`)
            let exclusive_lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&s)
                .unwrap();
            let err = resume(&journal, Arc::new(tracker()))
                .expect_err("inaccessible source must NOT be skipped as NotFound");
            let re = err
                .downcast_ref::<ResumeError>()
                .expect("typed ResumeError");
            assert!(
                re.issues
                    .iter()
                    .any(|x| matches!(x, ResumeIssue::SourceAccessError { .. })),
                "expected SourceAccessError, got {:?}",
                re.issues
            );
            assert!(journal.is_file(), "journal retained after access error");
            drop(exclusive_lock);

            // Safe retry after access is restored succeeds and cleans up!
            assert!(
                resume(&journal, Arc::new(tracker())).unwrap(),
                "retry succeeds once access restored"
            );
            assert!(!s.exists() && !journal.exists());
            assert_eq!(
                std::fs::read(dst_dir.join("secret.bin")).unwrap(),
                b"SECRET-SOURCE-BYTES"
            );
        }

        // 4. Exercise BOTH `CopyFile2` restart paths (`restart = true` carry-on AND failed-restart fallback)
        TEST_RESTARTABLE_MIN.with(|c| c.set(Some(64 * 1024)));
        {
            let case = root.join("both_restart_paths");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            let payload_ok: Vec<u8> = (0..(8 * 1024 * 1024u32))
                .map(|i| ((i * 17 + 3) % 253) as u8)
                .collect();
            let payload_fallback: Vec<u8> = (0..262_144u32)
                .map(|i| ((i * 29 + 7) % 251) as u8)
                .collect();
            let s_carry = src_dir.join("carry_on.bin");
            let s_fallback = src_dir.join("corrupt_part_fallback.bin");
            std::fs::write(&s_carry, &payload_ok).unwrap();
            std::fs::write(&s_fallback, &payload_fallback).unwrap();
            // Pre-existing approved target at `dst/corrupt_part_fallback.bin`: failed restart of `.rfpart`
            // MUST NOT remove `dst/corrupt_part_fallback.bin` prematurely before atomic swap!
            let d_fallback = dst_dir.join("corrupt_part_fallback.bin");
            std::fs::write(&d_fallback, b"APPROVED-OLD-TARGET").unwrap();

            let mut p = plan(&[s_carry.clone(), s_fallback.clone()], &dst_dir, false);
            let n_conf = p.conflicts.len();
            p.resolve(&vec![Resolve::Replace; n_conf]);
            let jr = journal_start(
                Transfer::Move,
                false,
                Verify::Full,
                &[s_carry.clone(), s_fallback.clone()],
                &dst_dir,
                &p,
            )
            .expect("journal");
            let tag = jr.path.file_stem().unwrap().to_string_lossy().into_owned();
            let ix_carry = p.jobs.iter().position(|j| j.src == s_carry).unwrap();
            let ix_fallback = p.jobs.iter().position(|j| j.src == s_fallback).unwrap();
            let (part_carry, inode_carry) =
                allocate_owned_part(&dst_dir.join("carry_on.bin"), &tag).unwrap();
            jr.record_partial(ix_carry, &part_carry, inode_carry);
            let (part_fallback, inode_fallback) = allocate_owned_part(&d_fallback, &tag).unwrap();
            jr.record_partial(ix_fallback, &part_fallback, inode_fallback);
            jr.sync();
            let journal = jr.path.clone();
            drop(jr);

            // Path A (`s_carry`): spawn a real subprocess running `CopyFile2(..., COPY_FILE_RESTARTABLE)`
            // into the already-allocated owned `part_carry` inode and `kill()` it mid-stream right after
            // chunk 2 flushes Windows' `RESTART_STATE` checkpoint!
            let sig_path = case.join("midstream_checkpoint.sig");
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "fastcopy::tests::resume_protects_third_party_destinations_handles_access_revocation_and_both_restart_paths",
                    "--nocapture",
                ])
                .env("RF_TEST_CRASH_MID_COPY_HELPER", "1")
                .env("RF_TEST_CRASH_SRC", &s_carry)
                .env("RF_TEST_CRASH_DST", &part_carry)
                .env("RF_TEST_CRASH_SIG", &sig_path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn mid-copy crash helper");
            let wait_deadline = Instant::now() + Duration::from_secs(20);
            while !sig_path.is_file() && Instant::now() < wait_deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
            let stopped_bytes: u64 = std::fs::read_to_string(&sig_path)
                .expect("mid-stream checkpoint signal written")
                .trim()
                .parse()
                .expect("transferred bytes");
            assert!(
                stopped_bytes > 0 && stopped_bytes < payload_ok.len() as u64,
                "expected mid-stream crash between 1 and {} bytes, got {stopped_bytes}",
                payload_ok.len()
            );
            assert!(
                part_carry.is_file(),
                "mid-stream restartable .rfpart preserved on disk after crash"
            );
            assert_eq!(
                plain_file_inode(&part_carry).unwrap(),
                inode_carry,
                "owned .rfpart inode preserved"
            );
            assert_ne!(
                std::fs::read(&part_carry).unwrap(),
                payload_ok,
                "crashed .rfpart must be genuinely incomplete mid-stream before resume()"
            );

            // Path B (`s_fallback`): write garbage into the SAME owned `part_fallback` inode and mark
            // that genuinely owned partial read-only so `CopyFile2(..., restart=true)` fails with
            // `ERROR_ACCESS_DENIED` and exercises the remove-owned-`.rfpart` + fresh-copy fallback
            // while leaving the pre-existing approved target `dst/corrupt_part_fallback.bin` intact!
            std::fs::write(&part_fallback, vec![0xEEu8; payload_fallback.len() + 4096]).unwrap();
            assert_eq!(
                plain_file_inode(&part_fallback).unwrap(),
                inode_fallback,
                "same owned inode"
            );
            let pf_w = long_path(&part_fallback);
            unsafe {
                SetFileAttributesW(PCWSTR(pf_w.as_ptr()), FILE_ATTRIBUTE_READONLY).unwrap();
            }

            let carried_before = RESTART_CARRIED_ON_COUNT.load(Ordering::Relaxed);
            let fallback_before = RESTART_FALLBACK_COUNT.load(Ordering::Relaxed);

            assert!(
                resume(&journal, Arc::new(tracker())).unwrap(),
                "both restart paths complete cleanly"
            );
            assert_eq!(
                RESTART_CARRIED_ON_COUNT.load(Ordering::Relaxed) - carried_before,
                1,
                "Path A must carry on via CopyFile2(restart=true) without falling back"
            );
            assert_eq!(
                RESTART_FALLBACK_COUNT.load(Ordering::Relaxed) - fallback_before,
                1,
                "Path B must exercise the failed-restart remove-.rfpart + fresh-copy fallback"
            );
            assert!(!journal.exists());
            assert!(
                !part_carry.exists() && !part_fallback.exists(),
                "all .rfpart files cleaned up"
            );
            assert!(
                !s_carry.exists() && !s_fallback.exists(),
                "verified move sources cleaned up"
            );
            assert_eq!(
                std::fs::read(dst_dir.join("carry_on.bin")).unwrap(),
                payload_ok
            );
            assert_eq!(std::fs::read(&d_fallback).unwrap(), payload_fallback);
        }
        TEST_RESTARTABLE_MIN.with(|c| c.set(None));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Astra B02-01: Destination survival and source byte stability must hold all the way through
    /// per-file source deletion commit. Removing, replacing, or in-place modifying ONLY the
    /// destination after comparison (even with restored timestamps), or mutating the source in
    /// place to the same size with a restored timestamp, must retain the original source, report a
    /// specific `MoveCleanupError` with recovery JSON, and record accurate partial undo pairs.
    #[test]
    fn b02_01_destination_survival_and_restored_timestamp_source_edit_prevent_data_loss() {
        use crate::fastdelete::{CleanupTestHooks, FileCleanupOutcome};
        use std::io::{Seek, SeekFrom, Write};
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
            SetFileInformationByHandle,
        };

        fn overwrite_in_place_restoring_mtime(p: &Path, new_bytes: &[u8]) {
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(p)
                .unwrap();
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info).unwrap() };
            let orig_write = ((info.ftLastWriteTime.dwHighDateTime as i64) << 32)
                | (info.ftLastWriteTime.dwLowDateTime as i64);
            f.seek(SeekFrom::Start(0)).unwrap();
            f.write_all(new_bytes).unwrap();
            f.flush().unwrap();
            let restore = FILE_BASIC_INFO {
                CreationTime: 0,
                LastAccessTime: 0,
                LastWriteTime: orig_write,
                ChangeTime: 0,
                FileAttributes: info.dwFileAttributes,
            };
            unsafe {
                SetFileInformationByHandle(
                    HANDLE(f.as_raw_handle()),
                    FileBasicInfo,
                    (&restore as *const FILE_BASIC_INFO).cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
                .unwrap();
            }
        }

        let root = base("astra-b02-01-commit-survival");
        set_journal_dir(std::env::temp_dir().join("rf-journals-test"));

        // 1. Destination REMOVED after comparison (`POST_VERIFY_HOOK`) -> source MUST survive!
        {
            let case = root.join("dst_removed_post_verify");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            let src_f = vol_b.join("only_copy.bin");
            let dst_f = dst.join("only_copy.bin");
            std::fs::write(&src_f, b"IRREPLACEABLE-SOURCE-PAYLOAD-01").unwrap();

            let dst_hook = dst_f.clone();
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    std::fs::remove_file(&dst_hook).unwrap();
                }));
            });

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&src_f),
                &dst,
                t.clone(),
                &is_same_vol,
            )
            .expect_err("missing destination at commit must abort source deletion");
            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(
                matches!(
                    ce.report.files[0].2,
                    FileCleanupOutcome::SkippedChangedIdentity { .. }
                ),
                "{:?}",
                ce.report.files
            );
            assert!(ce.recovery_path.as_ref().is_some_and(|p| p.is_file()));
            assert_eq!(
                std::fs::read(&src_f).unwrap(),
                b"IRREPLACEABLE-SOURCE-PAYLOAD-01"
            );
            assert!(!dst_f.exists());
            assert!(
                t.results.lock().unwrap().is_empty(),
                "no destructive undo pair when source survived"
            );
        }

        // 2. Destination REPLACED after comparison (`POST_VERIFY_HOOK`) -> source MUST survive!
        {
            let case = root.join("dst_replaced_post_verify");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            let src_f = vol_b.join("replaced_dst.bin");
            let dst_f = dst.join("replaced_dst.bin");
            std::fs::write(&src_f, b"ORIGINAL-32-BYTE-MOVED-PAYLOAD!!").unwrap();

            let dst_hook = dst_f.clone();
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    std::fs::remove_file(&dst_hook).unwrap();
                    std::fs::write(&dst_hook, b"FOREIGN-32-BYTE-REPLACEMENT-DATA").unwrap();
                }));
            });

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&src_f),
                &dst,
                t.clone(),
                &is_same_vol,
            )
            .expect_err("replaced destination at commit must abort source deletion");
            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(
                matches!(
                    ce.report.files[0].2,
                    FileCleanupOutcome::SkippedChangedIdentity { .. }
                ),
                "{:?}",
                ce.report.files
            );
            assert_eq!(
                std::fs::read(&src_f).unwrap(),
                b"ORIGINAL-32-BYTE-MOVED-PAYLOAD!!"
            );
            assert_eq!(
                std::fs::read(&dst_f).unwrap(),
                b"FOREIGN-32-BYTE-REPLACEMENT-DATA"
            );
            assert!(t.results.lock().unwrap().is_empty());
        }

        // 3. Destination MODIFIED IN PLACE (same size + restored timestamp!) after comparison -> source MUST survive!
        {
            let case = root.join("dst_modified_restored_mtime");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            let src_f = vol_b.join("corrupted_dst.bin");
            let dst_f = dst.join("corrupted_dst.bin");
            std::fs::write(&src_f, b"EXACT-VERIFIED-BYTES-1234567890!").unwrap();

            let dst_hook = dst_f.clone();
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    overwrite_in_place_restoring_mtime(
                        &dst_hook,
                        b"EXACT-CORRUPT!-BYTES-1234567890!",
                    );
                }));
            });

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&src_f),
                &dst,
                t.clone(),
                &is_same_vol,
            )
            .expect_err(
                "in-place destination mutation with restored timestamp must abort source deletion",
            );
            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(
                matches!(
                    ce.report.files[0].2,
                    FileCleanupOutcome::SkippedChangedIdentity { .. }
                ),
                "{:?}",
                ce.report.files
            );
            assert_eq!(
                std::fs::read(&src_f).unwrap(),
                b"EXACT-VERIFIED-BYTES-1234567890!"
            );
            assert!(t.results.lock().unwrap().is_empty());
        }

        // 4. Same-size SOURCE edit with restored timestamp + sibling partial batch + active commit lock proof
        {
            let case = root.join("src_edited_restored_mtime_and_active_lock");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            let src_edited = vol_b.join("edited_src.bin");
            let src_ok = vol_b.join("clean_sibling.bin");
            std::fs::write(&src_edited, b"OLDER-BYTES-AT-COPY-TIME-0000001").unwrap();
            std::fs::write(&src_ok, b"CLEAN-SIBLING-BYTES-000000000002").unwrap();

            let src_hook = src_edited.clone();
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    overwrite_in_place_restoring_mtime(
                        &src_hook,
                        b"NEWER-BYTES-WITH-RESTORED-MTIME!",
                    );
                }));
            });

            let lock_checked = Arc::new(AtomicBool::new(false));
            let lock_checked_cb = lock_checked.clone();
            let commit_lock_fn = move |s_path: &Path, d_path: &Path| {
                // Both `s_path` and `d_path` are held with `FILE_SHARE_READ` ONLY during commit:
                // concurrent write and delete opens MUST be rejected by the OS kernel.
                assert!(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(s_path)
                        .is_err(),
                    "source write must be blocked during commit"
                );
                assert!(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(d_path)
                        .is_err(),
                    "destination write must be blocked during commit"
                );
                assert!(
                    std::fs::OpenOptions::new()
                        .access_mode(0x0001_0000)
                        .share_mode(7)
                        .open(d_path)
                        .is_err(),
                    "destination DELETE open must be blocked during commit"
                );
                lock_checked_cb.store(true, Ordering::SeqCst);
            };
            let cleanup_hooks = CleanupTestHooks {
                worker_threads: None,
                on_before_source_disposition_freeze: None,
                on_file_commit_before_delete: Some(&commit_lock_fn),
                on_dir_commit_before_delete: None,
            };

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_cleanup_hooks(
                Transfer::Move,
                &[src_edited.clone(), src_ok.clone()],
                &dst,
                t.clone(),
                &is_same_vol,
                cleanup_hooks,
            )
            .expect_err("same-size source edit with restored timestamp must retain edited source");

            assert!(
                lock_checked.load(Ordering::SeqCst),
                "commit lock hook executed on clean sibling"
            );
            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(ce.recovery_path.as_ref().is_some_and(|p| p.is_file()));
            assert_eq!(
                std::fs::read(&src_edited).unwrap(),
                b"NEWER-BYTES-WITH-RESTORED-MTIME!"
            );
            assert_eq!(
                std::fs::read(dst.join("edited_src.bin")).unwrap(),
                b"OLDER-BYTES-AT-COPY-TIME-0000001"
            );
            assert!(!src_ok.exists(), "clean sibling source moved cleanly");
            assert_eq!(
                std::fs::read(dst.join("clean_sibling.bin")).unwrap(),
                b"CLEAN-SIBLING-BYTES-000000000002"
            );

            let undo_pairs = t.results.lock().unwrap().clone();
            assert_eq!(
                undo_pairs,
                vec![(src_ok, dst.join("clean_sibling.bin"))],
                "partial undo records ONLY completed item"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Astra B02-02: Propagates directory creation and enumeration failures, validates destination
    /// directory type & identity, preserves failed subtrees and empty source folders without false
    /// success or destructive undo pairs, checks original source directory identity before cleanup,
    /// and never modifies attributes on an unverified replacement file or directory.
    #[test]
    fn b02_02_directory_and_enumeration_failures_preserve_structure_files_and_attributes() {
        use crate::fastdelete::DirCleanupOutcome;
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;

        let root = base("astra-b02-02-dir-enum-safety");
        set_journal_dir(std::env::temp_dir().join("rf-journals-test"));

        // 1. Denied `mkdir` for an empty read-only source directory -> empty source MUST survive!
        {
            let case = root.join("denied_empty_mkdir");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            let empty_src = vol_b.join("empty_vault");
            std::fs::create_dir_all(&empty_src).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            let src_w = long_path(&empty_src);
            unsafe {
                SetFileAttributesW(PCWSTR(src_w.as_ptr()), FILE_ATTRIBUTE_READONLY).unwrap();
            }

            let blocked_dst = dst.join("empty_vault");
            TEST_MKDIR_FAIL_PATHS.with(|slot| {
                slot.borrow_mut().clear();
                slot.borrow_mut().insert(blocked_dst.clone());
            });

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&empty_src),
                &dst,
                t.clone(),
                &is_same_vol,
            )
            .expect_err("denied mkdir on empty source folder must not return Ok(true)");
            TEST_MKDIR_FAIL_PATHS.with(|slot| slot.borrow_mut().clear());

            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(!ce.dir_errors.is_empty(), "dir_errors recorded: {ce:?}");
            assert!(
                empty_src.is_dir(),
                "empty source directory MUST NOT be removed when mkdir failed"
            );
            assert!(
                std::fs::symlink_metadata(&empty_src)
                    .unwrap()
                    .file_attributes()
                    & FILE_ATTRIBUTE_READONLY.0
                    != 0,
                "read-only attribute on empty source directory preserved"
            );
            assert!(!blocked_dst.exists());
            assert!(
                t.results.lock().unwrap().is_empty(),
                "no destructive undo recorded"
            );
            unsafe {
                let _ = SetFileAttributesW(PCWSTR(src_w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0));
            }
        }

        // 2. Denied `mkdir` on a nested directory -> failed subtree and files preserved, no folder-wide undo
        {
            let case = root.join("denied_nested_mkdir");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            let tree = vol_b.join("project");
            let blocked_sub = tree.join("secret_sub");
            let deep_empty = blocked_sub.join("deep_empty");
            std::fs::create_dir_all(&deep_empty).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            std::fs::write(tree.join("readme.txt"), b"ROOT-README").unwrap();
            std::fs::write(blocked_sub.join("design.doc"), b"NESTED-DESIGN").unwrap();

            TEST_MKDIR_FAIL_PATHS.with(|slot| {
                slot.borrow_mut().clear();
                slot.borrow_mut()
                    .insert(dst.join("project").join("secret_sub"));
            });

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&tree),
                &dst,
                t.clone(),
                &is_same_vol,
            )
            .expect_err("denied nested mkdir must surface MoveCleanupError");
            TEST_MKDIR_FAIL_PATHS.with(|slot| slot.borrow_mut().clear());

            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(!ce.dir_errors.is_empty());
            assert!(
                deep_empty.is_dir(),
                "nested empty directory inside failed subtree preserved"
            );
            assert_eq!(
                std::fs::read(blocked_sub.join("design.doc")).unwrap(),
                b"NESTED-DESIGN"
            );
            assert!(
                tree.is_dir(),
                "parent source folder retained because nested subtree survived"
            );
            assert!(
                !t.results.lock().unwrap().iter().any(|(s, _)| s == &tree),
                "top-level folder must NOT be recorded in undo when nested subtree stayed behind"
            );
        }

        // 3. Pre-existing plain file standing at planned destination directory path -> file bytes AND attributes untouched!
        {
            let case = root.join("existing_file_blocks_dir");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            let src_dir = vol_b.join("hidden_ro_folder");
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            std::fs::write(src_dir.join("inside.txt"), b"INSIDE-FOLDER").unwrap();
            let src_w = long_path(&src_dir);
            unsafe {
                SetFileAttributesW(
                    PCWSTR(src_w.as_ptr()),
                    FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0),
                )
                .unwrap();
            }

            // Plan while `dst/hidden_ro_folder` is absent, then place an unrelated writable normal file there before `run_jobs`!
            let p = plan(std::slice::from_ref(&src_dir), &dst, false);
            let blocker_file = dst.join("hidden_ro_folder");
            std::fs::write(&blocker_file, b"UNRELATED-PLAIN-FILE").unwrap();
            let attrs_before = std::fs::symlink_metadata(&blocker_file)
                .unwrap()
                .file_attributes();
            assert_eq!(
                attrs_before & (FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0),
                0
            );

            let t = Arc::new(tracker());
            let out = run_jobs(p, &t, 2, None, Vec::new());
            let mut reserved = HashSet::new();
            let err = finish_with_reserved(
                Transfer::Move,
                std::slice::from_ref(&src_dir),
                &dst,
                &t,
                out,
                &mut reserved,
            )
            .expect_err("existing file blocking planned directory must fail closed");
            assert!(err.downcast_ref::<MoveCleanupError>().is_some());

            let attrs_after = std::fs::symlink_metadata(&blocker_file)
                .unwrap()
                .file_attributes();
            assert_eq!(
                std::fs::read(&blocker_file).unwrap(),
                b"UNRELATED-PLAIN-FILE",
                "blocker file bytes intact"
            );
            assert_eq!(
                attrs_after & (FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0),
                0,
                "SetFileAttributesW must NEVER taint an unverified replacement file"
            );
            assert_eq!(
                std::fs::read(src_dir.join("inside.txt")).unwrap(),
                b"INSIDE-FOLDER"
            );
            unsafe {
                let _ = SetFileAttributesW(PCWSTR(src_w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0));
            }
        }

        // 4. Interrupted `read_dir` enumeration -> entire source subtree preserved untouched, no false success
        {
            let case = root.join("interrupted_enum");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            let enum_dir = vol_b.join("partial_enum");
            std::fs::create_dir_all(&enum_dir).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            std::fs::write(enum_dir.join("a.txt"), b"AAA").unwrap();
            std::fs::write(enum_dir.join("b.txt"), b"BBB").unwrap();
            std::fs::write(enum_dir.join("c.txt"), b"CCC").unwrap();

            TEST_READ_DIR_FAIL_AT.with(|slot| {
                *slot.borrow_mut() = Some((enum_dir.clone(), 1));
            });

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&enum_dir),
                &dst,
                t.clone(),
                &is_same_vol,
            )
            .expect_err("interrupted directory enumeration must fail closed");
            TEST_READ_DIR_FAIL_AT.with(|slot| *slot.borrow_mut() = None);

            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(!ce.plan_errors.is_empty(), "plan_errors recorded: {ce:?}");
            assert_eq!(std::fs::read(enum_dir.join("a.txt")).unwrap(), b"AAA");
            assert_eq!(std::fs::read(enum_dir.join("b.txt")).unwrap(), b"BBB");
            assert_eq!(std::fs::read(enum_dir.join("c.txt")).unwrap(), b"CCC");
            assert!(t.results.lock().unwrap().is_empty());
        }

        // 5. Empty source directory deleted & replaced by a new read-only empty directory before cleanup
        {
            let case = root.join("replaced_empty_src_before_cleanup");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            let empty_swap = vol_b.join("swapped_empty");
            std::fs::create_dir_all(&empty_swap).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            let orig_id = crate::fastdelete::dir_identity(&empty_swap).unwrap();

            let swap_hook = empty_swap.clone();
            let anchor_keep = case.join("keep_orig_mft_slot_occupied");
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    // Rename original aside so NTFS allocates a distinct MFT index for the new directory!
                    std::fs::rename(&swap_hook, &anchor_keep).unwrap();
                    std::fs::create_dir(&swap_hook).unwrap();
                    let w = long_path(&swap_hook);
                    unsafe {
                        SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_ATTRIBUTE_READONLY).unwrap();
                    }
                }));
            });

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&empty_swap),
                &dst,
                t.clone(),
                &is_same_vol,
            )
            .expect_err("replaced empty source directory must not be removed");
            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(
                ce.report.dirs.iter().any(|(d, o)| d == &empty_swap
                    && matches!(o, DirCleanupOutcome::SkippedChangedIdentity { .. })),
                "expected SkippedChangedIdentity, got {:?}",
                ce.report.dirs
            );
            assert!(empty_swap.is_dir(), "replacement empty directory survived");
            assert_ne!(
                crate::fastdelete::dir_identity(&empty_swap).unwrap(),
                orig_id
            );
            assert!(
                std::fs::symlink_metadata(&empty_swap)
                    .unwrap()
                    .file_attributes()
                    & FILE_ATTRIBUTE_READONLY.0
                    != 0,
                "replacement directory read-only attribute untouched"
            );
            assert!(t.results.lock().unwrap().is_empty());
            let w = long_path(&empty_swap);
            unsafe {
                let _ = SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0));
            }
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Astra B02-03: Resume ownership and strict journal identity verification:
    /// - Unrelated same-name `.rfpart` (both on fresh copy and on resume) and swapped `.rfpart`
    ///   have their bytes and read-only attributes preserved 100% untouched.
    /// - Six-field legacy journals and eight-field journals with missing (`"-"`) source or target
    ///   IDs never auto-replace destinations or claim silent completion; they retain `.jrn` and
    ///   require interactive reconfirmation.
    /// - `Op::Rename` records and verifies `src_id`, rejecting both a replaced rename source and
    ///   a missing rename source with an unrelated pre-existing destination while retaining `.jrn`.
    #[test]
    fn b02_03_resume_ownership_protects_foreign_and_swapped_partials_and_requires_identities() {
        use std::os::windows::fs::MetadataExt;

        let root = base("astra-b02-03-strict-resume-ownership");
        let jrn_dir = root.join("journals");
        std::fs::create_dir_all(&jrn_dir).unwrap();
        set_journal_dir(jrn_dir.clone());

        // 1. Unrelated same-name read-only partial on BOTH `resume()` AND fresh `run_job` -> untouched!
        {
            let case = root.join("unrelated_same_name_partial");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let src_f = src_dir.join("ledger.bin");
            let dst_f = dst_dir.join("ledger.bin");
            std::fs::write(&src_f, vec![0x5Au8; 131_072]).unwrap();

            TEST_RESTARTABLE_MIN.with(|c| c.set(Some(64 * 1024)));
            let p = plan(std::slice::from_ref(&src_f), &dst_dir, false);
            let jr = journal_start(
                Transfer::Copy,
                false,
                Verify::Full,
                std::slice::from_ref(&src_f),
                &dst_dir,
                &p,
            )
            .unwrap();
            let tag = jr.path.file_stem().unwrap().to_string_lossy().into_owned();
            let journal = jr.path.clone();
            drop(jr);

            // Foreign read-only file placed at `.ledger.bin.<tag>.rfpart` with NO `"T"` record in journal!
            let foreign_part = part_name(&dst_f, &tag);
            std::fs::write(&foreign_part, b"FOREIGN-UNRELATED-READONLY-PARTIAL").unwrap();
            let fp_w = long_path(&foreign_part);
            unsafe {
                SetFileAttributesW(PCWSTR(fp_w.as_ptr()), FILE_ATTRIBUTE_READONLY).unwrap();
            }

            assert!(
                resume(&journal, Arc::new(tracker())).unwrap(),
                "resume succeeds via salted owned partial"
            );
            TEST_RESTARTABLE_MIN.with(|c| c.set(None));

            assert_eq!(
                std::fs::read(&foreign_part).unwrap(),
                b"FOREIGN-UNRELATED-READONLY-PARTIAL",
                "foreign same-name partial bytes MUST remain untouched"
            );
            assert!(
                std::fs::symlink_metadata(&foreign_part)
                    .unwrap()
                    .file_attributes()
                    & FILE_ATTRIBUTE_READONLY.0
                    != 0,
                "foreign same-name partial read-only attribute MUST remain untouched"
            );
            assert_eq!(std::fs::read(&dst_f).unwrap(), vec![0x5Au8; 131_072]);

            // Fresh copy collision check as well: pre-existing `.rfpart` at `run.tag` is never removed!
            let dst_fresh = dst_dir.join("fresh_target.bin");
            let fixed_tag = "fixed-collision-tag";
            let foreign_fresh_part = part_name(&dst_fresh, fixed_tag);
            std::fs::write(&foreign_fresh_part, b"FOREIGN-PREEXISTING-FRESH-PART").unwrap();
            let ffp_w = long_path(&foreign_fresh_part);
            unsafe {
                SetFileAttributesW(PCWSTR(ffp_w.as_ptr()), FILE_ATTRIBUTE_READONLY).unwrap();
            }
            let t_fresh = tracker();
            let run_fresh = Run {
                tracker: &t_fresh,
                tag: fixed_tag.into(),
                is_move: false,
                dest_root: dst_dir.clone(),
                src_roots: vec![src_f.clone()],
                restartable: false,
                journal_ctx: None,
                resumed_partials: Default::default(),
                stage_dirs: Default::default(),
                stage_hooks: None,
                total: 1,
                done: AtomicU64::new(0),
                cancel: AtomicI32::new(0),
                clock: Mutex::new((Instant::now(), 0)),
                last_report: Mutex::new(Instant::now()),
            };
            let fresh_job = Job {
                src: src_f.clone(),
                dst: dst_fresh.clone(),
                size: 131_072,
                op: Op::Copy,
                replace: false,
                resume: false,
                expected_src_id: None,
                approved_target_id: None,
            };
            run_job(&fresh_job, 0, &run_fresh).unwrap();
            assert_eq!(
                std::fs::read(&foreign_fresh_part).unwrap(),
                b"FOREIGN-PREEXISTING-FRESH-PART"
            );
            assert!(
                std::fs::symlink_metadata(&foreign_fresh_part)
                    .unwrap()
                    .file_attributes()
                    & FILE_ATTRIBUTE_READONLY.0
                    != 0
            );
            assert_eq!(std::fs::read(&dst_fresh).unwrap(), vec![0x5Au8; 131_072]);
            unsafe {
                let _ = SetFileAttributesW(PCWSTR(fp_w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0));
                let _ = SetFileAttributesW(PCWSTR(ffp_w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0));
            }
        }

        // 2. Swapped partial (`"T"` recorded `inode_1`, then replaced on disk by read-only `inode_2`) -> `inode_2` untouched!
        {
            let case = root.join("swapped_partial");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let src_f = src_dir.join("archive.tar");
            let dst_f = dst_dir.join("archive.tar");
            std::fs::write(&src_f, vec![0x33u8; 131_072]).unwrap();

            TEST_RESTARTABLE_MIN.with(|c| c.set(Some(64 * 1024)));
            let p = plan(std::slice::from_ref(&src_f), &dst_dir, false);
            let jr = journal_start(
                Transfer::Copy,
                false,
                Verify::Full,
                std::slice::from_ref(&src_f),
                &dst_dir,
                &p,
            )
            .unwrap();
            let tag = jr.path.file_stem().unwrap().to_string_lossy().into_owned();
            let (owned_part, orig_inode) = allocate_owned_part(&dst_f, &tag).unwrap();
            jr.record_partial(0, &owned_part, orig_inode);
            jr.sync();
            let journal = jr.path.clone();
            drop(jr);

            // Swap `owned_part` aside (holding `orig_inode` open/occupied) and place a foreign read-only file at `owned_part`!
            let held_orig = case.join("held_orig_partial");
            std::fs::rename(&owned_part, &held_orig).unwrap();
            std::fs::write(&owned_part, b"SWAPPED-FOREIGN-PARTIAL-MUST-STAY").unwrap();
            let swapped_inode = plain_file_inode(&owned_part).unwrap();
            assert_ne!(swapped_inode, orig_inode);
            let sw_w = long_path(&owned_part);
            unsafe {
                SetFileAttributesW(PCWSTR(sw_w.as_ptr()), FILE_ATTRIBUTE_READONLY).unwrap();
            }

            assert!(resume(&journal, Arc::new(tracker())).unwrap());
            TEST_RESTARTABLE_MIN.with(|c| c.set(None));

            assert_eq!(
                std::fs::read(&owned_part).unwrap(),
                b"SWAPPED-FOREIGN-PARTIAL-MUST-STAY"
            );
            assert!(
                std::fs::symlink_metadata(&owned_part)
                    .unwrap()
                    .file_attributes()
                    & FILE_ATTRIBUTE_READONLY.0
                    != 0,
                "swapped partial read-only attribute preserved"
            );
            assert_eq!(std::fs::read(&dst_f).unwrap(), vec![0x33u8; 131_072]);
            unsafe {
                let _ = SetFileAttributesW(PCWSTR(sw_w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0));
            }
        }

        // 3. Six-field legacy journal with `replace = 1` -> NEVER auto-replaces without reconfirmation!
        {
            let case = root.join("legacy_six_field_journal");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let src_f = src_dir.join("legacy.txt");
            let dst_f = dst_dir.join("legacy.txt");
            std::fs::write(&src_f, b"NEW-LEGACY-SRC").unwrap();
            std::fs::write(&dst_f, b"EXISTING-TARGET-MUST-SURVIVE").unwrap();

            let journal = jrn_dir.join("legacy-6field.jrn");
            let mut w = crate::journal::Writer::create(&journal).unwrap();
            w.record(&["B", "c", "0", "2", &ps(&dst_dir), &ps(&src_f)])
                .unwrap();
            w.record(&["J", "c", "1", "14", &ps(&src_f), &ps(&dst_f)])
                .unwrap();
            w.record(&["P"]).unwrap();
            w.sync().unwrap();
            drop(w);

            let err = resume(&journal, Arc::new(tracker()))
                .expect_err("6-field Replace must NOT auto-overwrite");
            let re = err
                .downcast_ref::<ResumeError>()
                .expect("typed ResumeError");
            assert!(
                re.issues
                    .iter()
                    .any(|x| matches!(x, ResumeIssue::MissingVerificationIdentity { .. })),
                "expected MissingVerificationIdentity, got {:?}",
                re.issues
            );
            assert!(journal.is_file(), "legacy journal retained");
            assert_eq!(
                std::fs::read(&dst_f).unwrap(),
                b"EXISTING-TARGET-MUST-SURVIVE"
            );

            // Interactive reconfirmation with `KeepBoth` completes safely without overwriting `dst_f`!
            assert!(resume(&journal, Arc::new(answering(Resolve::KeepBoth))).unwrap());
            assert_eq!(
                std::fs::read(&dst_f).unwrap(),
                b"EXISTING-TARGET-MUST-SURVIVE"
            );
            assert_eq!(
                std::fs::read(dst_dir.join("legacy (2).txt")).unwrap(),
                b"NEW-LEGACY-SRC"
            );
            assert!(!journal.exists());
        }

        // 4. Eight-field modern journal with missing (`"-"`) target ID on Replace -> NEVER auto-replaces!
        {
            let case = root.join("modern_eight_field_missing_target_id");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let src_f = src_dir.join("modern.txt");
            let dst_f = dst_dir.join("modern.txt");
            std::fs::write(&src_f, b"MODERN-SOURCE").unwrap();
            std::fs::write(&dst_f, b"UNPROBED-TARGET-MUST-SURVIVE").unwrap();

            let src_node = capture_node_identity(&src_f);
            let journal = jrn_dir.join("modern-missing-target-id.jrn");
            let mut w = crate::journal::Writer::create(&journal).unwrap();
            w.record(&["B", "m", "0", "2", &ps(&dst_dir), &ps(&src_f)])
                .unwrap();
            w.record(&[
                "J",
                "c",
                "1",
                "13",
                &ps(&src_f),
                &ps(&dst_f),
                &encode_opt_node_id(src_node),
                "-",
            ])
            .unwrap();
            w.record(&["P"]).unwrap();
            w.sync().unwrap();
            drop(w);

            let err = resume(&journal, Arc::new(tracker()))
                .expect_err("missing 8-field target ID must NOT auto-Replace");
            let re = err
                .downcast_ref::<ResumeError>()
                .expect("typed ResumeError");
            assert!(
                re.issues
                    .iter()
                    .any(|x| matches!(x, ResumeIssue::MissingVerificationIdentity { .. })),
                "{:?}",
                re.issues
            );
            assert!(journal.is_file(), "journal retained");
            assert_eq!(
                std::fs::read(&dst_f).unwrap(),
                b"UNPROBED-TARGET-MUST-SURVIVE"
            );
            assert_eq!(std::fs::read(&src_f).unwrap(), b"MODERN-SOURCE");
            discard(&journal);
        }

        // 5. Replaced `Op::Rename` source -> rejected (`SourceChanged`) with journal retained!
        {
            let case = root.join("replaced_rename_source");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let src_f = src_dir.join("contract.pdf");
            let dst_f = dst_dir.join("contract.pdf");
            std::fs::write(&src_f, b"ORIGINAL-RENAME-SOURCE").unwrap();

            let p = plan(std::slice::from_ref(&src_f), &dst_dir, true);
            let jr = journal_start(
                Transfer::Move,
                true,
                Verify::Off,
                std::slice::from_ref(&src_f),
                &dst_dir,
                &p,
            )
            .unwrap();
            let journal = jr.path.clone();
            drop(jr);

            // Replace `src_f` with a new file object before `resume()`
            let held_orig = case.join("orig_contract_aside.pdf");
            std::fs::rename(&src_f, &held_orig).unwrap();
            std::fs::write(&src_f, b"REPLACEMENT-WRONG-FILE").unwrap();

            let err = resume(&journal, Arc::new(tracker()))
                .expect_err("replaced rename source must be rejected");
            let re = err
                .downcast_ref::<ResumeError>()
                .expect("typed ResumeError");
            assert!(
                re.issues
                    .iter()
                    .any(|x| matches!(x, ResumeIssue::SourceChanged { .. })),
                "expected SourceChanged, got {:?}",
                re.issues
            );
            assert!(journal.is_file(), "journal retained");
            assert_eq!(std::fs::read(&src_f).unwrap(), b"REPLACEMENT-WRONG-FILE");
            assert!(
                !dst_f.exists(),
                "wrong replacement source was NOT renamed to destination"
            );
            discard(&journal);
        }

        // 6. Missing `Op::Rename` source with an unrelated destination -> rejected (`SourceMissing`), NO false completion!
        {
            let case = root.join("missing_rename_src_unrelated_dst");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let src_f = src_dir.join("tax_return.xlsx");
            let dst_f = dst_dir.join("tax_return.xlsx");
            std::fs::write(&src_f, b"EXPECTED-TAX-RETURN").unwrap();

            let p = plan(std::slice::from_ref(&src_f), &dst_dir, true);
            let jr = journal_start(
                Transfer::Move,
                true,
                Verify::Off,
                std::slice::from_ref(&src_f),
                &dst_dir,
                &p,
            )
            .unwrap();
            let journal = jr.path.clone();
            drop(jr);

            // Source disappears (moved elsewhere, holding its MFT index so the unrelated destination gets a distinct index)
            // while an UNRELATED file sits at `dst_f`!
            let vanished_elsewhere = case.join("moved_elsewhere.xlsx");
            std::fs::rename(&src_f, &vanished_elsewhere).unwrap();
            std::fs::write(&dst_f, b"UNRELATED-FILE-AT-DST").unwrap();

            let err = resume(&journal, Arc::new(tracker())).expect_err(
                "missing rename source + unrelated destination must NOT claim completion",
            );
            let re = err
                .downcast_ref::<ResumeError>()
                .expect("typed ResumeError");
            assert!(
                re.issues
                    .iter()
                    .any(|x| matches!(x, ResumeIssue::SourceMissing { .. })),
                "expected SourceMissing, got {:?}",
                re.issues
            );
            assert!(journal.is_file(), "journal retained on missing source");
            assert_eq!(std::fs::read(&dst_f).unwrap(), b"UNRELATED-FILE-AT-DST");
            discard(&journal);
        }

        // 7. Interactive `tracker.ask.is_some()` + `dst == NotFound` on missing-`src_id` `Op::Rename`
        //    (and `replace=1` `Op::Copy`) -> fails closed (`MissingVerificationIdentity`), source untouched!
        {
            let case = root.join("interactive_missing_src_id_rename_notfound");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let src_f = src_dir.join("unverified_rename.txt");
            let dst_f = dst_dir.join("unverified_rename.txt");
            std::fs::write(&src_f, b"REPLACEMENT-SOURCE-WHILE-CRASHED").unwrap();

            let journal = jrn_dir.join("interactive-rename-missing-srcid.jrn");
            let mut w = crate::journal::Writer::create(&journal).unwrap();
            w.record(&["B", "m", "1", "0", &ps(&dst_dir), &ps(&src_f)])
                .unwrap();
            w.record(&["J", "r", "0", "32", &ps(&src_f), &ps(&dst_f), "-", "-"])
                .unwrap();
            w.record(&["P"]).unwrap();
            w.sync().unwrap();
            drop(w);

            let err = resume(&journal, Arc::new(answering(Resolve::Replace))).expect_err(
                "interactive resume must NOT rename a source when expected_src_id is None",
            );
            let re = err
                .downcast_ref::<ResumeError>()
                .expect("typed ResumeError");
            assert!(
                re.issues
                    .iter()
                    .any(|x| matches!(x, ResumeIssue::MissingVerificationIdentity { .. })),
                "{:?}",
                re.issues
            );
            assert!(
                src_f.is_file() && !dst_f.exists(),
                "source preserved, nothing renamed"
            );
            assert!(journal.is_file(), "journal retained");
            discard(&journal);
        }

        // 8. Resumed legacy `"S"` empty directory (missing `"SI"` / missing `"M"` `dst_dir`) replaced while
        //    crashed -> fails closed (`MoveCleanupError`), preserving the directory and `.jrn`!
        {
            let case = root.join("legacy_s_empty_dir_missing_si");
            let (src_root, dst_dir) = (case.join("src_empty"), case.join("dst"));
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            let journal = jrn_dir.join("legacy-empty-dir.jrn");
            let mut w = crate::journal::Writer::create(&journal).unwrap();
            w.record(&["B", "m", "0", "2", &ps(&dst_dir), &ps(&src_root)])
                .unwrap();
            w.record(&["S", &ps(&src_root)]).unwrap();
            w.record(&["P"]).unwrap();
            w.sync().unwrap();
            drop(w);

            // Simulate replacement of `src_root` while crashed
            std::fs::remove_dir(&src_root).unwrap();
            std::fs::create_dir(&src_root).unwrap();

            let err = resume(&journal, Arc::new(answering(Resolve::Replace)))
                .expect_err("missing SI / unbound dst_dir on resumed move must fail closed");
            assert!(
                err.downcast_ref::<MoveCleanupError>().is_some(),
                "expected MoveCleanupError: {err:#}"
            );
            assert!(
                src_root.is_dir(),
                "replaced empty source directory must NOT be deleted"
            );
            assert!(
                journal.is_file(),
                "journal retained on failed directory cleanup verification"
            );
            discard(&journal);
        }

        // 9. Persisted `"E"` `plan_errors` record survives crash into `resume()` and prevents false `Ok(true)`!
        {
            let case = root.join("persisted_plan_errors_in_journal");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let ok_src = src_dir.join("ok.txt");
            std::fs::write(&ok_src, b"OK-ROOT").unwrap();

            let mut p = plan(std::slice::from_ref(&ok_src), &dst_dir, false);
            let bad_sub = case.join("unreadable_sibling_root");
            p.plan_errors.push((
                bad_sub.clone(),
                "simulated interrupted enumeration on sibling root".into(),
            ));
            let srcs = vec![ok_src.clone(), bad_sub.clone()];
            let jr =
                journal_start(Transfer::Move, false, Verify::Full, &srcs, &dst_dir, &p).unwrap();
            let journal = jr.path.clone();
            drop(jr);

            let err = resume(&journal, Arc::new(tracker()))
                .expect_err("resumed transfer with persisted plan_errors must NOT return Ok(true)");
            let mce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert_eq!(mce.plan_errors.len(), 1);
            assert_eq!(mce.plan_errors[0].0, bad_sub);
            assert!(
                journal.is_file(),
                "journal retained when persisted plan_errors exist"
            );
            discard(&journal);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// B02-11: Undo move preserves pre-existing occupants without clobbering, surfaces denied
    /// basename renames and simulated mixed-volume partial cancellations as `PartialUndoError`,
    /// records actual landed fallback paths, and writes local JSON recovery details.
    #[test]
    fn b02_11_undo_move_reports_partial_occupied_denied_and_cancelled_with_recovery() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = base("b02-11-undo-reporting");
        let jrn_dir = root.join("journals");
        std::fs::create_dir_all(&jrn_dir).unwrap();
        set_journal_dir(jrn_dir);

        // 1. Occupied original name (both `rapor (2).txt` and same-basename `rapor.txt`) ->
        //    never clobbers occupant, lands at `rapor (2).txt`, returns `PartialUndoError` + recovery JSON.
        {
            let case = root.join("occupied_orig");
            let (orig_dir, moved_dir) = (case.join("orig"), case.join("moved"));
            std::fs::create_dir_all(&orig_dir).unwrap();
            std::fs::create_dir_all(&moved_dir).unwrap();

            let orig_src = orig_dir.join("rapor.txt");
            let moved_dst = moved_dir.join("rapor (2).txt");
            std::fs::write(&orig_src, b"OCCUPANT-BYTES-MUST-SURVIVE").unwrap();
            std::fs::write(&moved_dst, b"UNDONE-ORIGINAL-BYTES").unwrap();

            let expected = vec![(orig_src.clone(), moved_dst.clone())];
            let ut = Arc::new(answering(Resolve::Replace));
            let err = undo_move(&expected, ut.clone())
                .expect_err("occupied original name must return PartialUndoError, not Ok(true)");
            let pe = err
                .downcast_ref::<PartialUndoError>()
                .expect("typed PartialUndoError");
            assert_eq!(
                std::fs::read(&orig_src).unwrap(),
                b"OCCUPANT-BYTES-MUST-SURVIVE"
            );
            let actual_landed = orig_dir.join("rapor (2).txt");
            assert_eq!(
                std::fs::read(&actual_landed).unwrap(),
                b"UNDONE-ORIGINAL-BYTES"
            );
            assert_eq!(pe.rename_issues.len(), 1);
            assert_eq!(
                pe.rename_issues[0].kind,
                UndoIssueKind::OriginalNameOccupied
            );
            assert_eq!(pe.rename_issues[0].actual_landed, actual_landed);
            assert!(pe.recovery_path.as_ref().is_some_and(|p| p.is_file()));
            assert_eq!(ut.results.lock().unwrap()[0].1, actual_landed);
        }

        // 2. Denied rename (`ERROR_SHARING_VIOLATION` via open handle without `FILE_SHARE_DELETE`) ->
        //    never claims full restoration; reports actual landed path + recovery JSON.
        {
            let case = root.join("denied_rename");
            let (orig_dir, moved_dir) = (case.join("orig"), case.join("moved"));
            std::fs::create_dir_all(&orig_dir).unwrap();
            std::fs::create_dir_all(&moved_dir).unwrap();

            let orig_src = orig_dir.join("rapor.txt");
            let moved_dst = moved_dir.join("rapor (2).txt");
            std::fs::write(&moved_dst, b"DENIED-RENAME-PAYLOAD").unwrap();

            let held_slot: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
            let held_hook = held_slot.clone();
            PRE_UNDO_RENAME_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |landed, _| {
                    let f = std::fs::OpenOptions::new()
                        .read(true)
                        .share_mode(1 | 2)
                        .open(landed)
                        .unwrap();
                    *held_hook.lock().unwrap() = Some(f);
                }));
            });

            let expected = vec![(orig_src.clone(), moved_dst.clone())];
            let ut = Arc::new(tracker());
            let err = undo_move(&expected, ut.clone())
                .expect_err("denied basename rename must return PartialUndoError");
            PRE_UNDO_RENAME_HOOK.with(|slot| *slot.borrow_mut() = None);
            drop(held_slot.lock().unwrap().take());

            let pe = err
                .downcast_ref::<PartialUndoError>()
                .expect("typed PartialUndoError");
            let actual_landed = orig_dir.join("rapor (2).txt");
            assert!(!orig_src.exists(), "rename was denied");
            assert_eq!(
                std::fs::read(&actual_landed).unwrap(),
                b"DENIED-RENAME-PAYLOAD"
            );
            assert_eq!(pe.rename_issues.len(), 1);
            assert!(matches!(
                pe.rename_issues[0].kind,
                UndoIssueKind::RenameFailed { .. }
            ));
            assert_eq!(pe.rename_issues[0].actual_landed, actual_landed);
            assert!(pe.recovery_path.as_ref().is_some_and(|p| p.is_file()));
        }

        // 3. Simulated mixed-volume mid-undo cancellation -> restores completed same-volume item,
        //    preserves interrupted cross-volume item, and reports `PartialUndoError` with recovery JSON.
        {
            let case = root.join("mixed_vol_cancel");
            let orig_dir = case.join("vol_a_orig");
            let same_stage = case.join("vol_a_stage");
            let cross_stage = case.join("vol_b_stage");
            std::fs::create_dir_all(&orig_dir).unwrap();
            std::fs::create_dir_all(&same_stage).unwrap();
            std::fs::create_dir_all(&cross_stage).unwrap();

            let orig_a = orig_dir.join("fast.txt");
            let moved_a = same_stage.join("fast (2).txt");
            let orig_b = orig_dir.join("large.bin");
            let moved_b = cross_stage.join("large (2).bin");
            let big_bytes = vec![0x5Au8; 16 << 20];
            std::fs::write(&moved_a, b"FAST-SAME-VOL").unwrap();
            std::fs::write(&moved_b, &big_bytes).unwrap();

            let cancel_flag = Arc::new(AtomicBool::new(false));
            let cf = cancel_flag.clone();
            let ut = Arc::new(Tracker::new(
                Box::new(move |_, _, name| {
                    if name.as_deref() == Some("large (2).bin") {
                        cf.store(true, Ordering::Relaxed);
                    }
                }),
                cancel_flag,
            ));

            let is_same_vol = simulated_same_vol(&cross_stage);
            let expected = vec![
                (orig_a.clone(), moved_a.clone()),
                (orig_b.clone(), moved_b.clone()),
            ];
            let err = undo_move_with_volume_check(&expected, ut.clone(), &is_same_vol)
                .expect_err("mid-undo mixed-volume cancellation after item 1 moved must surface PartialUndoError");
            let pe = err
                .downcast_ref::<PartialUndoError>()
                .expect("typed PartialUndoError");
            assert!(pe.cancelled);
            assert_eq!(std::fs::read(&orig_a).unwrap(), b"FAST-SAME-VOL");
            assert_eq!(
                std::fs::read(&moved_b).unwrap(),
                big_bytes,
                "interrupted cross-volume item preserved"
            );
            assert_eq!(pe.exact_restored.len(), 1);
            assert_eq!(pe.unrestored.len(), 1);
            assert_eq!(pe.unrestored[0].current_location, moved_b);
            assert!(pe.recovery_path.as_ref().is_some_and(|p| p.is_file()));
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Astra B03-01: Empty and nested destination directories remain delete- and replacement-protected
    /// across source directory disposition and source-handle close, or fail safely retaining the source
    /// directory with an accurate `MoveCleanupError`, untouched foreign metadata, and accurate undo pairs.
    #[test]
    fn b03_01_empty_and_nested_destination_directory_survival_across_commit() {
        use crate::fastdelete::DirCleanupOutcome;
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        struct Barrier {
            parties: usize,
            state: Mutex<(usize, usize)>,
            cv: std::sync::Condvar,
        }
        impl Barrier {
            fn new(parties: usize) -> Self {
                Self {
                    parties,
                    state: Mutex::new((0, 0)),
                    cv: std::sync::Condvar::new(),
                }
            }
            fn wait(&self) {
                let mut g = self.state.lock().unwrap();
                let cur_gen = g.1;
                g.0 += 1;
                if g.0 == self.parties {
                    g.0 = 0;
                    g.1 = cur_gen.wrapping_add(1);
                    self.cv.notify_all();
                    return;
                }
                let deadline = Instant::now() + Duration::from_secs(20);
                while g.1 == cur_gen {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    assert!(!rem.is_zero(), "bounded test barrier timed out after 20s");
                    let (ng, res) = self.cv.wait_timeout(g, rem).unwrap();
                    g = ng;
                    assert!(
                        !res.timed_out() || g.1 != cur_gen,
                        "bounded test barrier timed out after 20s"
                    );
                }
            }
        }
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;

        let root = base("b03-01-empty-dst-dir-survival");
        let jrn_dir = root.join("journals");
        std::fs::create_dir_all(&jrn_dir).unwrap();
        set_journal_dir(jrn_dir);

        // 1. Deterministic 2-thread barrier during commit interval (empty top-level AND nested empty tree):
        //    concurrent `remove_dir` and `rename` replacement on the verified destination are blocked by
        //    the OS kernel throughout source disposition and source-handle close.
        {
            let case = root.join("barrier_protected_empty_and_nested");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            let empty_top = vol_b.join("empty_top");
            let nested_parent = vol_b.join("nested_parent");
            let nested_leaf = nested_parent.join("nested_empty");
            std::fs::create_dir_all(&empty_top).unwrap();
            std::fs::create_dir_all(&nested_leaf).unwrap();
            std::fs::create_dir_all(&dst).unwrap();

            for (label, src_item, expected_leaves) in [
                ("empty_top", empty_top.clone(), 1usize),
                ("nested_tree", nested_parent.clone(), 2usize),
            ] {
                let target_dst = dst.join(src_item.file_name().unwrap());
                let enter_barrier = Arc::new(Barrier::new(2));
                let leave_barrier = Arc::new(Barrier::new(2));
                let observed_dst: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));

                let eb_racer = enter_barrier.clone();
                let lb_racer = leave_barrier.clone();
                let obs_racer = observed_dst.clone();
                let aside_base = case.join(format!("racer_aside_{label}"));
                let racer = std::thread::spawn(move || {
                    for step in 0..expected_leaves {
                        eb_racer.wait();
                        let cur_dst = obs_racer
                            .lock()
                            .unwrap()
                            .clone()
                            .expect("dst path published at barrier");
                        assert!(
                            std::fs::remove_dir(&cur_dst).is_err(),
                            "concurrent destination directory deletion MUST be blocked during commit ({label} step {step})"
                        );
                        let aside = aside_base.with_file_name(format!("aside_{label}_{step}"));
                        assert!(
                            std::fs::rename(&cur_dst, &aside).is_err(),
                            "concurrent destination directory rename/replacement MUST be blocked during commit ({label} step {step})"
                        );
                        lb_racer.wait();
                    }
                });

                let eb_cb = enter_barrier.clone();
                let lb_cb = leave_barrier.clone();
                let obs_cb = observed_dst.clone();
                let hook_fn = move |_src_d: &Path, dst_d: &Path| {
                    *obs_cb.lock().unwrap() = Some(dst_d.to_path_buf());
                    eb_cb.wait();
                    lb_cb.wait();
                };

                let t = Arc::new(tracker());
                let is_same_vol = simulated_same_vol(&vol_b);
                assert!(
                    transfer_with_dir_commit_hook(
                        Transfer::Move,
                        std::slice::from_ref(&src_item),
                        &dst,
                        t.clone(),
                        &is_same_vol,
                        Some(&hook_fn),
                    )
                    .unwrap(),
                    "protected directory commit succeeded for {label}"
                );
                racer.join().unwrap();

                assert!(
                    !src_item.exists(),
                    "source directory removed after protected commit ({label})"
                );
                assert!(
                    target_dst.is_dir(),
                    "verified destination directory survived commit ({label})"
                );
                if expected_leaves == 2 {
                    assert!(
                        target_dst.join("nested_empty").is_dir(),
                        "nested empty destination survived"
                    );
                }
                assert_eq!(
                    *t.results.lock().unwrap(),
                    vec![(src_item, target_dst)],
                    "exact undo pair recorded ({label})"
                );
            }
        }

        // 2. Destination removed or replaced (by new read-only folder or hidden plain file) before
        //    protection acquisition on both empty and nested directories -> source survives, zero
        //    foreign attribute mutation, no false success or bogus undo pair!
        {
            let case = root.join("pre_lock_removal_and_replacement");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst).unwrap();

            // 2a. Empty source with destination removed before cleanup
            let empty_src = vol_b.join("vanished_dst_empty");
            std::fs::create_dir_all(&empty_src).unwrap();
            let src_w = long_path(&empty_src);
            unsafe {
                SetFileAttributesW(PCWSTR(src_w.as_ptr()), FILE_ATTRIBUTE_READONLY).unwrap();
            }
            let dst_vanish = dst.join("vanished_dst_empty");
            let dv_hook = dst_vanish.clone();
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    let w = long_path(&dv_hook);
                    unsafe {
                        let _ =
                            SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0));
                    }
                    std::fs::remove_dir(&dv_hook).unwrap();
                }));
            });
            let t1 = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err1 = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&empty_src),
                &dst,
                t1.clone(),
                &is_same_vol,
            )
            .expect_err("vanished empty destination must retain source");
            let ce1 = err1
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(ce1.report.dirs.iter().any(|(d, o)| d == &empty_src
                && matches!(o, DirCleanupOutcome::SkippedChangedIdentity { .. })));
            assert!(
                empty_src.is_dir(),
                "empty source survived vanished destination"
            );
            assert_ne!(
                std::fs::symlink_metadata(&empty_src)
                    .unwrap()
                    .file_attributes()
                    & FILE_ATTRIBUTE_READONLY.0,
                0,
                "source read-only attribute untouched"
            );
            assert!(t1.results.lock().unwrap().is_empty());
            unsafe {
                let _ = SetFileAttributesW(PCWSTR(src_w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0));
            }

            // 2b. Nested empty directory replaced by an unrelated hidden plain file before cleanup
            let nested_root = vol_b.join("nested_swapped_root");
            let nested_child = nested_root.join("inner_empty");
            std::fs::create_dir_all(&nested_child).unwrap();
            let dst_child = dst.join("nested_swapped_root").join("inner_empty");
            let dc_hook = dst_child.clone();
            let held_old = case.join("held_old_inner_empty");
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    std::fs::rename(&dc_hook, &held_old).unwrap();
                    std::fs::write(&dc_hook, b"FOREIGN-REPLACEMENT-FILE").unwrap();
                    let w = long_path(&dc_hook);
                    unsafe {
                        SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_ATTRIBUTE_HIDDEN).unwrap();
                    }
                }));
            });
            let t2 = Arc::new(tracker());
            let err2 = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&nested_root),
                &dst,
                t2.clone(),
                &is_same_vol,
            )
            .expect_err("replaced nested destination must retain nested source subtree");
            let ce2 = err2
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(ce2.report.dirs.iter().any(|(d, o)| d == &nested_child
                && matches!(o, DirCleanupOutcome::SkippedChangedIdentity { .. })));
            assert!(
                nested_child.is_dir() && nested_root.is_dir(),
                "nested source structure preserved"
            );
            assert_eq!(
                std::fs::read(&dst_child).unwrap(),
                b"FOREIGN-REPLACEMENT-FILE"
            );
            assert_eq!(
                std::fs::symlink_metadata(&dst_child)
                    .unwrap()
                    .file_attributes()
                    & (FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_READONLY.0),
                FILE_ATTRIBUTE_HIDDEN.0,
                "foreign replacement file metadata untouched"
            );
            assert!(
                t2.results.lock().unwrap().is_empty(),
                "no false undo pair for retained nested tree"
            );
        }

        // 3. Failure to acquire destination delete-protection (conflicting `DELETE` handle held on
        //    destination for both empty and nested directories) -> fails closed retaining source!
        {
            let case = root.join("protection_acquisition_failure");
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            let empty_src = vol_b.join("unprotectable_empty");
            let nested_src = vol_b.join("unprotectable_parent");
            let nested_sub = nested_src.join("sub_empty");
            std::fs::create_dir_all(&empty_src).unwrap();
            std::fs::create_dir_all(&nested_sub).unwrap();
            std::fs::create_dir_all(&dst).unwrap();

            for (src_item, lock_rel) in [
                (empty_src.clone(), PathBuf::from("unprotectable_empty")),
                (
                    nested_src.clone(),
                    PathBuf::from("unprotectable_parent").join("sub_empty"),
                ),
            ] {
                let target_lock_path = dst.join(&lock_rel);
                let held_delete_handle: Arc<Mutex<Option<std::fs::File>>> =
                    Arc::new(Mutex::new(None));
                let h_slot = held_delete_handle.clone();
                let tl_hook = target_lock_path.clone();
                POST_VERIFY_HOOK.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move || {
                        // Hold `DELETE` (0x0001_0000) with read+write sharing: `dir_identity(share_mode(7))`
                        // would pass, whereas `open_protected_verified_dst_dir(share_mode(1))` is rejected!
                        let f = std::fs::OpenOptions::new()
                            .access_mode(0x0001_0000)
                            .share_mode(1 | 2)
                            .custom_flags(0x0200_0000 | 0x0020_0000)
                            .open(&tl_hook)
                            .unwrap();
                        *h_slot.lock().unwrap() = Some(f);
                    }));
                });

                let t = Arc::new(tracker());
                let is_same_vol = simulated_same_vol(&vol_b);
                let err = transfer_with_volume_check(
                    Transfer::Move,
                    std::slice::from_ref(&src_item),
                    &dst,
                    t.clone(),
                    &is_same_vol,
                )
                .expect_err(
                    "inability to acquire delete-protection on destination must retain source",
                );
                drop(held_delete_handle.lock().unwrap().take());

                let ce = err
                    .downcast_ref::<MoveCleanupError>()
                    .expect("typed MoveCleanupError");
                assert!(
                    ce.report
                        .dirs
                        .iter()
                        .any(|(_, o)| matches!(o, DirCleanupOutcome::Failed { .. })),
                    "expected DirCleanupOutcome::Failed, got {:?}",
                    ce.report.dirs
                );
                assert!(ce.recovery_path.as_ref().is_some_and(|p| p.is_file()));
                assert!(
                    src_item.is_dir(),
                    "source directory survived protection failure"
                );
                assert!(t.results.lock().unwrap().is_empty());
            }
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Astra B03-02: Staging writes and final destination rename/replacement remain bound to the
    /// protected handle or controlled `SE_DACL_PROTECTED` `.rfstage-*` namespace across fresh,
    /// restartable carry-on, and failed-restart fallback paths, plus same-volume `Op::Rename`.
    #[test]
    fn b03_02_staging_write_and_final_replace_ownership_across_fresh_restart_and_fallback() {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        struct Barrier {
            parties: usize,
            state: Mutex<(usize, usize)>,
            cv: std::sync::Condvar,
        }
        impl Barrier {
            fn new(parties: usize) -> Self {
                Self {
                    parties,
                    state: Mutex::new((0, 0)),
                    cv: std::sync::Condvar::new(),
                }
            }
            fn wait(&self) {
                let mut g = self.state.lock().unwrap();
                let cur_gen = g.1;
                g.0 += 1;
                if g.0 == self.parties {
                    g.0 = 0;
                    g.1 = cur_gen.wrapping_add(1);
                    self.cv.notify_all();
                    return;
                }
                let deadline = Instant::now() + Duration::from_secs(20);
                while g.1 == cur_gen {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    assert!(!rem.is_zero(), "bounded test barrier timed out after 20s");
                    let (ng, res) = self.cv.wait_timeout(g, rem).unwrap();
                    g = ng;
                    assert!(
                        !res.timed_out() || g.1 != cur_gen,
                        "bounded test barrier timed out after 20s"
                    );
                }
            }
        }
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;

        fn set_ro_hidden(p: &Path) {
            let w = long_path(p);
            unsafe {
                SetFileAttributesW(
                    PCWSTR(w.as_ptr()),
                    FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0),
                )
                .unwrap();
            }
        }

        fn clear_attrs(p: &Path) {
            let w = long_path(p);
            unsafe {
                let _ = SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0));
            }
        }

        fn assert_ro_hidden_preserved(p: &Path, expected_bytes: &[u8]) {
            assert_eq!(
                std::fs::read(p).unwrap(),
                expected_bytes,
                "unrelated bytes must remain untouched"
            );
            let attrs = std::fs::symlink_metadata(p).unwrap().file_attributes();
            assert_eq!(
                attrs & (FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0),
                FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0,
                "unrelated READONLY | HIDDEN attributes must remain untouched on {}",
                p.display()
            );
        }

        fn spawn_authentic_midstream_crash_partial(
            src_file: &Path,
            part_file: &Path,
            sig_file: &Path,
        ) -> u64 {
            let _ = std::fs::remove_file(sig_file);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "fastcopy::tests::resume_protects_third_party_destinations_handles_access_revocation_and_both_restart_paths",
                    "--nocapture",
                ])
                .env("RF_TEST_CRASH_MID_COPY_HELPER", "1")
                .env("RF_TEST_CRASH_SRC", src_file)
                .env("RF_TEST_CRASH_DST", part_file)
                .env("RF_TEST_CRASH_SIG", sig_file)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn mid-copy crash helper");
            let deadline = Instant::now() + Duration::from_secs(20);
            while !sig_file.is_file() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
            let stopped: u64 = std::fs::read_to_string(sig_file)
                .expect("midstream checkpoint signal")
                .trim()
                .parse()
                .expect("transferred bytes");
            stopped
        }

        let root = base("b03-02-staging-and-replace-ownership");
        let jrn_dir = root.join("journals");
        std::fs::create_dir_all(&jrn_dir).unwrap();
        set_journal_dir(jrn_dir);

        // 1. Fresh non-restartable staging (`StageWritePhase::FreshHandle`): synchronized barrier
        //    after allocation and before writing proves the staging handle AND controlled `.rfstage-*`
        //    directory block deletion, rename/substitution, and writes throughout staging.
        {
            let case = root.join("fresh_handle_pre_write_barrier");
            let (vol_b, dst_dir) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let src_f = vol_b.join("fresh_doc.bin");
            let payload = vec![0x42u8; 131_072];
            std::fs::write(&src_f, &payload).unwrap();

            let enter = Arc::new(Barrier::new(2));
            let leave = Arc::new(Barrier::new(2));
            let published_stage: Arc<Mutex<Option<(StageWritePhase, PathBuf)>>> =
                Arc::new(Mutex::new(None));

            let eb_r = enter.clone();
            let lb_r = leave.clone();
            let pub_r = published_stage.clone();
            let aside_try = case.join("fresh_stage_aside.tmp");
            let racer = std::thread::spawn(move || {
                eb_r.wait();
                let (phase, stage_path) = pub_r
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("stage path at barrier");
                assert_eq!(phase, StageWritePhase::FreshHandle);
                assert!(
                    std::fs::remove_file(&stage_path).is_err(),
                    "allocated staging handle must block delete"
                );
                assert!(
                    std::fs::rename(&stage_path, &aside_try).is_err(),
                    "allocated staging handle must block rename"
                );
                assert!(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&stage_path)
                        .is_err(),
                    "allocated staging handle must block concurrent writes"
                );
                let stage_parent = stage_path.parent().unwrap();
                assert!(
                    std::fs::remove_dir(stage_parent).is_err(),
                    "pinned .rfstage-* directory must block removal"
                );
                lb_r.wait();
            });

            let eb_c = enter.clone();
            let lb_c = leave.clone();
            let pub_c = published_stage.clone();
            let pre_write_cb = move |phase: StageWritePhase, _s: &Path, _d: &Path, sp: &Path| {
                *pub_c.lock().unwrap() = Some((phase, sp.to_path_buf()));
                eb_c.wait();
                lb_c.wait();
            };
            let hooks = StageTestHooks {
                on_before_stage_write: Some(&pre_write_cb),
                on_before_final_commit: None,
                ..Default::default()
            };

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            assert!(
                transfer_with_stage_hooks(
                    Transfer::Move,
                    std::slice::from_ref(&src_f),
                    &dst_dir,
                    t.clone(),
                    &is_same_vol,
                    Some(&hooks),
                )
                .unwrap()
            );
            racer.join().unwrap();
            assert!(!src_f.exists(), "verified move source cleaned up");
            assert_eq!(
                std::fs::read(dst_dir.join("fresh_doc.bin")).unwrap(),
                payload
            );
            let leftover_stage_dirs = std::fs::read_dir(&dst_dir)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(".rfstage-"))
                .count();
            assert_eq!(
                leftover_stage_dirs, 0,
                "empty .rfstage-* directory pruned cleanly"
            );
        }

        // 2. Fresh restartable staging (`StageWritePhase::FreshRestartable`): synchronized late
        //    intruder planted at `stage_path` before `CopyFile2` writes is rejected atomically by
        //    `COPY_FILE_FAIL_IF_EXISTS | COPY_FILE_RESTARTABLE` without touching intruder bytes/attrs!
        TEST_RESTARTABLE_MIN.with(|c| c.set(Some(64 * 1024)));
        {
            let case = root.join("fresh_restartable_pre_write_intruder");
            let (vol_b, dst_dir) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let src_f = vol_b.join("fresh_big.bin");
            let src_payload = vec![0x77u8; 262_144];
            std::fs::write(&src_f, &src_payload).unwrap();

            let enter = Arc::new(Barrier::new(2));
            let leave = Arc::new(Barrier::new(2));
            let stage_slot: Arc<Mutex<Option<(StageWritePhase, PathBuf)>>> =
                Arc::new(Mutex::new(None));

            let eb_r = enter.clone();
            let lb_r = leave.clone();
            let slot_r = stage_slot.clone();
            let racer = std::thread::spawn(move || {
                eb_r.wait();
                let (phase, sp) = slot_r.lock().unwrap().clone().unwrap();
                assert_eq!(phase, StageWritePhase::FreshRestartable);
                std::fs::write(&sp, b"FOREIGN-FRESH-STAGE-INTRUDER").unwrap();
                set_ro_hidden(&sp);
                lb_r.wait();
                sp
            });

            let eb_c = enter.clone();
            let lb_c = leave.clone();
            let slot_c = stage_slot.clone();
            let pre_write_cb = move |phase: StageWritePhase, _s: &Path, _d: &Path, sp: &Path| {
                *slot_c.lock().unwrap() = Some((phase, sp.to_path_buf()));
                eb_c.wait();
                lb_c.wait();
            };
            let hooks = StageTestHooks {
                on_before_stage_write: Some(&pre_write_cb),
                on_before_final_commit: None,
                ..Default::default()
            };

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_stage_hooks(
                Transfer::Move,
                std::slice::from_ref(&src_f),
                &dst_dir,
                t.clone(),
                &is_same_vol,
                Some(&hooks),
            )
            .expect_err("fresh restartable staging collision must fail closed");
            let intruder_path = racer.join().unwrap();

            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(
                !ce.safety_errors.is_empty(),
                "expected safety_errors: {ce:?}"
            );
            assert!(
                ce.recovery_path.as_ref().is_some_and(|p| p.is_file()),
                "recovery JSON written"
            );
            let retained_jrn = ce.journal_path.clone().expect("journal_path attached");
            assert!(
                retained_jrn.is_file(),
                "recoverable .jrn retained on uncertainty"
            );
            assert_ro_hidden_preserved(&intruder_path, b"FOREIGN-FRESH-STAGE-INTRUDER");
            assert_eq!(
                std::fs::read(&src_f).unwrap(),
                src_payload,
                "source file preserved intact"
            );
            assert!(
                !dst_dir.join("fresh_big.bin").exists(),
                "no false destination file"
            );
            assert!(t.results.lock().unwrap().is_empty(), "no false undo pair");
            clear_attrs(&intruder_path);
            discard(&retained_jrn);
        }

        // 3. Resumed restartable carry-on (`StageWritePhase::ResumeCarryOn`): synchronized barrier
        //    after `resume()` validation and before writing proves `locked.hold` blocks deletion,
        //    rename/substitution, and writes until handle-based relocation into `.rfstage-*`, while
        //    preserving genuine `RESTART_CARRIED_ON_COUNT`!
        {
            let case = root.join("restart_carry_on_pre_write_barrier");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let payload_carry: Vec<u8> = (0..(8 * 1024 * 1024u32))
                .map(|i| ((i * 19 + 5) % 251) as u8)
                .collect();
            let s_carry = src_dir.join("carry_protected.bin");
            let d_carry = dst_dir.join("carry_protected.bin");
            std::fs::write(&s_carry, &payload_carry).unwrap();

            let p = plan(std::slice::from_ref(&s_carry), &dst_dir, false);
            let jr = journal_start(
                Transfer::Move,
                false,
                Verify::Full,
                std::slice::from_ref(&s_carry),
                &dst_dir,
                &p,
            )
            .unwrap();
            let tag = jr.path.file_stem().unwrap().to_string_lossy().into_owned();
            let (part_carry, inode_carry) = allocate_owned_part(&d_carry, &tag).unwrap();
            jr.record_partial(0, &part_carry, inode_carry);
            jr.sync();
            let journal = jr.path.clone();
            drop(jr);

            let stopped = spawn_authentic_midstream_crash_partial(
                &s_carry,
                &part_carry,
                &case.join("carry1.sig"),
            );
            assert!(stopped > 0 && stopped < payload_carry.len() as u64);

            let enter = Arc::new(Barrier::new(2));
            let leave = Arc::new(Barrier::new(2));
            let slot: Arc<Mutex<Option<(StageWritePhase, PathBuf)>>> = Arc::new(Mutex::new(None));

            let eb_r = enter.clone();
            let lb_r = leave.clone();
            let slot_r = slot.clone();
            let aside_try = case.join("carry_aside.tmp");
            let racer = std::thread::spawn(move || {
                eb_r.wait();
                let (phase, validated_part) = slot_r.lock().unwrap().clone().unwrap();
                assert_eq!(phase, StageWritePhase::ResumeCarryOn);
                assert!(
                    std::fs::remove_file(&validated_part).is_err(),
                    "validated resumed partial MUST block delete before writing"
                );
                assert!(
                    std::fs::rename(&validated_part, &aside_try).is_err(),
                    "validated resumed partial MUST block rename/substitution before writing"
                );
                assert!(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&validated_part)
                        .is_err(),
                    "validated resumed partial MUST block concurrent writes before CopyFile2"
                );
                lb_r.wait();
            });

            let eb_c = enter.clone();
            let lb_c = leave.clone();
            let slot_c = slot.clone();
            let pre_write_cb = move |phase: StageWritePhase, _s: &Path, _d: &Path, sp: &Path| {
                *slot_c.lock().unwrap() = Some((phase, sp.to_path_buf()));
                eb_c.wait();
                lb_c.wait();
            };
            let hooks = StageTestHooks {
                on_before_stage_write: Some(&pre_write_cb),
                on_before_final_commit: None,
                ..Default::default()
            };

            let carried_before = RESTART_CARRIED_ON_COUNT.load(Ordering::Relaxed);
            let fallback_before = RESTART_FALLBACK_COUNT.load(Ordering::Relaxed);
            assert!(resume_with_stage_hooks(&journal, Arc::new(tracker()), Some(&hooks)).unwrap());
            racer.join().unwrap();

            assert_eq!(
                RESTART_CARRIED_ON_COUNT.load(Ordering::Relaxed) - carried_before,
                1
            );
            assert_eq!(
                RESTART_FALLBACK_COUNT.load(Ordering::Relaxed) - fallback_before,
                0
            );
            assert!(!s_carry.exists() && !part_carry.exists() && !journal.exists());
            assert_eq!(std::fs::read(&d_carry).unwrap(), payload_carry);
        }

        // 4. Failed-restart fallback (`StageWritePhase::FallbackRestartable`): synchronized late
        //    intruder at fallback staging path before fallback write leaves intruder & attributes
        //    untouched, retains source + approved target + `.jrn`, and preserves `RESTART_FALLBACK_COUNT`!
        {
            let case = root.join("fallback_pre_write_intruder");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();
            let payload_fb: Vec<u8> = (0..262_144u32)
                .map(|i| ((i * 31 + 11) % 251) as u8)
                .collect();
            let s_fb = src_dir.join("fb_item.bin");
            let d_fb = dst_dir.join("fb_item.bin");
            std::fs::write(&s_fb, &payload_fb).unwrap();
            std::fs::write(&d_fb, b"APPROVED-EXISTING-TARGET").unwrap();

            let mut p = plan(std::slice::from_ref(&s_fb), &dst_dir, false);
            let n_c = p.conflicts.len();
            p.resolve(&vec![Resolve::Replace; n_c]);
            let jr = journal_start(
                Transfer::Move,
                false,
                Verify::Full,
                std::slice::from_ref(&s_fb),
                &dst_dir,
                &p,
            )
            .unwrap();
            let tag = jr.path.file_stem().unwrap().to_string_lossy().into_owned();
            let (part_fb, inode_fb) = allocate_owned_part(&d_fb, &tag).unwrap();
            jr.record_partial(0, &part_fb, inode_fb);
            jr.sync();
            let journal = jr.path.clone();
            drop(jr);

            // Corrupt + read-only on OUR owned partial forces `CopyFile2(restart=true)` to fail and fall back
            std::fs::write(&part_fb, vec![0xCCu8; payload_fb.len() + 4096]).unwrap();
            let pfw = long_path(&part_fb);
            unsafe {
                SetFileAttributesW(PCWSTR(pfw.as_ptr()), FILE_ATTRIBUTE_READONLY).unwrap();
            }

            let enter = Arc::new(Barrier::new(2));
            let leave = Arc::new(Barrier::new(2));
            let fb_slot: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));

            let eb_r = enter.clone();
            let lb_r = leave.clone();
            let slot_r = fb_slot.clone();
            let racer = std::thread::spawn(move || {
                eb_r.wait();
                let sp = slot_r.lock().unwrap().clone().unwrap();
                std::fs::write(&sp, b"FOREIGN-FALLBACK-STAGE-INTRUDER").unwrap();
                set_ro_hidden(&sp);
                lb_r.wait();
                sp
            });

            let eb_c = enter.clone();
            let lb_c = leave.clone();
            let slot_c = fb_slot.clone();
            let pre_write_cb = move |phase: StageWritePhase, _s: &Path, _d: &Path, sp: &Path| {
                if phase == StageWritePhase::FallbackRestartable {
                    *slot_c.lock().unwrap() = Some(sp.to_path_buf());
                    eb_c.wait();
                    lb_c.wait();
                }
            };
            let hooks = StageTestHooks {
                on_before_stage_write: Some(&pre_write_cb),
                on_before_final_commit: None,
                ..Default::default()
            };

            let fallback_before = RESTART_FALLBACK_COUNT.load(Ordering::Relaxed);
            let err = resume_with_stage_hooks(&journal, Arc::new(tracker()), Some(&hooks))
                .expect_err("fallback staging collision must fail closed");
            let intruder_path = racer.join().unwrap();

            assert_eq!(
                RESTART_FALLBACK_COUNT.load(Ordering::Relaxed) - fallback_before,
                1
            );
            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(!ce.safety_errors.is_empty());
            assert!(
                journal.is_file(),
                "recoverable .jrn retained after fallback staging collision"
            );
            assert_ro_hidden_preserved(&intruder_path, b"FOREIGN-FALLBACK-STAGE-INTRUDER");
            assert_eq!(
                std::fs::read(&s_fb).unwrap(),
                payload_fb,
                "source preserved"
            );
            assert_eq!(
                std::fs::read(&d_fb).unwrap(),
                b"APPROVED-EXISTING-TARGET",
                "approved target preserved"
            );
            clear_attrs(&intruder_path);
            discard(&journal);
        }

        // 5. Synchronized late destination change AFTER queueing/staging and BEFORE final replacement
        //    (`on_before_final_commit`) across Fresh, Restart (carry-on), AND Fallback!
        for mode in ["fresh", "restart_carry_on", "restart_fallback"] {
            let case = root.join(format!("late_target_swap_before_replace_{mode}"));
            let (vol_b, dst_dir) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            let payload: Vec<u8> = if mode == "restart_carry_on" {
                (0..(8 * 1024 * 1024u32))
                    .map(|i| ((i * 23 + 9) % 251) as u8)
                    .collect()
            } else {
                (0..262_144u32)
                    .map(|i| ((i * 13 + 3) % 251) as u8)
                    .collect()
            };
            let src_f = vol_b.join("replace_me.bin");
            let dst_f = dst_dir.join("replace_me.bin");
            std::fs::write(&src_f, &payload).unwrap();
            std::fs::write(&dst_f, b"APPROVED-TARGET-V1").unwrap();

            let enter = Arc::new(Barrier::new(2));
            let leave = Arc::new(Barrier::new(2));
            let dst_for_racer = dst_f.clone();
            let held_v1 = case.join("held_approved_v1.bak");
            let eb_r = enter.clone();
            let lb_r = leave.clone();
            let racer = std::thread::spawn(move || {
                eb_r.wait();
                // Replace `dst_f` with an unapproved read-only + hidden foreign file right before commit!
                std::fs::rename(&dst_for_racer, &held_v1).unwrap();
                std::fs::write(&dst_for_racer, b"LATE-UNAPPROVED-FOREIGN-TARGET").unwrap();
                set_ro_hidden(&dst_for_racer);
                lb_r.wait();
            });

            let eb_c = enter.clone();
            let lb_c = leave.clone();
            let pre_commit_cb = move |_op: Op, _s: &Path, _d: &Path, rep: bool| {
                assert!(rep, "expected replace=true at commit seam ({mode})");
                eb_c.wait();
                lb_c.wait();
            };
            let hooks = StageTestHooks {
                on_before_stage_write: None,
                on_before_final_commit: Some(&pre_commit_cb),
                ..Default::default()
            };

            let carried_before = RESTART_CARRIED_ON_COUNT.load(Ordering::Relaxed);
            let fallback_before = RESTART_FALLBACK_COUNT.load(Ordering::Relaxed);
            let t = Arc::new(answering(Resolve::Replace));

            let (err, retained_jrn) = if mode == "fresh" {
                TEST_RESTARTABLE_MIN.with(|c| c.set(None));
                let is_same_vol = simulated_same_vol(&vol_b);
                let e = transfer_with_stage_hooks(
                    Transfer::Move,
                    std::slice::from_ref(&src_f),
                    &dst_dir,
                    t.clone(),
                    &is_same_vol,
                    Some(&hooks),
                )
                .expect_err("fresh late target replacement must fail closed");
                let jrn = e
                    .downcast_ref::<MoveCleanupError>()
                    .and_then(|ce| ce.journal_path.clone())
                    .expect("retained journal on fresh move safety abort");
                TEST_RESTARTABLE_MIN.with(|c| c.set(Some(64 * 1024)));
                (e, jrn)
            } else {
                let mut p = plan(std::slice::from_ref(&src_f), &dst_dir, false);
                let n_c = p.conflicts.len();
                p.resolve(&vec![Resolve::Replace; n_c]);
                let jr = journal_start(
                    Transfer::Move,
                    false,
                    Verify::Full,
                    std::slice::from_ref(&src_f),
                    &dst_dir,
                    &p,
                )
                .unwrap();
                let tag = jr.path.file_stem().unwrap().to_string_lossy().into_owned();
                let (part_p, part_in) = allocate_owned_part(&dst_f, &tag).unwrap();
                jr.record_partial(0, &part_p, part_in);
                jr.sync();
                let jrn = jr.path.clone();
                drop(jr);

                if mode == "restart_carry_on" {
                    let stopped = spawn_authentic_midstream_crash_partial(
                        &src_f,
                        &part_p,
                        &case.join("carry2.sig"),
                    );
                    assert!(stopped > 0 && stopped < payload.len() as u64);
                } else {
                    std::fs::write(&part_p, vec![0xAAu8; payload.len() + 4096]).unwrap();
                    let pw = long_path(&part_p);
                    unsafe {
                        SetFileAttributesW(PCWSTR(pw.as_ptr()), FILE_ATTRIBUTE_READONLY).unwrap();
                    }
                }
                let e = resume_with_stage_hooks(&jrn, Arc::new(tracker()), Some(&hooks))
                    .expect_err("resumed late target replacement must fail closed");
                (e, jrn)
            };
            racer.join().unwrap();

            if mode == "restart_carry_on" {
                assert_eq!(
                    RESTART_CARRIED_ON_COUNT.load(Ordering::Relaxed) - carried_before,
                    1
                );
            } else if mode == "restart_fallback" {
                assert_eq!(
                    RESTART_FALLBACK_COUNT.load(Ordering::Relaxed) - fallback_before,
                    1
                );
            }

            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(
                !ce.safety_errors.is_empty(),
                "expected safety_errors ({mode}): {ce:?}"
            );
            assert!(ce.recovery_path.as_ref().is_some_and(|p| p.is_file()));
            assert!(
                retained_jrn.is_file(),
                "recoverable .jrn MUST remain on disk ({mode})"
            );
            assert_ro_hidden_preserved(&dst_f, b"LATE-UNAPPROVED-FOREIGN-TARGET");
            assert_eq!(
                std::fs::read(&src_f).unwrap(),
                payload,
                "source MUST survive intact ({mode})"
            );
            assert!(
                t.results.lock().unwrap().is_empty(),
                "no false undo pair ({mode})"
            );
            clear_attrs(&dst_f);
            discard(&retained_jrn);
        }
        TEST_RESTARTABLE_MIN.with(|c| c.set(None));

        // 6. Same-volume `Op::Rename` late destination replacement AND `Transfer::Copy` late replacement
        //    both reject unapproved mutation, preserve `READONLY | HIDDEN`, retain `.jrn`, and surface
        //    actionable typed errors (`MoveCleanupError` / `TransferSafetyError`).
        {
            let case = root.join("rename_and_copy_late_replace_guards");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            // 6a. Same-volume `Op::Rename` (`is_same_vol == true`) with late target replacement
            let s_ren = src_dir.join("same_vol_ren.txt");
            let d_ren = dst_dir.join("same_vol_ren.txt");
            std::fs::write(&s_ren, b"RENAME-SOURCE-ORIGINAL").unwrap();
            std::fs::write(&d_ren, b"RENAME-APPROVED-OLD-DST").unwrap();

            let enter = Arc::new(Barrier::new(2));
            let leave = Arc::new(Barrier::new(2));
            let d_ren_r = d_ren.clone();
            let held_ren = case.join("held_ren_old.bak");
            let eb_r = enter.clone();
            let lb_r = leave.clone();
            let racer = std::thread::spawn(move || {
                eb_r.wait();
                std::fs::rename(&d_ren_r, &held_ren).unwrap();
                std::fs::write(&d_ren_r, b"FOREIGN-SAME-VOL-DST").unwrap();
                set_ro_hidden(&d_ren_r);
                lb_r.wait();
            });

            let eb_c = enter.clone();
            let lb_c = leave.clone();
            let cb_ren = move |op: Op, _s: &Path, _d: &Path, rep: bool| {
                assert_eq!(op, Op::Rename);
                assert!(rep);
                eb_c.wait();
                lb_c.wait();
            };
            let hooks_ren = StageTestHooks {
                on_before_stage_write: None,
                on_before_final_commit: Some(&cb_ren),
                ..Default::default()
            };
            let t_ren = Arc::new(answering(Resolve::Replace));
            let err_ren = transfer_with_stage_hooks(
                Transfer::Move,
                std::slice::from_ref(&s_ren),
                &dst_dir,
                t_ren.clone(),
                |_, _| true,
                Some(&hooks_ren),
            )
            .expect_err("Op::Rename late destination swap must fail closed");
            racer.join().unwrap();

            let ce_ren = err_ren
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(!ce_ren.safety_errors.is_empty());
            let jrn_ren = ce_ren
                .journal_path
                .clone()
                .expect("retained rename journal");
            assert!(jrn_ren.is_file());
            assert_ro_hidden_preserved(&d_ren, b"FOREIGN-SAME-VOL-DST");
            assert_eq!(std::fs::read(&s_ren).unwrap(), b"RENAME-SOURCE-ORIGINAL");
            assert!(t_ren.results.lock().unwrap().is_empty());
            clear_attrs(&d_ren);
            discard(&jrn_ren);

            // 6b. `Transfer::Copy` with late in-place edit on approved target
            let s_cp = src_dir.join("copy_item.txt");
            let d_cp = dst_dir.join("copy_item.txt");
            std::fs::write(&s_cp, b"NEW-COPY-SOURCE").unwrap();
            std::fs::write(&d_cp, b"APPROVED-COPY-TARGET").unwrap();

            let enter2 = Arc::new(Barrier::new(2));
            let leave2 = Arc::new(Barrier::new(2));
            let d_cp_r = d_cp.clone();
            let eb_r2 = enter2.clone();
            let lb_r2 = leave2.clone();
            let racer2 = std::thread::spawn(move || {
                eb_r2.wait();
                std::fs::write(&d_cp_r, b"LATE-IN-PLACE-USER-EDIT-LONGER").unwrap();
                set_ro_hidden(&d_cp_r);
                lb_r2.wait();
            });

            let eb_c2 = enter2.clone();
            let lb_c2 = leave2.clone();
            let cb_cp = move |op: Op, _s: &Path, _d: &Path, rep: bool| {
                assert_eq!(op, Op::Copy);
                assert!(rep);
                eb_c2.wait();
                lb_c2.wait();
            };
            let hooks_cp = StageTestHooks {
                on_before_stage_write: None,
                on_before_final_commit: Some(&cb_cp),
                ..Default::default()
            };
            let t_cp = Arc::new(answering(Resolve::Replace));
            let err_cp = transfer_with_stage_hooks(
                Transfer::Copy,
                std::slice::from_ref(&s_cp),
                &dst_dir,
                t_cp.clone(),
                same_volume,
                Some(&hooks_cp),
            )
            .expect_err(
                "Transfer::Copy late target edit must fail closed with TransferSafetyError",
            );
            racer2.join().unwrap();

            let tse = err_cp
                .downcast_ref::<TransferSafetyError>()
                .expect("typed TransferSafetyError");
            assert!(!tse.safety_errors.is_empty());
            let jrn_cp = tse.journal_path.clone().expect("retained copy journal");
            assert!(jrn_cp.is_file());
            assert_ro_hidden_preserved(&d_cp, b"LATE-IN-PLACE-USER-EDIT-LONGER");
            assert_eq!(std::fs::read(&s_cp).unwrap(), b"NEW-COPY-SOURCE");
            assert!(t_cp.results.lock().unwrap().is_empty());
            clear_attrs(&d_cp);
            discard(&jrn_cp);

            // 6c. Same-volume `Op::Rename` with late SOURCE swap after queueing and before commit
            let s_ren_src = src_dir.join("same_vol_src_swap.txt");
            let d_ren_src = dst_dir.join("same_vol_src_swap.txt");
            std::fs::write(&s_ren_src, b"APPROVED-RENAME-SRC").unwrap();

            let enter3 = Arc::new(Barrier::new(2));
            let leave3 = Arc::new(Barrier::new(2));
            let s_ren_r = s_ren_src.clone();
            let held_src = case.join("held_orig_ren_src.bak");
            let eb_r3 = enter3.clone();
            let lb_r3 = leave3.clone();
            let racer3 = std::thread::spawn(move || {
                eb_r3.wait();
                std::fs::rename(&s_ren_r, &held_src).unwrap();
                std::fs::write(&s_ren_r, b"FOREIGN-SWAPPED-RENAME-SRC").unwrap();
                set_ro_hidden(&s_ren_r);
                lb_r3.wait();
            });

            let eb_c3 = enter3.clone();
            let lb_c3 = leave3.clone();
            let cb_ren_src = move |op: Op, _s: &Path, _d: &Path, rep: bool| {
                assert_eq!(op, Op::Rename);
                assert!(!rep);
                eb_c3.wait();
                lb_c3.wait();
            };
            let hooks_ren_src = StageTestHooks {
                on_before_stage_write: None,
                on_before_final_commit: Some(&cb_ren_src),
                ..Default::default()
            };
            let t_ren_src = Arc::new(tracker());
            let err_ren_src = transfer_with_stage_hooks(
                Transfer::Move,
                std::slice::from_ref(&s_ren_src),
                &dst_dir,
                t_ren_src.clone(),
                |_, _| true,
                Some(&hooks_ren_src),
            )
            .expect_err("Op::Rename late source swap must fail closed");
            racer3.join().unwrap();

            let ce_ren_src = err_ren_src
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(!ce_ren_src.safety_errors.is_empty());
            let jrn_ren_src = ce_ren_src
                .journal_path
                .clone()
                .expect("retained journal on source swap");
            assert!(jrn_ren_src.is_file());
            assert_ro_hidden_preserved(&s_ren_src, b"FOREIGN-SWAPPED-RENAME-SRC");
            assert!(
                !d_ren_src.exists(),
                "unverified swapped source must not move to destination"
            );
            assert!(t_ren_src.results.lock().unwrap().is_empty());
            clear_attrs(&s_ren_src);
            discard(&jrn_ren_src);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Astra B03-03: Propagates an operation-scoped `#[cfg(test)]` commit callback directly to
    /// spawned file-cleanup worker threads (with 1 worker AND 4 concurrent workers) without any
    /// global or TLS cross-test leakage, proving source/destination write denial and destination
    /// `DELETE` denial inside the commit interval on the intended clean sibling items while
    /// retaining a restored-mtime edited source, using a bounded `Condvar` rendezvous (`wait_timeout`
    /// + early-abort wakeup) so unexpected worker failures fail deterministically and never hang.
    #[test]
    fn b03_03_worker_scoped_commit_hook_verifies_single_and_multi_worker_commit_locks() {
        use crate::fastdelete::{CleanupTestHooks, FileCleanupOutcome};
        use std::io::{Seek, SeekFrom, Write};
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use std::sync::Condvar;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
            SetFileInformationByHandle,
        };

        struct RendezvousState {
            arrived: usize,
            aborted: Option<String>,
        }

        struct BoundedRendezvous {
            expected: usize,
            timeout: Duration,
            state: Mutex<RendezvousState>,
            cv: Condvar,
        }

        impl BoundedRendezvous {
            fn new(expected: usize, timeout: Duration) -> Self {
                Self {
                    expected,
                    timeout,
                    state: Mutex::new(RendezvousState {
                        arrived: 0,
                        aborted: None,
                    }),
                    cv: Condvar::new(),
                }
            }

            fn abort(&self, reason: impl Into<String>) {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.aborted.is_none() {
                    st.aborted = Some(reason.into());
                }
                self.cv.notify_all();
            }

            fn arrive_and_wait(&self) -> Result<(), String> {
                let deadline = Instant::now() + self.timeout;
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref reason) = st.aborted {
                    return Err(reason.clone());
                }
                st.arrived += 1;
                if st.arrived >= self.expected {
                    self.cv.notify_all();
                    return Ok(());
                }
                loop {
                    if let Some(ref reason) = st.aborted {
                        return Err(reason.clone());
                    }
                    if st.arrived >= self.expected {
                        return Ok(());
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        let msg = format!(
                            "bounded {}-worker commit rendezvous timed out after {:?} (only {}/{} workers arrived)",
                            self.expected, self.timeout, st.arrived, self.expected
                        );
                        st.aborted = Some(msg.clone());
                        self.cv.notify_all();
                        return Err(msg);
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    let (guard, wait_res) = self
                        .cv
                        .wait_timeout(st, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    st = guard;
                    if wait_res.timed_out() && st.arrived < self.expected && st.aborted.is_none() {
                        let msg = format!(
                            "bounded {}-worker commit rendezvous timed out after {:?} (only {}/{} workers arrived)",
                            self.expected, self.timeout, st.arrived, self.expected
                        );
                        st.aborted = Some(msg.clone());
                        self.cv.notify_all();
                        return Err(msg);
                    }
                }
            }
        }

        // Self-check that missing or early-aborting workers terminate in bounded time without hanging:
        {
            let short_rv = Arc::new(BoundedRendezvous::new(4, Duration::from_millis(40)));
            let mut results = Vec::new();
            std::thread::scope(|s| {
                let mut handles = Vec::new();
                for _ in 0..3 {
                    let rv = short_rv.clone();
                    handles.push(s.spawn(move || rv.arrive_and_wait()));
                }
                for h in handles {
                    results.push(h.join().expect("short rendezvous worker join"));
                }
            });
            assert!(
                results.iter().all(|r| r
                    .as_ref()
                    .is_err_and(|m| m.contains("only 3/4 workers arrived"))),
                "missing 4th worker MUST fail with bounded timeout instead of hanging: {results:?}"
            );

            let abort_rv = Arc::new(BoundedRendezvous::new(4, Duration::from_secs(5)));
            std::thread::scope(|s| {
                let rv_waiter = abort_rv.clone();
                let waiter = s.spawn(move || rv_waiter.arrive_and_wait());
                let rv_aborter = abort_rv.clone();
                s.spawn(move || {
                    std::thread::sleep(Duration::from_millis(10));
                    rv_aborter.abort("simulated early worker failure");
                });
                let err = waiter
                    .join()
                    .expect("early-abort waiter join")
                    .expect_err("early abort must wake waiting workers immediately");
                assert!(err.contains("simulated early worker failure"), "{err}");
            });
        }

        fn overwrite_in_place_restoring_mtime(p: &Path, new_bytes: &[u8]) {
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(p)
                .unwrap();
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info).unwrap() };
            let orig_write = ((info.ftLastWriteTime.dwHighDateTime as i64) << 32)
                | (info.ftLastWriteTime.dwLowDateTime as i64);
            f.seek(SeekFrom::Start(0)).unwrap();
            f.write_all(new_bytes).unwrap();
            f.flush().unwrap();
            let restore = FILE_BASIC_INFO {
                CreationTime: 0,
                LastAccessTime: 0,
                LastWriteTime: orig_write,
                ChangeTime: 0,
                FileAttributes: info.dwFileAttributes,
            };
            unsafe {
                SetFileInformationByHandle(
                    HANDLE(f.as_raw_handle()),
                    FileBasicInfo,
                    (&restore as *const FILE_BASIC_INFO).cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
                .unwrap();
            }
        }

        let root = base("b03-03-worker-commit-guard-hook");
        let jrn_dir = root.join("journals");
        std::fs::create_dir_all(&jrn_dir).unwrap();
        set_journal_dir(jrn_dir);
        let caller_tid = std::thread::current().id();

        for worker_count in [1usize, 4usize] {
            let case = root.join(format!("workers_{worker_count}"));
            let (vol_b, dst) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst).unwrap();

            let src_edited = vol_b.join("edited_src.bin");
            std::fs::write(&src_edited, b"OLDER-BYTES-AT-COPY-TIME-0000001").unwrap();

            let mut clean_sources: Vec<(PathBuf, PathBuf, Vec<u8>)> = Vec::new();
            for idx in 0..4usize {
                let s = vol_b.join(format!("clean_sibling_{idx}.bin"));
                let d = dst.join(format!("clean_sibling_{idx}.bin"));
                let bytes =
                    format!("CLEAN-SIBLING-PAYLOAD-{worker_count}-{idx:04}-OK!").into_bytes();
                std::fs::write(&s, &bytes).unwrap();
                clean_sources.push((s, d, bytes));
            }

            let mut all_sources = vec![src_edited.clone()];
            all_sources.extend(clean_sources.iter().map(|(s, _, _)| s.clone()));

            let src_hook = src_edited.clone();
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    overwrite_in_place_restoring_mtime(
                        &src_hook,
                        b"NEWER-BYTES-WITH-RESTORED-MTIME!",
                    );
                }));
            });

            let invocations = Arc::new(AtomicUsize::new(0));
            let worker_tids: Arc<Mutex<HashSet<std::thread::ThreadId>>> =
                Arc::new(Mutex::new(HashSet::new()));
            let visited_clean: Arc<Mutex<Vec<(PathBuf, PathBuf)>>> =
                Arc::new(Mutex::new(Vec::new()));
            let hook_failures: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            // With 4 workers and 4 clean siblings, synchronize all 4 clean commits simultaneously
            // via a bounded rendezvous (`wait_timeout` + early abort) so all 4 distinct worker
            // threads are proven active inside the locked commit interval without unbounded hangs!
            let multi_rendezvous = (worker_count == 4)
                .then(|| Arc::new(BoundedRendezvous::new(4, Duration::from_secs(10))));

            let inv_cb = invocations.clone();
            let tids_cb = worker_tids.clone();
            let vis_cb = visited_clean.clone();
            let fails_cb = hook_failures.clone();
            let rv_cb = multi_rendezvous.clone();
            let edited_for_assert = src_edited.clone();
            let hook_fn = move |s_path: &Path, d_path: &Path| {
                let record_failure = |msg: String| {
                    if let Some(ref rv) = rv_cb {
                        rv.abort(msg.clone());
                    }
                    fails_cb.lock().unwrap_or_else(|e| e.into_inner()).push(msg);
                };

                let cur_tid = std::thread::current().id();
                if cur_tid == caller_tid {
                    record_failure(format!(
                        "commit callback executed on caller thread instead of spawned worker (workers={worker_count})"
                    ));
                    return;
                }
                if s_path == edited_for_assert {
                    record_failure(
                        "restored-mtime edited source reached delete commit interval instead of failing locked byte compare"
                            .into(),
                    );
                    return;
                }
                if let Some(ref rv) = rv_cb {
                    if let Err(timeout_or_abort) = rv.arrive_and_wait() {
                        fails_cb
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(timeout_or_abort);
                        return;
                    }
                }
                if std::fs::OpenOptions::new().write(true).open(s_path).is_ok() {
                    record_failure(format!(
                        "source write unexpectedly succeeded in commit interval ({})",
                        s_path.display()
                    ));
                    return;
                }
                if std::fs::OpenOptions::new().write(true).open(d_path).is_ok() {
                    record_failure(format!(
                        "destination write unexpectedly succeeded in commit interval ({})",
                        d_path.display()
                    ));
                    return;
                }
                if std::fs::OpenOptions::new()
                    .access_mode(0x0001_0000)
                    .share_mode(7)
                    .open(d_path)
                    .is_ok()
                {
                    record_failure(format!(
                        "destination DELETE open unexpectedly succeeded in commit interval ({})",
                        d_path.display()
                    ));
                    return;
                }
                tids_cb
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(cur_tid);
                vis_cb
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((s_path.to_path_buf(), d_path.to_path_buf()));
                inv_cb.fetch_add(1, Ordering::SeqCst);
            };

            let cleanup_hooks = CleanupTestHooks {
                worker_threads: Some(worker_count),
                on_before_source_disposition_freeze: None,
                on_file_commit_before_delete: Some(&hook_fn),
                on_dir_commit_before_delete: None,
            };

            let t = Arc::new(tracker());
            let is_same_vol = simulated_same_vol(&vol_b);
            let err = transfer_with_cleanup_hooks(
                Transfer::Move,
                &all_sources,
                &dst,
                t.clone(),
                &is_same_vol,
                cleanup_hooks,
            )
            .expect_err("restored-mtime edited source must abort deletion of edited file");

            let recorded_failures = hook_failures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            assert!(
                recorded_failures.is_empty(),
                "bounded commit hook rendezvous/assertions failed (workers={worker_count}): {recorded_failures:?}"
            );

            assert_eq!(
                invocations.load(Ordering::SeqCst),
                clean_sources.len(),
                "mandatory commit callback invocation count on all clean siblings (workers={worker_count})"
            );
            let observed_threads = worker_tids.lock().unwrap().len();
            if worker_count == 1 {
                assert_eq!(
                    observed_threads, 1,
                    "1-worker pass executed on exactly 1 spawned worker"
                );
            } else {
                assert_eq!(
                    observed_threads, 4,
                    "4-worker pass executed concurrently across 4 spawned workers"
                );
            }

            let ce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(
                ce.report.files.iter().any(|(s, _, o)| {
                    s == &src_edited
                        && matches!(o, FileCleanupOutcome::SkippedChangedIdentity { .. })
                }),
                "edited source reported SkippedChangedIdentity: {:?}",
                ce.report.files
            );
            assert!(
                ce.recovery_path.as_ref().is_some_and(|p| p.is_file()),
                "recovery JSON written"
            );
            if let Some(ref jrn) = ce.journal_path {
                assert!(jrn.is_file(), "recoverable journal retained");
                discard(jrn);
            }

            assert_eq!(
                std::fs::read(&src_edited).unwrap(),
                b"NEWER-BYTES-WITH-RESTORED-MTIME!"
            );
            assert_eq!(
                std::fs::read(dst.join("edited_src.bin")).unwrap(),
                b"OLDER-BYTES-AT-COPY-TIME-0000001"
            );

            let mut expected_undo: Vec<(PathBuf, PathBuf)> = Vec::new();
            for (s, d, bytes) in &clean_sources {
                assert!(!s.exists(), "clean sibling removed ({})", s.display());
                assert_eq!(
                    &std::fs::read(d).unwrap(),
                    bytes,
                    "exact clean sibling bytes at dst"
                );
                expected_undo.push((s.clone(), d.clone()));
            }
            let mut actual_undo = t.results.lock().unwrap().clone();
            actual_undo.sort();
            expected_undo.sort();
            assert_eq!(
                actual_undo, expected_undo,
                "partial undo records ONLY the 4 completed clean items"
            );

            // Verify zero cross-operation callback leakage on a subsequent plain transfer
            let plain_src = vol_b.join("after_no_leak.bin");
            std::fs::write(&plain_src, b"NO-HOOK-LEAK").unwrap();
            let t_after = Arc::new(tracker());
            assert!(
                transfer_with_volume_check(
                    Transfer::Move,
                    std::slice::from_ref(&plain_src),
                    &dst,
                    t_after,
                    &is_same_vol,
                )
                .unwrap()
            );
            assert_eq!(
                invocations.load(Ordering::SeqCst),
                clean_sources.len(),
                "operation-scoped callback must never leak to subsequent operations"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Astra B04-01 (P0): Restores all supported NTFS named `$DATA` alternate data streams across
    /// handle-bound and restartable copies, verifies every expected named stream byte-for-byte in
    /// both `verify_full_pair` and `fastdelete::remove_verified_file_handle` before destructive
    /// cross-volume `Move` source deletion, keeps WSL `:Zone.Identifier` policy explicit, and
    /// retains the source untouched with an explicit typed recovery error when destination named-stream
    /// preservation cannot be guaranteed.
    #[test]
    fn b04_01_named_streams_preserved_and_verified_or_source_retained_on_unsupported_dst() {
        use crate::fastdelete::{
            FileCleanupOutcome, build_stream_data_path, inspect_file_streams_of_handle,
        };

        fn write_ads(file_path: &Path, stream_name: &str, data: &[u8]) {
            let ads_path = build_stream_data_path(file_path, stream_name);
            std::fs::write(&ads_path, data).unwrap();
        }

        fn read_ads(file_path: &Path, stream_name: &str) -> Vec<u8> {
            let ads_path = build_stream_data_path(file_path, stream_name);
            std::fs::read(&ads_path).unwrap()
        }

        let root = base("b04-01-ntfs-named-streams");
        let jrn_dir = root.join("journals");
        std::fs::create_dir_all(&jrn_dir).unwrap();
        set_journal_dir(jrn_dir);

        let main_bytes = b"SYNTHETIC-NTFS-MAIN-BODY-B04-01-PAYLOAD".to_vec();
        let zone_bytes =
            b"[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.invalid/\r\n".to_vec();
        let notes_bytes = "Synthetic UTF-8 & Arabic stream: ملاحظات اختبارية"
            .as_bytes()
            .to_vec();
        let binary_bytes: Vec<u8> = (0..4096u32)
            .flat_map(|i| i.wrapping_mul(0x9E37_79B9).to_le_bytes())
            .collect();
        let empty_bytes: Vec<u8> = Vec::new();

        let seed_multi_stream_file = |target: &Path| {
            std::fs::write(target, &main_bytes).unwrap();
            write_ads(target, "Zone.Identifier", &zone_bytes);
            write_ads(target, "AuthorNotes", &notes_bytes);
            write_ads(target, "BinaryDigest", &binary_bytes);
            write_ads(target, "EmptyMarker", &empty_bytes);
        };

        let assert_all_streams_intact = |target: &Path, ctx: &str| {
            assert_eq!(
                std::fs::read(target).unwrap(),
                main_bytes,
                "{ctx}: main ::$DATA bytes"
            );
            let f = std::fs::File::open(target).unwrap();
            let inv = inspect_file_streams_of_handle(&f).unwrap();
            assert!(
                inv.fs_supports_streams,
                "{ctx}: NTFS supports FileStreamInfo"
            );
            assert!(
                inv.unsupported_raw.is_empty(),
                "{ctx}: zero unsupported raw streams"
            );
            let names: Vec<(&str, u64)> = inv
                .named_data
                .iter()
                .map(|s| (s.name.as_str(), s.size))
                .collect();
            assert_eq!(
                names,
                vec![
                    ("AuthorNotes", notes_bytes.len() as u64),
                    ("BinaryDigest", binary_bytes.len() as u64),
                    ("EmptyMarker", 0u64),
                    ("Zone.Identifier", zone_bytes.len() as u64),
                ],
                "{ctx}: exact sorted named $DATA stream inventory"
            );
            assert_eq!(
                read_ads(target, "Zone.Identifier"),
                zone_bytes,
                "{ctx}: Zone.Identifier bytes"
            );
            assert_eq!(
                read_ads(target, "AuthorNotes"),
                notes_bytes,
                "{ctx}: AuthorNotes bytes"
            );
            assert_eq!(
                read_ads(target, "BinaryDigest"),
                binary_bytes,
                "{ctx}: BinaryDigest bytes"
            );
            assert_eq!(
                read_ads(target, "EmptyMarker"),
                empty_bytes,
                "{ctx}: EmptyMarker 0-byte stream"
            );
        };

        // 1. Explicit WSL policy decision matrix (`explicit_wsl_zone_policy`):
        assert_eq!(
            explicit_wsl_zone_policy(Path::new(r"C:\ntfs\doc.bin"), false, false),
            WslZoneAction::NotWsl
        );
        assert_eq!(
            explicit_wsl_zone_policy(Path::new(r"C:\ntfs\doc.bin"), true, true),
            WslZoneAction::NotWsl
        );
        assert_eq!(
            explicit_wsl_zone_policy(
                Path::new(r"\\wsl.localhost\Ubuntu\home\u\doc.bin"),
                false,
                true
            ),
            WslZoneAction::OmitZoneIdentifier
        );
        assert_eq!(
            explicit_wsl_zone_policy(
                Path::new(r"\\wsl.localhost\Ubuntu\home\u\doc.bin"),
                true,
                true
            ),
            WslZoneAction::OmitZoneIdentifier
        );
        assert_eq!(
            explicit_wsl_zone_policy(
                Path::new(r"\\wsl.localhost\Ubuntu\home\u\doc.bin"),
                false,
                false
            ),
            WslZoneAction::WriteCopySidecarAfterPublish
        );
        assert_eq!(
            explicit_wsl_zone_policy(
                Path::new(r"\\wsl.localhost\Ubuntu\home\u\doc.bin"),
                true,
                false
            ),
            WslZoneAction::RejectDestructiveMoveWithoutDropPolicy
        );

        // 2. NTFS -> NTFS `Transfer::Copy` and simulated cross-volume `Transfer::Move` + `undo_move`
        //    preserve and verify all 4 named streams byte-for-byte:
        {
            let case = root.join("ntfs_preserve_copy_and_move");
            let (vol_b, copy_dst_dir, move_dst_dir) = (
                case.join("vol_b"),
                case.join("copy_dst"),
                case.join("move_dst"),
            );
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&copy_dst_dir).unwrap();
            std::fs::create_dir_all(&move_dst_dir).unwrap();

            let src_file = vol_b.join("multi_stream.dat");
            seed_multi_stream_file(&src_file);
            assert_all_streams_intact(&src_file, "initial seeded NTFS source");

            let t_copy = Arc::new(tracker());
            t_copy.set_verify(Verify::Full);
            assert!(
                transfer(
                    Transfer::Copy,
                    std::slice::from_ref(&src_file),
                    &copy_dst_dir,
                    t_copy,
                )
                .unwrap()
            );
            assert_all_streams_intact(
                &copy_dst_dir.join("multi_stream.dat"),
                "NTFS Copy destination",
            );
            assert_all_streams_intact(&src_file, "NTFS Copy source untouched");

            let is_same_vol = simulated_same_vol(&vol_b);
            let t_move = Arc::new(tracker());
            assert!(
                transfer_with_volume_check(
                    Transfer::Move,
                    std::slice::from_ref(&src_file),
                    &move_dst_dir,
                    t_move.clone(),
                    &is_same_vol,
                )
                .unwrap()
            );
            assert!(
                !src_file.exists(),
                "source deleted ONLY after all named streams verified"
            );
            let moved_dst = move_dst_dir.join("multi_stream.dat");
            assert_all_streams_intact(&moved_dst, "cross-volume Move destination");

            let undo_pairs = t_move.results.lock().unwrap().clone();
            assert_eq!(undo_pairs, vec![(src_file.clone(), moved_dst.clone())]);
            let t_undo = Arc::new(tracker());
            assert!(undo_move_with_volume_check(&undo_pairs, t_undo, &is_same_vol).unwrap());
            assert!(!moved_dst.exists());
            assert_all_streams_intact(&src_file, "restored source after cross-volume undo_move");
        }

        // 3. Unsupported destination on BOTH non-restartable handle path AND restartable `CopyFile2`
        //    path (`Transfer::Move` and `Transfer::Copy`): never routes to shell, retains source +
        //    all named streams untouched, omits item from undo pairs, and surfaces explicit typed error:
        for force_restartable in [false, true] {
            let case = root.join(if force_restartable {
                "unsupported_dst_restartable"
            } else {
                "unsupported_dst_handle"
            });
            let (vol_b, move_dst_dir, copy_dst_dir) = (
                case.join("vol_b"),
                case.join("move_dst"),
                case.join("copy_dst"),
            );
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&move_dst_dir).unwrap();
            std::fs::create_dir_all(&copy_dst_dir).unwrap();

            let src_file = vol_b.join("precious_streams.dat");
            seed_multi_stream_file(&src_file);

            if force_restartable {
                TEST_RESTARTABLE_MIN.with(|c| c.set(Some(0)));
            } else {
                TEST_RESTARTABLE_MIN.with(|c| c.set(None));
            }

            let reject_ads = |_: &Path| true;
            let hooks = StageTestHooks {
                simulate_unsupported_streams_on_dst: Some(&reject_ads),
                ..Default::default()
            };
            let is_same_vol = simulated_same_vol(&vol_b);

            let t_move = Arc::new(tracker());
            let move_err = transfer_with_stage_hooks(
                Transfer::Move,
                std::slice::from_ref(&src_file),
                &move_dst_dir,
                t_move.clone(),
                &is_same_vol,
                Some(&hooks),
            )
            .expect_err("Move to unsupported destination MUST fail closed and retain source");

            let mce = move_err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError on Move stream-preservation failure");
            assert_eq!(
                mce.stream_errors.len(),
                1,
                "recorded typed StreamPreservationIssue"
            );
            assert_eq!(mce.stream_errors[0].src, src_file);
            assert!(
                mce.recovery_path.as_ref().is_some_and(|p| {
                    std::fs::read_to_string(p)
                        .map(|s| s.contains("stream_errors") && s.contains("AuthorNotes"))
                        .unwrap_or(false)
                }),
                "recovery JSON manifest written with stream_errors"
            );
            if let Some(ref jrn) = mce.journal_path {
                assert!(
                    jrn.is_file(),
                    "journal retained on Move stream-preservation failure"
                );
                discard(jrn);
            }
            assert!(
                t_move.results.lock().unwrap().is_empty(),
                "retained source must NOT enter undo pairs"
            );
            assert!(
                !move_dst_dir.join("precious_streams.dat").exists(),
                "uncommitted copy cleaned up"
            );
            assert_all_streams_intact(
                &src_file,
                "retained Move source after unsupported destination",
            );

            let t_copy = Arc::new(tracker());
            let copy_err = transfer_with_stage_hooks(
                Transfer::Copy,
                std::slice::from_ref(&src_file),
                &copy_dst_dir,
                t_copy,
                &is_same_vol,
                Some(&hooks),
            )
            .expect_err("Copy of named-stream file to unsupported destination MUST surface StreamPreservationError");
            let spe = copy_err
                .downcast_ref::<StreamPreservationError>()
                .expect("typed StreamPreservationError on Copy");
            assert_eq!(spe.stream_errors.len(), 1);
            if let Some(ref jrn) = spe.journal_path {
                assert!(jrn.is_file());
                discard(jrn);
            }
            assert_all_streams_intact(
                &src_file,
                "Copy source untouched after StreamPreservationError",
            );

            TEST_RESTARTABLE_MIN.with(|c| c.set(None));
        }

        // 4. Post-verify named-stream removal/corruption caught inside `fastdelete::remove_verified_file_handle`
        //    locked commit interval before `FileDispositionInfo`:
        {
            let case = root.join("post_verify_ads_loss_caught_at_commit");
            let (vol_b, dst_dir) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            let src_file = vol_b.join("commit_guarded.dat");
            let dst_file = dst_dir.join("commit_guarded.dat");
            seed_multi_stream_file(&src_file);

            let dst_for_hook = dst_file.clone();
            POST_VERIFY_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    // Delete ONLY `:AuthorNotes:$DATA` on destination after `verify_full_pair`,
                    // leaving default `::$DATA` bytes and timestamps identical!
                    let ads = build_stream_data_path(&dst_for_hook, "AuthorNotes");
                    std::fs::remove_file(&ads).unwrap();
                }));
            });

            let is_same_vol = simulated_same_vol(&vol_b);
            let t_move = Arc::new(tracker());
            let err = transfer_with_volume_check(
                Transfer::Move,
                std::slice::from_ref(&src_file),
                &dst_dir,
                t_move.clone(),
                &is_same_vol,
            )
            .expect_err(
                "post-verify ADS loss on destination MUST prevent source deletion at locked commit",
            );

            let mce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(
                mce.report.files.iter().any(|(s, _, o)| {
                    s == &src_file
                        && matches!(
                            o,
                            FileCleanupOutcome::SkippedChangedIdentity { reason }
                                if reason.contains("named-stream verification failed")
                        )
                }),
                "fastdelete locked commit rejected missing ADS: {:?}",
                mce.report.files
            );
            if let Some(ref jrn) = mce.journal_path {
                discard(jrn);
            }
            assert!(t_move.results.lock().unwrap().is_empty());
            assert_all_streams_intact(
                &src_file,
                "source + all 4 ADS retained after post-verify ADS loss",
            );
        }

        // 5. Active per-stream + stream-inventory protection across the actual product commit window
        //    (bounded helper thread verifying concurrent stream writes, stream deletes, and new-stream
        //    creation are denied while `on_file_commit_before_delete` holds all per-stream guards and
        //    `DeleteFile = true` freeze):
        {
            use crate::fastdelete::CleanupTestHooks;
            use std::os::windows::fs::OpenOptionsExt;

            let case = root.join("active_stream_protection_across_commit");
            let (vol_b, dst_dir) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            let src_file = vol_b.join("pinned_streams.dat");
            let dst_file = dst_dir.join("pinned_streams.dat");
            seed_multi_stream_file(&src_file);

            let hook_ran = AtomicBool::new(false);
            let probe_errors: Mutex<Vec<String>> = Mutex::new(Vec::new());
            let commit_probe = |s_path: &Path, d_path: &Path| {
                // Spawn a separate thread (bounded join via scoped thread + deadline check) so OS
                // handle/sharing denials are tested from an independent thread context!
                let s_owned = s_path.to_path_buf();
                let d_owned = d_path.to_path_buf();
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let mut errs: Vec<String> = Vec::new();
                    let s_notes = build_stream_data_path(&s_owned, "AuthorNotes");
                    let d_notes = build_stream_data_path(&d_owned, "AuthorNotes");
                    let s_new = build_stream_data_path(&s_owned, "LateInjectedInCommit");

                    if std::fs::OpenOptions::new()
                        .write(true)
                        .open(&s_notes)
                        .is_ok()
                    {
                        errs.push("source AuthorNotes write unexpectedly succeeded".into());
                    }
                    if std::fs::OpenOptions::new()
                        .access_mode(0x0001_0000)
                        .share_mode(7)
                        .open(&s_notes)
                        .is_ok()
                    {
                        errs.push("source AuthorNotes DELETE open unexpectedly succeeded".into());
                    }
                    if std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&s_new)
                        .is_ok()
                    {
                        errs.push(
                            "creating new ADS on frozen source unexpectedly succeeded".into(),
                        );
                    }
                    if std::fs::OpenOptions::new()
                        .write(true)
                        .open(&d_notes)
                        .is_ok()
                    {
                        errs.push("destination AuthorNotes write unexpectedly succeeded".into());
                    }
                    if std::fs::OpenOptions::new()
                        .access_mode(0x0001_0000)
                        .share_mode(7)
                        .open(&d_notes)
                        .is_ok()
                    {
                        errs.push(
                            "destination AuthorNotes DELETE open unexpectedly succeeded".into(),
                        );
                    }
                    let _ = tx.send(errs);
                });
                match rx.recv_timeout(Duration::from_secs(10)) {
                    Ok(errs) => {
                        if !errs.is_empty() {
                            probe_errors.lock().unwrap().extend(errs);
                        }
                    }
                    Err(e) => {
                        probe_errors
                            .lock()
                            .unwrap()
                            .push(format!("bounded commit stream-probe thread timed out: {e}"));
                    }
                }
                hook_ran.store(true, Ordering::SeqCst);
            };

            let hooks = CleanupTestHooks {
                worker_threads: Some(1),
                on_before_source_disposition_freeze: None,
                on_file_commit_before_delete: Some(&commit_probe),
                on_dir_commit_before_delete: None,
            };
            let is_same_vol = simulated_same_vol(&vol_b);
            let t_move = Arc::new(tracker());
            assert!(
                transfer_with_cleanup_hooks(
                    Transfer::Move,
                    std::slice::from_ref(&src_file),
                    &dst_dir,
                    t_move,
                    &is_same_vol,
                    hooks,
                )
                .unwrap()
            );
            assert!(
                hook_ran.load(Ordering::SeqCst),
                "commit probe callback executed"
            );
            let errs = probe_errors.into_inner().unwrap();
            assert!(
                errs.is_empty(),
                "all concurrent stream mutations/additions denied: {errs:?}"
            );
            assert!(
                !src_file.exists(),
                "clean source disposed after stream protections held"
            );
            assert_all_streams_intact(&dst_file, "destination + all 4 ADS survived commit intact");
        }

        // 6. Stream-inventory drift right before disposition freeze triggers `DeleteFile = false`
        //    rollback, retaining the source file AND its newly added stream untouched:
        {
            use crate::fastdelete::CleanupTestHooks;

            let case = root.join("pre_freeze_stream_inventory_drift_rollback");
            let (vol_b, dst_dir) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            let src_file = vol_b.join("drift_source.dat");
            seed_multi_stream_file(&src_file);

            let drift_injected = AtomicBool::new(false);
            let inject_new_stream = |s_path: &Path, _d_path: &Path| {
                let late_ads = build_stream_data_path(s_path, "LatePreFreezeStream");
                if std::fs::write(&late_ads, b"LATE-STREAM-MUST-SURVIVE-ROLLBACK").is_ok() {
                    drift_injected.store(true, Ordering::SeqCst);
                }
            };

            let hooks = CleanupTestHooks {
                worker_threads: Some(1),
                on_before_source_disposition_freeze: Some(&inject_new_stream),
                on_file_commit_before_delete: None,
                on_dir_commit_before_delete: None,
            };
            let is_same_vol = simulated_same_vol(&vol_b);
            let t_move = Arc::new(tracker());
            let res = transfer_with_cleanup_hooks(
                Transfer::Move,
                std::slice::from_ref(&src_file),
                &dst_dir,
                t_move.clone(),
                &is_same_vol,
                hooks,
            );
            if drift_injected.load(Ordering::SeqCst) {
                let err = res.expect_err(
                    "pre-freeze stream inventory addition on source MUST roll back disposition and fail closed",
                );
                let mce = err
                    .downcast_ref::<MoveCleanupError>()
                    .expect("typed MoveCleanupError");
                assert!(
                    mce.report.files.iter().any(|(s, _, o)| {
                        s == &src_file
                            && matches!(
                                o,
                                FileCleanupOutcome::SkippedChangedIdentity { reason }
                                    if reason.contains("stream inventory")
                            )
                    }),
                    "expected stream inventory rollback outcome, got: {:?}",
                    mce.report.files
                );
                if let Some(ref jrn) = mce.journal_path {
                    discard(jrn);
                }
                assert!(t_move.results.lock().unwrap().is_empty());
                assert!(
                    src_file.exists(),
                    "DeleteFile=false rollback MUST preserve source file"
                );
                assert_eq!(
                    read_ads(&src_file, "LatePreFreezeStream"),
                    b"LATE-STREAM-MUST-SURVIVE-ROLLBACK"
                );
                assert_eq!(read_ads(&src_file, "AuthorNotes"), notes_bytes);
            } else {
                // If the filesystem already denied creating `LatePreFreezeStream` while `file` +
                // `src_streams` were open, then kernel stream-inventory protection prevented the
                // drift upfront!
                assert!(res.unwrap());
                assert_all_streams_intact(
                    &dst_dir.join("drift_source.dat"),
                    "protected destination",
                );
            }
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `B04-02` (`P1`) regression suite:
    /// 1. Durable `"RA"` replacement move-aside recovery state is `FlushFileBuffers`-synced strictly
    ///    BEFORE clearing `READONLY` or moving an approved target aside; abrupt interruption after
    ///    move-aside leaves `"RA"` in `.jrn` so `resume()` restores and completes the replacement cleanly.
    /// 2. If an unrelated read-only occupant appears at `dst` before `resume()`, `resume()` leaves
    ///    the unrelated occupant and its attributes untouched, restores `READONLY` on the approved
    ///    old target at `aside_path`, retains `.jrn`, and reports `ResumeIssue::StrandedReplacementTarget`
    ///    naming the exact `aside_path`; removing the unrelated occupant allows `resume()` retry to succeed.
    /// 3. Attribute-restore (`FileBasicInfo`) and final move-aside disposition (`FileDispositionInfo`)
    ///    errors are checked and explicitly surfaced without losing the newly published `dst`, Move
    ///    `src`, or retained `aside_path`.
    /// 4. Resumed partial relocation syncs `"TR"` BEFORE `rename_handle_no_replace` and checks post-rename
    ///    `"T"` (rolling back to `old_part_path` and reporting the retained partial path on `"T"` error),
    ///    allowing clean `resume()` retry (`RESTART_CARRIED_ON_COUNT` +1).
    /// 5. Journal initialization (`"START"`), move-aside (`"RA"`), completion (`"F"`), and `"SYNC"`
    ///    errors are propagated (`JournalPersistenceError` / `MoveCleanupError.journal_errors`) without
    ///    mutating targets or deleting Move sources.
    #[test]
    fn b04_02_durable_replace_move_aside_and_partial_relocation_recovery_and_journal_failures() {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, SetFileAttributesW,
        };
        use windows::core::PCWSTR;

        fn set_readonly(p: &Path) {
            let w = long_path(p);
            unsafe {
                SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_ATTRIBUTE_READONLY)
                    .expect("set FILE_ATTRIBUTE_READONLY");
            }
        }

        fn clear_readonly(p: &Path) {
            if p.exists() {
                let w = long_path(p);
                let _ = unsafe { SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_ATTRIBUTE_NORMAL) };
            }
        }

        fn has_readonly(p: &Path) -> bool {
            (std::fs::symlink_metadata(p)
                .expect("metadata")
                .file_attributes()
                & FILE_ATTRIBUTE_READONLY.0)
                != 0
        }

        fn simulated_same_vol(vol_b_root: &Path) -> impl Fn(&Path, &Path) -> bool + '_ {
            move |a: &Path, b: &Path| {
                let a_in_b = a.starts_with(vol_b_root);
                let b_in_b = b.starts_with(vol_b_root);
                a_in_b == b_in_b
            }
        }

        fn spawn_midstream_crash_partial(
            src_file: &Path,
            part_file: &Path,
            sig_file: &Path,
        ) -> u64 {
            let _ = std::fs::remove_file(sig_file);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "fastcopy::tests::resume_protects_third_party_destinations_handles_access_revocation_and_both_restart_paths",
                    "--nocapture",
                ])
                .env("RF_TEST_CRASH_MID_COPY_HELPER", "1")
                .env("RF_TEST_CRASH_SRC", src_file)
                .env("RF_TEST_CRASH_DST", part_file)
                .env("RF_TEST_CRASH_SIG", sig_file)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn mid-copy crash helper");
            let deadline = Instant::now() + Duration::from_secs(20);
            while !sig_file.is_file() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
            std::fs::read_to_string(sig_file)
                .expect("midstream checkpoint signal")
                .trim()
                .parse()
                .expect("transferred bytes")
        }

        let root = base("b04-02-durable-replace-and-journal-errors");
        let jrn_dir = root.join("journals");
        std::fs::create_dir_all(&jrn_dir).unwrap();
        set_journal_dir(jrn_dir);

        // 1. Abrupt interruption after moving approved read-only target aside -> `"RA"` is durably
        //    synced in `.jrn`, source & moved-aside target remain intact, and `resume()` recovers
        //    and completes the simulated cross-volume Move cleanly:
        {
            let case = root.join("interrupted_move_aside_clean_resume");
            let (vol_b, dst_dir) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            let s1 = vol_b.join("config.toml");
            let d1 = dst_dir.join("config.toml");
            std::fs::write(&s1, b"NEW-REPLACE-CONFIG-V2").unwrap();
            std::fs::write(&d1, b"APPROVED-OLD-READONLY-CONFIG-V1").unwrap();
            set_readonly(&d1);

            let captured_aside: Mutex<Option<PathBuf>> = Mutex::new(None);
            let interrupt_cb = |_op: Op, _src: &Path, dst: &Path, aside: &Path| -> bool {
                if dst.ends_with("config.toml") {
                    *captured_aside.lock().unwrap() = Some(aside.to_path_buf());
                    return true;
                }
                false
            };
            let hooks = StageTestHooks {
                interrupt_after_target_moved_aside: Some(&interrupt_cb),
                ..Default::default()
            };
            let is_same_vol = simulated_same_vol(&vol_b);
            let t_move = Arc::new(answering(Resolve::Replace));
            let err = transfer_with_stage_hooks(
                Transfer::Move,
                std::slice::from_ref(&s1),
                &dst_dir,
                t_move.clone(),
                &is_same_vol,
                Some(&hooks),
            )
            .expect_err("simulated interruption after move-aside must abort and retain journal");
            let mce = err
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            let jrn = mce
                .journal_path
                .clone()
                .expect("retained .jrn after interrupted publication");
            let aside_path = captured_aside
                .into_inner()
                .unwrap()
                .expect("captured aside_path");

            assert!(jrn.is_file(), "recovery journal retained on disk");
            assert!(
                !d1.exists(),
                "destination temporarily vacated right after move-aside"
            );
            assert_eq!(
                std::fs::read(&aside_path).unwrap(),
                b"APPROVED-OLD-READONLY-CONFIG-V1",
                "approved old target preserved intact at aside_path"
            );
            assert_eq!(
                std::fs::read(&s1).unwrap(),
                b"NEW-REPLACE-CONFIG-V2",
                "Move source retained"
            );

            let records = crate::journal::read(&jrn).expect("read synced journal");
            assert!(
                records
                    .iter()
                    .any(|r| r.len() == 7 && r[0] == "RA" && Path::new(&r[3]) == aside_path),
                "journal MUST contain synced 7-field 'RA' record before move-aside: {records:?}"
            );
            assert!(
                !records.iter().any(|r| r[0] == "RC"),
                "interrupted move-aside must not have 'RC' yet"
            );

            // Resume reconciles `"RA"`, rolls old target back to `d1` with `READONLY`, completes
            // the replacement, disposes `aside_path`, removes `s1`, and closes `.jrn`:
            assert!(
                resume(&jrn, Arc::new(tracker())).unwrap(),
                "resume after interrupted move-aside"
            );
            assert!(
                !s1.exists(),
                "Move source deleted after verified resumed replacement"
            );
            assert!(
                !aside_path.exists(),
                "superseded move-aside target disposed cleanly"
            );
            assert!(
                !jrn.exists(),
                "journal closed after clean resumed completion"
            );
            assert_eq!(std::fs::read(&d1).unwrap(), b"NEW-REPLACE-CONFIG-V2");
        }

        // 2. Interrupted publication + unrelated read-only occupant planted at `dst` before `resume()`:
        //    `resume()` leaves the unrelated occupant untouched, restores `READONLY` on the approved
        //    old target at `aside_path`, reports `StrandedReplacementTarget` with exact `aside_path`,
        //    retains `.jrn`, and succeeds on retry once the occupant is removed:
        {
            let case = root.join("interrupted_move_aside_unrelated_occupant_then_retry");
            let (src_dir, dst_dir) = (case.join("src"), case.join("dst"));
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            let s2 = src_dir.join("report.txt");
            let d2 = dst_dir.join("report.txt");
            std::fs::write(&s2, b"NEW-COPY-REPORT-PAYLOAD").unwrap();
            std::fs::write(&d2, b"OLD-APPROVED-TARGET-MUST-SURVIVE").unwrap();
            set_readonly(&d2);

            let captured_aside: Mutex<Option<PathBuf>> = Mutex::new(None);
            let interrupt_cb = |_op: Op, _src: &Path, _dst: &Path, aside: &Path| -> bool {
                *captured_aside.lock().unwrap() = Some(aside.to_path_buf());
                true
            };
            let hooks = StageTestHooks {
                interrupt_after_target_moved_aside: Some(&interrupt_cb),
                ..Default::default()
            };
            let err_initial = transfer_with_stage_hooks(
                Transfer::Copy,
                std::slice::from_ref(&s2),
                &dst_dir,
                Arc::new(answering(Resolve::Replace)),
                same_volume,
                Some(&hooks),
            )
            .expect_err("simulated interruption on Copy replace");
            let tse = err_initial
                .downcast_ref::<TransferSafetyError>()
                .expect("typed TransferSafetyError");
            let jrn = tse.journal_path.clone().expect("retained Copy .jrn");
            let aside_path = captured_aside
                .into_inner()
                .unwrap()
                .expect("captured aside_path");

            // Plant an unrelated read-only occupant at `d2` while crashed:
            std::fs::write(&d2, b"UNRELATED-READONLY-OCCUPANT").unwrap();
            set_readonly(&d2);

            let res_blocked = resume(&jrn, Arc::new(tracker())).expect_err(
                "unrelated occupant at dst must block rollback and preserve both files",
            );
            let err_msg = res_blocked.to_string();
            assert!(
                err_msg.contains(&aside_path.to_string_lossy().into_owned()),
                "ResumeError Display MUST report retained aside_path ('{}'), got: {err_msg}",
                aside_path.display()
            );
            let re = res_blocked
                .downcast_ref::<ResumeError>()
                .expect("typed ResumeError");
            assert!(
                re.issues.iter().any(|iss| matches!(
                    iss,
                    ResumeIssue::StrandedReplacementTarget {
                        src,
                        dst,
                        retained_aside_path,
                        ..
                    } if src == &s2 && dst == &d2 && retained_aside_path == &aside_path
                )),
                "expected StrandedReplacementTarget naming aside_path, got: {:?}",
                re.issues
            );
            assert_eq!(
                std::fs::read(&d2).unwrap(),
                b"UNRELATED-READONLY-OCCUPANT",
                "unrelated occupant bytes MUST remain untouched"
            );
            assert!(
                has_readonly(&d2),
                "unrelated occupant READONLY attribute untouched"
            );
            assert_eq!(
                std::fs::read(&aside_path).unwrap(),
                b"OLD-APPROVED-TARGET-MUST-SURVIVE",
                "approved old target MUST remain intact at aside_path"
            );
            assert!(
                has_readonly(&aside_path),
                "approved old target READONLY attribute MUST be restored at aside_path"
            );
            assert!(jrn.is_file(), "journal MUST remain retained for retry");

            // User relocates the unrelated occupant away from `d2` and retries `resume()`:
            clear_readonly(&d2);
            std::fs::remove_file(&d2).unwrap();

            assert!(
                resume(&jrn, Arc::new(tracker())).unwrap(),
                "retry succeeds once unrelated occupant is removed"
            );
            assert_eq!(std::fs::read(&d2).unwrap(), b"NEW-COPY-REPORT-PAYLOAD");
            assert!(
                !aside_path.exists(),
                "aside_path disposed after successful retry"
            );
            assert!(!jrn.exists(), "journal closed after successful retry");
        }

        // 3. Checked attribute-restore (`FileBasicInfo`) and final disposition (`FileDispositionInfo`)
        //    failures are explicitly reported without losing `dst`, Move `src`, or `aside_path`:
        {
            let case = root.join("checked_attr_restore_and_disposition_errors");
            let (vol_b, dst_dir) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            // 3a. Publish fails AND restoring target attributes fails -> error surfaces explicitly:
            let s3a = vol_b.join("attr_fail.txt");
            let d3a = dst_dir.join("attr_fail.txt");
            std::fs::write(&s3a, b"NEW-ATTR-SOURCE").unwrap();
            std::fs::write(&d3a, b"OLD-READONLY-TARGET-3A").unwrap();
            set_readonly(&d3a);

            let fail_pub = |dst: &Path| dst.ends_with("attr_fail.txt");
            let fail_attr = |dst: &Path| dst.ends_with("attr_fail.txt");
            let hooks_3a = StageTestHooks {
                fail_publish_after_aside: Some(&fail_pub),
                fail_target_attr_restore: Some(&fail_attr),
                ..Default::default()
            };
            let err_3a = transfer_with_stage_hooks(
                Transfer::Copy,
                std::slice::from_ref(&s3a),
                &dst_dir,
                Arc::new(answering(Resolve::Replace)),
                same_volume,
                Some(&hooks_3a),
            )
            .expect_err("attribute-restore failure during rollback MUST NOT be ignored");
            let tse_3a = err_3a
                .downcast_ref::<TransferSafetyError>()
                .expect("typed TransferSafetyError");
            assert!(
                tse_3a
                    .safety_errors
                    .iter()
                    .any(|(_, _, msg)| msg.contains("restoring original attributes failed")),
                "expected explicit attribute-restore error, got: {:?}",
                tse_3a.safety_errors
            );
            assert_eq!(
                std::fs::read(&d3a).unwrap(),
                b"OLD-READONLY-TARGET-3A",
                "old target rolled back to d3a"
            );
            if let Some(ref jrn) = tse_3a.journal_path {
                discard(jrn);
            }
            clear_readonly(&d3a);

            // 3b. Final move-aside disposition fails AFTER `d3b` is published on a Move:
            //     `d3b` keeps the newly published bytes (never deleted!), `s3b` (Move source) is
            //     retained untouched, and `MoveCleanupError` explicitly reports the retained `.bak` path!
            let s3b = vol_b.join("disp_fail.txt");
            let d3b = dst_dir.join("disp_fail.txt");
            std::fs::write(&s3b, b"NEW-PUBLISHED-PAYLOAD-3B").unwrap();
            std::fs::write(&d3b, b"OLD-SUPERSEDED-READONLY-3B").unwrap();
            set_readonly(&d3b);

            let fail_disp = |dst: &Path| dst.ends_with("disp_fail.txt");
            let hooks_3b = StageTestHooks {
                fail_aside_disposition: Some(&fail_disp),
                ..Default::default()
            };
            let is_same_vol = simulated_same_vol(&vol_b);
            let err_3b = transfer_with_stage_hooks(
                Transfer::Move,
                std::slice::from_ref(&s3b),
                &dst_dir,
                Arc::new(answering(Resolve::Replace)),
                &is_same_vol,
                Some(&hooks_3b),
            )
            .expect_err("final move-aside disposition failure MUST NOT be ignored");
            let mce_3b = err_3b
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert_eq!(
                std::fs::read(&d3b).unwrap(),
                b"NEW-PUBLISHED-PAYLOAD-3B",
                "published destination MUST NOT be deleted when post-publish aside disposition fails"
            );
            assert_eq!(
                std::fs::read(&s3b).unwrap(),
                b"NEW-PUBLISHED-PAYLOAD-3B",
                "Move source MUST be retained when post-publish aside disposition fails"
            );
            let (_, _, reason_3b) = mce_3b
                .safety_errors
                .first()
                .expect("explicit safety error naming retained aside_path");
            assert!(
                reason_3b.contains("superseded replacement target remains retained at '"),
                "unexpected error message: {reason_3b}"
            );
            let retained_bak = reason_3b
                .split("remains retained at '")
                .nth(1)
                .and_then(|rest| rest.split('\'').next())
                .map(PathBuf::from)
                .expect("extract retained aside_path from error");
            assert!(
                retained_bak.is_file(),
                "reported retained aside_path MUST exist on disk: {}",
                retained_bak.display()
            );
            assert_eq!(
                std::fs::read(&retained_bak).unwrap(),
                b"OLD-SUPERSEDED-READONLY-3B"
            );
            assert!(
                has_readonly(&retained_bak),
                "READONLY attribute restored on retained superseded target"
            );
            clear_readonly(&retained_bak);
            let _ = std::fs::remove_file(&retained_bak);
            if let Some(ref jrn) = mce_3b.journal_path {
                discard(jrn);
            }
        }

        // 4. Resumed partial relocation durability (`"TR"` synced BEFORE rename, post-rename `"T"`
        //    failure rollback + explicit retained-path reporting, and clean `resume()` carry-on retry):
        TEST_RESTARTABLE_MIN.with(|c| c.set(Some(64 * 1024)));
        {
            let case = root.join("partial_relocation_durability_and_retry");
            let (vol_b, dst_dir) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            let payload: Vec<u8> = (0..(8 * 1024 * 1024u32))
                .map(|i| ((i * 31 + 11) % 251) as u8)
                .collect();
            let s4 = vol_b.join("large_resume.bin");
            let d4 = dst_dir.join("large_resume.bin");
            std::fs::write(&s4, &payload).unwrap();

            let p = plan(std::slice::from_ref(&s4), &dst_dir, false);
            let jr = journal_start(
                Transfer::Move,
                false,
                Verify::Full,
                std::slice::from_ref(&s4),
                &dst_dir,
                &p,
            )
            .unwrap();
            let tag = jr.path.file_stem().unwrap().to_string_lossy().into_owned();
            let (old_part_path, part_inode) = allocate_owned_part(&d4, &tag).unwrap();
            jr.record_partial(0, &old_part_path, part_inode);
            jr.sync();
            let jrn = jr.path.clone();
            drop(jr);

            let stopped = spawn_midstream_crash_partial(&s4, &old_part_path, &case.join("mid.sig"));
            assert!(stopped > 0 && stopped < payload.len() as u64);

            // 4a. `"TR"` journal sync failure aborts BEFORE relocating `old_part_path`:
            let fail_tr = |tag: &str| tag == "TR";
            let hooks_tr = StageTestHooks {
                fail_journal_tag: Some(&fail_tr),
                ..Default::default()
            };
            let err_tr = resume_with_stage_hooks(&jrn, Arc::new(tracker()), Some(&hooks_tr))
                .expect_err("TR journal sync failure must abort before relocating partial");
            let mce_tr = err_tr
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(
                !mce_tr.journal_errors.is_empty(),
                "expected journal_errors: {mce_tr:?}"
            );
            assert!(
                mce_tr.journal_errors[0].contains(&old_part_path.to_string_lossy().into_owned()),
                "error must report retained old_part_path: {:?}",
                mce_tr.journal_errors
            );
            assert_eq!(
                plain_file_inode(&old_part_path).ok(),
                Some(part_inode),
                "recoverable partial MUST NOT have moved when 'TR' failed"
            );
            assert!(s4.is_file() && jrn.is_file());

            // 4b. Post-relocation `"T"` failure rolls `locked.hold` back to `old_part_path`, keeps
            //     `"TR"` in `.jrn`, and reports the retained partial path explicitly:
            let fail_t = |tag: &str| tag == "T";
            let hooks_t = StageTestHooks {
                fail_journal_tag: Some(&fail_t),
                ..Default::default()
            };
            let err_t = resume_with_stage_hooks(&jrn, Arc::new(tracker()), Some(&hooks_t))
                .expect_err("post-relocation T journal failure must roll back and report");
            let mce_t = err_t
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(!mce_t.journal_errors.is_empty());
            assert!(
                mce_t.journal_errors[0].contains(&old_part_path.to_string_lossy().into_owned()),
                "error must report rolled-back partial path: {:?}",
                mce_t.journal_errors
            );
            assert_eq!(
                plain_file_inode(&old_part_path).ok(),
                Some(part_inode),
                "rolled-back partial MUST preserve exact MFT inode at old_part_path"
            );
            let recs_after_tr = crate::journal::read(&jrn).unwrap();
            assert!(
                recs_after_tr.iter().any(|r| r.len() == 5 && r[0] == "TR"),
                "journal contains 'TR' relocation intent record: {recs_after_tr:?}"
            );

            // 4c. Clean `resume()` retry reconciles `"TR"`, carries on from the mid-stream partial,
            //     verifies full 8 MiB payload, deletes Move source, and closes `.jrn`:
            let carried_before = RESTART_CARRIED_ON_COUNT.load(Ordering::Relaxed);
            assert!(
                resume(&jrn, Arc::new(tracker())).unwrap(),
                "clean resume retry after TR/T failures"
            );
            assert_eq!(
                RESTART_CARRIED_ON_COUNT.load(Ordering::Relaxed) - carried_before,
                1,
                "resumed partial MUST carry on where it stopped"
            );
            assert!(!s4.exists() && !old_part_path.exists() && !jrn.exists());
            assert_eq!(std::fs::read(&d4).unwrap(), payload);
        }
        TEST_RESTARTABLE_MIN.with(|c| c.set(None));

        // 5. Journal `"RA"` (pre-move-aside), `"START"`, and `"F"` failures propagate as typed
        //    journal errors without mutating replacement targets or deleting Move sources:
        {
            let case = root.join("journal_ra_start_and_f_failures");
            let (vol_b, dst_dir) = (case.join("vol_b"), case.join("dst"));
            std::fs::create_dir_all(&vol_b).unwrap();
            std::fs::create_dir_all(&dst_dir).unwrap();

            let s5 = vol_b.join("item.dat");
            let d5 = dst_dir.join("item.dat");
            std::fs::write(&s5, b"SOURCE-5-BYTES").unwrap();
            std::fs::write(&d5, b"APPROVED-READONLY-TARGET-5").unwrap();
            set_readonly(&d5);

            // 5a. `"RA"` write/sync failure on Copy replace -> `JournalPersistenceError`, and `d5`
            //     is NEVER moved aside and NEVER loses `FILE_ATTRIBUTE_READONLY`:
            let fail_ra = |tag: &str| tag == "RA";
            let hooks_ra = StageTestHooks {
                fail_journal_tag: Some(&fail_ra),
                ..Default::default()
            };
            let err_ra = transfer_with_stage_hooks(
                Transfer::Copy,
                std::slice::from_ref(&s5),
                &dst_dir,
                Arc::new(answering(Resolve::Replace)),
                same_volume,
                Some(&hooks_ra),
            )
            .expect_err("RA journal failure must abort before moving target aside");
            let jpe = err_ra
                .downcast_ref::<JournalPersistenceError>()
                .expect("typed JournalPersistenceError on Copy RA failure");
            assert!(!jpe.journal_errors.is_empty());
            assert_eq!(std::fs::read(&d5).unwrap(), b"APPROVED-READONLY-TARGET-5");
            assert!(
                has_readonly(&d5),
                "d5 READONLY attribute MUST NOT be cleared if 'RA' journal sync fails"
            );
            if let Some(ref jrn) = jpe.journal_path {
                discard(jrn);
            }

            // 5b. `"START"` journal failure on Move -> `MoveCleanupError` before mutating files:
            let fail_start = |tag: &str| tag == "START";
            let hooks_start = StageTestHooks {
                fail_journal_tag: Some(&fail_start),
                ..Default::default()
            };
            let is_same_vol = simulated_same_vol(&vol_b);
            let err_start = transfer_with_stage_hooks(
                Transfer::Move,
                std::slice::from_ref(&s5),
                &dst_dir,
                Arc::new(answering(Resolve::Replace)),
                &is_same_vol,
                Some(&hooks_start),
            )
            .expect_err("START journal failure must abort Move cleanly");
            let mce_start = err_start
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError on Move START failure");
            assert!(!mce_start.journal_errors.is_empty());
            assert_eq!(std::fs::read(&s5).unwrap(), b"SOURCE-5-BYTES");
            assert_eq!(std::fs::read(&d5).unwrap(), b"APPROVED-READONLY-TARGET-5");
            assert!(has_readonly(&d5));

            // 5c. `"F"` completion journal failure on Move -> `MoveCleanupError` retains Move source `s5`!
            clear_readonly(&d5);
            std::fs::remove_file(&d5).unwrap();
            let fail_f = |tag: &str| tag == "F";
            let hooks_f = StageTestHooks {
                fail_journal_tag: Some(&fail_f),
                ..Default::default()
            };
            let t_f = Arc::new(tracker());
            let err_f = transfer_with_stage_hooks(
                Transfer::Move,
                std::slice::from_ref(&s5),
                &dst_dir,
                t_f.clone(),
                &is_same_vol,
                Some(&hooks_f),
            )
            .expect_err(
                "F journal failure on Move MUST retain source and surface MoveCleanupError",
            );
            let mce_f = err_f
                .downcast_ref::<MoveCleanupError>()
                .expect("typed MoveCleanupError");
            assert!(!mce_f.journal_errors.is_empty());
            assert_eq!(
                std::fs::read(&s5).unwrap(),
                b"SOURCE-5-BYTES",
                "Move source MUST NOT be deleted when 'F' completion journal record fails"
            );
            assert!(
                t_f.results.lock().unwrap().is_empty(),
                "no false undo pair on journal error"
            );
            if let Some(ref jrn) = mce_f.journal_path {
                discard(jrn);
            }
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn v130_listed_ids_merge_and_no_room_settle_behave_as_specified() {
        let base = base("v130-merge-room");
        let (src, dst) = (base.join("kaynak"), base.join("hedef"));
        std::fs::create_dir_all(src.join("alt")).unwrap();
        std::fs::create_dir_all(dst.join("kaynak/alt")).unwrap();
        for n in [
            "bağlı.txt",
            "farklı.txt",
            "Harf.txt",
            "yeni.txt",
            "alt/iç.txt",
            "alt/başka.txt",
        ] {
            std::fs::write(src.join(n), n).unwrap();
        }
        for n in ["bağlı.txt", "alt/iç.txt"] {
            std::fs::hard_link(src.join(n), dst.join("kaynak").join(n)).unwrap();
        }
        std::fs::write(dst.join("kaynak/farklı.txt"), b"eski").unwrap();
        std::fs::write(dst.join("kaynak/harf.txt"), b"eski").unwrap();
        std::fs::write(dst.join("kaynak/alt/başka.txt"), b"eski").unwrap();
        let mut p = plan(&[src.clone()], &dst, false);
        let mut asked: Vec<PathBuf> = p.conflicts.iter().map(|c| c.0.dst.clone()).collect();
        let mut want: Vec<PathBuf> = ["farklı.txt", "Harf.txt", "alt/başka.txt"]
            .iter()
            .map(|n| dst.join("kaynak").join(n))
            .collect();
        asked.sort();
        want.sort();
        assert_eq!(asked, want);
        assert_eq!(
            p.jobs.iter().map(|j| j.dst.clone()).collect::<Vec<_>>(),
            vec![dst.join("kaynak/yeni.txt")]
        );
        p.resolve(&[Resolve::Replace, Resolve::KeepBoth, Resolve::Skip]);
        assert_eq!(p.replaced, 4);

        let count = Cell::new(0);
        assert!(settle_room(
            || None,
            |_| {
                count.set(count.get() + 1);
                NoRoom::Cancel
            }
        ));
        assert_eq!(count.get(), 0);
        assert!(!settle_room(|| Some(5), |_| NoRoom::Cancel));
        assert!(settle_room(|| Some(5), |_| NoRoom::Anyway));
        count.set(0);
        assert!(settle_room(
            || {
                let c = count.get();
                count.set(c + 1);
                (c < 2).then_some(5)
            },
            |_| NoRoom::Retry
        ));
        assert_eq!(count.get(), 3);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discard_safely_rolls_back_ra_cleans_partials_and_preserves_changed_dest() {
        let base = base("discard-safely-ra");
        let dst_dir = base.join("dst");
        let stage_dir = dst_dir.join(".rfstage-test-1");
        let jrn_dir = base.join("Recovery");
        std::fs::create_dir_all(&stage_dir).unwrap();
        std::fs::create_dir_all(&jrn_dir).unwrap();

        // Case 1: `dst` missing -> aside file is rolled back cleanly + `.rfpart` deleted + `.rfstage-*` pruned.
        let dst1 = dst_dir.join("orig.txt");
        let aside1 = stage_dir.join("orig.aside");
        std::fs::write(&aside1, b"ORIGINAL-1").unwrap();
        let aside1_id = capture_node_identity(&aside1).unwrap();
        let part1 = stage_dir.join("orig.rfpart");
        std::fs::write(&part1, b"PARTIAL-1").unwrap();
        let part1_inode = plain_file_inode(&part1).unwrap();
        let jrn1 = jrn_dir.join("j1.jrn");
        {
            let mut w = crate::journal::Writer::create(&jrn1).unwrap();
            w.record(&["B", "c", "0", "0", &ps(&dst_dir), &ps(&base.join("src"))])
                .unwrap();
            w.record(&["P"]).unwrap();
            w.record(&[
                "T",
                "0",
                &ps(&part1),
                &format!("{}:{}:{}", part1_inode.0, part1_inode.1, part1_inode.2),
            ])
            .unwrap();
            w.record(&[
                "RA",
                "0",
                &ps(&dst1),
                &ps(&aside1),
                &encode_opt_node_id(Some(aside1_id)),
                "32",
                "-",
            ])
            .unwrap();
            w.sync().unwrap();
        }
        let o1 = discard_safely(&jrn1);
        assert_eq!(o1.rolled_back, 1);
        assert_eq!(o1.cleaned_partials, 1);
        assert_eq!(o1.pruned_stage_dirs, 1);
        assert!(o1.journal_removed);
        assert!(o1.errors.is_empty());
        assert_eq!(std::fs::read(&dst1).unwrap(), b"ORIGINAL-1");
        assert!(!part1.exists());
        assert!(!stage_dir.exists());
        // Idempotent second call:
        let o1_again = discard_safely(&jrn1);
        assert!(o1_again.already_gone);

        // Case 2: `dst` occupied/changed since interruption -> BOTH versions preserved in place,
        // journal & staging dir KEPT, and 2x repeated `discard_safely` calls are byte-for-byte idempotent.
        let stage_dir2 = dst_dir.join(".rfstage-test-2");
        std::fs::create_dir_all(&stage_dir2).unwrap();
        let dst2 = dst_dir.join("both.txt");
        std::fs::write(&dst2, b"NEW-USER-EDIT").unwrap();
        let aside2 = stage_dir2.join("both.aside");
        std::fs::write(&aside2, b"ORIGINAL-2").unwrap();
        let aside2_id = capture_node_identity(&aside2).unwrap();
        let jrn2 = jrn_dir.join("j2.jrn");
        {
            let mut w = crate::journal::Writer::create(&jrn2).unwrap();
            w.record(&["B", "c", "0", "0", &ps(&dst_dir), &ps(&base.join("src"))])
                .unwrap();
            w.record(&["P"]).unwrap();
            w.record(&[
                "RA",
                "0",
                &ps(&dst2),
                &ps(&aside2),
                &encode_opt_node_id(Some(aside2_id)),
                "32",
                "-",
            ])
            .unwrap();
            w.sync().unwrap();
        }
        let o2 = discard_safely(&jrn2);
        assert!(o2.errors.is_empty());
        assert!(!o2.journal_removed, "conflict must retain journal (A05)");
        assert!(jrn2.is_file());
        assert!(stage_dir2.is_dir());
        assert_eq!(o2.preserved_conflicts.len(), 1);
        let (_, kept_path) = &o2.preserved_conflicts[0];
        assert_eq!(kept_path, &aside2);
        assert_eq!(std::fs::read(&dst2).unwrap(), b"NEW-USER-EDIT");
        assert_eq!(std::fs::read(&aside2).unwrap(), b"ORIGINAL-2");
        let o2_repeat = discard_safely(&jrn2);
        assert_eq!(
            o2_repeat, o2,
            "repeated discard_safely must be byte-for-byte idempotent"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a05_a06_a19_fail_closed_journal_crc_ra_rc_rfpart_swap_and_strict_count() {
        use std::os::windows::fs::OpenOptionsExt;
        let base = base("a05-a06-a19");
        let dst_dir = base.join("dst");
        let jrn_dir = base.join("Recovery");
        std::fs::create_dir_all(&dst_dir).unwrap();
        std::fs::create_dir_all(&jrn_dir).unwrap();

        // 1. RA followed by RC -> committed_via_rc == 1, journal removed cleanly.
        let stage_rc = dst_dir.join(".rfstage-rc");
        std::fs::create_dir_all(&stage_rc).unwrap();
        let aside_rc = stage_rc.join("ok.aside");
        std::fs::write(&aside_rc, b"OLD").unwrap();
        let aside_rc_id = capture_node_identity(&aside_rc).unwrap();
        let jrn_rc = jrn_dir.join("ra_then_rc.jrn");
        {
            let mut w = crate::journal::Writer::create(&jrn_rc).unwrap();
            w.record(&["B", "c", "0", "0", &ps(&dst_dir), &ps(&base.join("src"))])
                .unwrap();
            w.record(&["P"]).unwrap();
            w.record(&[
                "RA",
                "0",
                &ps(&dst_dir.join("ok.txt")),
                &ps(&aside_rc),
                &encode_opt_node_id(Some(aside_rc_id)),
                "32",
                "-",
            ])
            .unwrap();
            w.record(&["RC", "0"]).unwrap();
            w.sync().unwrap();
        }
        let orc = discard_safely(&jrn_rc);
        assert_eq!(orc.committed_via_rc, 1);
        assert!(orc.journal_removed);

        // 2. RA recorded AFTER RC -> treated as unresolved and rolled back!
        let stage_after = dst_dir.join(".rfstage-after");
        std::fs::create_dir_all(&stage_after).unwrap();
        let dst_after = dst_dir.join("after.txt");
        let aside_after = stage_after.join("after.aside");
        std::fs::write(&aside_after, b"AFTER-RC").unwrap();
        let aside_after_id = capture_node_identity(&aside_after).unwrap();
        let jrn_after = jrn_dir.join("rc_then_ra.jrn");
        {
            let mut w = crate::journal::Writer::create(&jrn_after).unwrap();
            w.record(&["B", "c", "0", "0", &ps(&dst_dir), &ps(&base.join("src"))])
                .unwrap();
            w.record(&["P"]).unwrap();
            w.record(&["RC", "0"]).unwrap();
            w.record(&[
                "RA",
                "0",
                &ps(&dst_after),
                &ps(&aside_after),
                &encode_opt_node_id(Some(aside_after_id)),
                "32",
                "-",
            ])
            .unwrap();
            w.sync().unwrap();
        }
        let oafter = discard_safely(&jrn_after);
        assert_eq!(oafter.rolled_back, 1);
        assert!(oafter.journal_removed);
        assert_eq!(std::fs::read(&dst_after).unwrap(), b"AFTER-RC");

        // 3. Corrupt/truncated CRC tail -> journal MUST be kept and interrupted() must NOT delete it!
        let jrn_crc = jrn_dir.join("corrupt_tail.jrn");
        {
            let mut w = crate::journal::Writer::create(&jrn_crc).unwrap();
            w.record(&["B", "c", "0", "0", &ps(&dst_dir), &ps(&base.join("src"))])
                .unwrap();
            w.record(&["P"]).unwrap();
            w.sync().unwrap();
        }
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&jrn_crc)
            .unwrap()
            .write_all(b"deadbeef\tRA\t0\tpartial")
            .unwrap();
        let found = interrupted_in(std::slice::from_ref(&jrn_dir));
        assert!(
            found
                .iter()
                .any(|j| j.journal == jrn_crc && j.corrupt_or_incomplete)
        );
        assert!(
            jrn_crc.is_file(),
            "interrupted() must NEVER delete corrupt journal"
        );
        let ocrc = discard_safely(&jrn_crc);
        assert!(ocrc.has_corrupt_tail);
        assert!(!ocrc.journal_removed);
        assert!(jrn_crc.is_file());

        // 4. Missing uncommitted RA aside -> missing_uncommitted_aside recorded and journal retained.
        let jrn_miss = jrn_dir.join("missing_aside.jrn");
        let missing_aside = dst_dir.join(".rfstage-gone").join("ghost.aside");
        {
            let mut w = crate::journal::Writer::create(&jrn_miss).unwrap();
            w.record(&["B", "c", "0", "0", &ps(&dst_dir), &ps(&base.join("src"))])
                .unwrap();
            w.record(&["P"]).unwrap();
            w.record(&[
                "RA",
                "0",
                &ps(&dst_dir.join("ghost.txt")),
                &ps(&missing_aside),
                &encode_opt_node_id(Some(aside_after_id)),
                "32",
                "-",
            ])
            .unwrap();
            w.sync().unwrap();
        }
        let omiss = discard_safely(&jrn_miss);
        assert_eq!(omiss.missing_uncommitted_aside.len(), 1);
        assert!(!omiss.journal_removed);
        assert!(jrn_miss.is_file());

        // 5. A06: Swapped `.rfpart` inode -> substitute file untouched & journal retained!
        let stage_swap = dst_dir.join(".rfstage-swap");
        std::fs::create_dir_all(&stage_swap).unwrap();
        let part_orig = stage_swap.join("victim.rfpart");
        std::fs::write(&part_orig, b"ORIG-PART").unwrap();
        let orig_inode = plain_file_inode(&part_orig).unwrap();
        std::fs::remove_file(&part_orig).unwrap();
        std::fs::write(&part_orig, b"SUBSTITUTE-USER-FILE").unwrap();
        let jrn_swap = jrn_dir.join("swap_rfpart.jrn");
        {
            let mut w = crate::journal::Writer::create(&jrn_swap).unwrap();
            w.record(&["B", "c", "0", "0", &ps(&dst_dir), &ps(&base.join("src"))])
                .unwrap();
            w.record(&["P"]).unwrap();
            w.record(&[
                "T",
                "0",
                &ps(&part_orig),
                &format!("{}:{}:{}", orig_inode.0, orig_inode.1, orig_inode.2),
            ])
            .unwrap();
            w.sync().unwrap();
        }
        let oswap = discard_safely(&jrn_swap);
        assert!(!oswap.errors.is_empty());
        assert!(!oswap.journal_removed);
        assert_eq!(std::fs::read(&part_orig).unwrap(), b"SUBSTITUTE-USER-FILE");

        // 6. A06: Delete-denied `.rfpart` (held open without FILE_SHARE_DELETE) -> journal retained!
        let part_lock = stage_swap.join("locked.rfpart");
        std::fs::write(&part_lock, b"LOCKED-PART").unwrap();
        let lock_inode = plain_file_inode(&part_lock).unwrap();
        let _holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&part_lock)
            .unwrap();
        let jrn_lock = jrn_dir.join("lock_rfpart.jrn");
        {
            let mut w = crate::journal::Writer::create(&jrn_lock).unwrap();
            w.record(&["B", "c", "0", "0", &ps(&dst_dir), &ps(&base.join("src"))])
                .unwrap();
            w.record(&["P"]).unwrap();
            w.record(&[
                "T",
                "0",
                &ps(&part_lock),
                &format!("{}:{}:{}", lock_inode.0, lock_inode.1, lock_inode.2),
            ])
            .unwrap();
            w.sync().unwrap();
        }
        let olock = discard_safely(&jrn_lock);
        assert!(!olock.errors.is_empty());
        assert!(!olock.journal_removed);
        assert!(part_lock.is_file());
        drop(_holder);

        // 7. A19: Strict unresolved recovery count detects corrupt `.jrn` and fails closed on file-as-dir.
        assert!(unresolved_recovery_count_strict(&jrn_dir).unwrap() >= 4);
        assert!(unresolved_recovery_count_strict(&part_orig).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod a05_a17_v3_tests {
    use super::*;

    #[test]
    fn a05_v3_corrupt_and_invalid_journals_are_never_discarded_on_resume_or_discard() {
        let root = std::env::temp_dir().join(format!("rf-a05-v3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mk = |name: &str, recs: &[&[&str]], tail: &[u8]| -> PathBuf {
            let p = root.join(name);
            {
                let mut w = crate::journal::Writer::create(&p).unwrap();
                for r in recs {
                    w.record(r).unwrap();
                }
                w.sync().unwrap();
            }
            if !tail.is_empty() {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
                f.write_all(tail).unwrap();
            }
            p
        };

        // 1. Missing P record.
        let no_p = mk(
            "no_p.jrn",
            &[
                &["B", "c", "0", "0", r"C:\dst", r"C:\src"],
                &["J", "c", "0", "10", r"C:\src\a", r"C:\dst\a"],
            ],
            &[],
        );
        // 2. Missing B record.
        let no_b = mk("no_b.jrn", &[&["P"]], &[]);
        // 3. Valid CRC but structurally invalid T pointing at src/dst (not .rfstage-/.rfpart).
        let bad_t = mk(
            "bad_t.jrn",
            &[
                &["B", "c", "0", "0", r"C:\dst", r"C:\src"],
                &["J", "c", "0", "10", r"C:\src\a", r"C:\dst\a"],
                &["P"],
                &["T", "0", r"C:\dst\a", "1:2:3"],
            ],
            &[],
        );
        // 4. Truncated final record.
        let trunc = mk(
            "trunc.jrn",
            &[
                &["B", "c", "0", "0", r"C:\dst", r"C:\src"],
                &["J", "c", "0", "10", r"C:\src\a", r"C:\dst\a"],
                &["P"],
            ],
            b"deadbe",
        );

        let tracker = Arc::new(Tracker::new(
            Box::new(|_, _, _| {}),
            Arc::new(AtomicBool::new(false)),
        ));
        for p in [&no_p, &no_b, &bad_t, &trunc] {
            assert!(
                resume_inner(p, tracker.clone(), None).is_err(),
                "invalid journal {} MUST return Err (never Ok(true))",
                p.display()
            );
            assert!(
                p.is_file(),
                "invalid journal {} MUST NOT be auto-discarded on failed resume",
                p.display()
            );
            let d = discard_safely(p);
            assert!(
                !d.errors.is_empty() && p.is_file(),
                "discard_safely MUST preserve invalid journal {}: {d:?}",
                p.display()
            );
        }

        // Strict recovery count includes `.rfaside.rec` files too (A09/A10).
        let rec_file = root.join("rfaside-1.rfaside.rec");
        std::fs::write(&rec_file, b"record").unwrap();
        assert_eq!(unresolved_recovery_count_strict(&root).unwrap(), 5);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a17_v3_shutdown_flush_reports_busy_lock_timeout_and_sync_error() {
        let _busy = crate::shutdown_guard::register_durable_sync_hook(|budget| {
            assert!(budget <= Duration::from_millis(200));
            Err("journal writer lock busy past shutdown deadline".to_string())
        });
        let _sync_err = crate::shutdown_guard::register_durable_sync_hook(|_| {
            Err("FlushFileBuffers I/O error".to_string())
        });
        let _ok = crate::shutdown_guard::register_durable_sync_hook(|_| Ok(()));
        let report =
            crate::shutdown_guard::flush_for_shutdown_with_deadline(Duration::from_millis(120));
        assert!(!report.all_durable());
        assert!(report.lock_timeouts >= 1, "{report:?}");
        assert!(report.sync_failures >= 1, "{report:?}");
        assert!(report.flushed_ok >= 1, "{report:?}");
        assert!(crate::shutdown_guard::has_unresolved_flush_failure());
        crate::shutdown_guard::cancel_shutdown_state();
    }
}
