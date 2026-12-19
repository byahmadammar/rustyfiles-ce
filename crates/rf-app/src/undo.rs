//! Undo (Ctrl+Z) and redo (Ctrl+Y) for operations done in rustyfiles. The shell's own undo
//! stack is not scriptable, so we record what each operation did and run the inverse.
//!
//! Checkpoint A-v2 Hardening:
//! - **A08 (Content- & Identity-Verified Copy Undo):** Every file and directory created by a `Copy`
//!   is stamped at commit time with `(NodeIdentity, byte_len, mtime_100ns, SHA-256)`. On Undo, each
//!   file is re-opened with `FILE_FLAG_OPEN_REPARSE_POINT` and re-hashed; any replaced, edited
//!   (including identical-length byte edits), or newly populated directory is preserved on disk
//!   and surfaced in a bilingual EN/AR notice.
//! - **A07 (Post-Success Undo/Redo Stack Ordering):** Inverse operations are pushed onto the
//!   opposite `REDO` / `STACK` ONLY after the operation finishes successfully (`Ok(true)`).

use crate::t;
use std::io::Read;
use std::path::{Path, PathBuf};

use gpui_kit::*;
use parking_lot::Mutex;
use rf_win::fileops::Transfer;
use sha2::{Digest, Sha256};

/// Identity and cryptographic content fingerprint captured when a `Copy` operation commits.
/// Built exclusively from worker-emitted [`rf_win::fileops::CommittedCopyArtifact`] records —
/// NEVER from post-copy recursive directory scans (A08).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopiedItemStamp {
    pub op_id: u64,
    pub dst: PathBuf,
    pub is_dir: bool,
    pub volume_serial: u32,
    pub file_index_high: u32,
    pub file_index_low: u32,
    pub byte_len: u64,
    pub mtime_100ns: u64,
    pub sha256: Option<[u8; 32]>,
    pub overwrote_existing: bool,
}

/// Converts exact publication-time copy worker artifacts into [`CopiedItemStamp`] entries.
pub fn stamps_from_artifacts(
    artifacts: &[rf_win::fileops::CommittedCopyArtifact],
) -> Vec<CopiedItemStamp> {
    artifacts
        .iter()
        .map(|a| match a {
            rf_win::fileops::CommittedCopyArtifact::File {
                op_id,
                dst,
                volume_serial,
                file_index_high,
                file_index_low,
                byte_len,
                mtime_100ns,
                sha256,
                overwrote_existing,
                ..
            } => CopiedItemStamp {
                op_id: *op_id,
                dst: dst.clone(),
                is_dir: false,
                volume_serial: *volume_serial,
                file_index_high: *file_index_high,
                file_index_low: *file_index_low,
                byte_len: *byte_len,
                mtime_100ns: *mtime_100ns,
                sha256: *sha256,
                overwrote_existing: *overwrote_existing,
            },
            rf_win::fileops::CommittedCopyArtifact::CreatedDir {
                op_id,
                dst,
                volume_serial,
                file_index_high,
                file_index_low,
            } => CopiedItemStamp {
                op_id: *op_id,
                dst: dst.clone(),
                is_dir: true,
                volume_serial: *volume_serial,
                file_index_high: *file_index_high,
                file_index_low: *file_index_low,
                byte_len: 0,
                mtime_100ns: 0,
                sha256: None,
                overwrote_existing: false,
            },
        })
        .collect()
}

/// Result of verifying copied destination items prior to recycling them during Copy Undo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyUndoPlan {
    pub recycle_files: Vec<PathBuf>,
    pub candidate_dirs_bottom_up: Vec<(PathBuf, (u32, u32, u32))>,
    pub skipped_modified: Vec<PathBuf>,
}

#[cfg(windows)]
fn open_handle_for_stamp(path: &Path, is_dir: bool) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_DATA_RAW: u32 = 0x0001;
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;
    let mut opts = std::fs::OpenOptions::new();
    let access = if is_dir {
        FILE_READ_ATTRIBUTES_RAW
    } else {
        FILE_READ_DATA_RAW | FILE_READ_ATTRIBUTES_RAW
    };
    let flags = if is_dir {
        FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW
    } else {
        FILE_FLAG_OPEN_REPARSE_POINT_RAW
    };
    opts.access_mode(access)
        .share_mode(1 | 2 | 4)
        .custom_flags(flags)
        .open(path)
}

#[cfg(windows)]
fn file_info_and_optional_hash(
    file: &mut std::fs::File,
    expect_dir: bool,
    hash_content: bool,
) -> std::io::Result<((u32, u32, u32), u64, u64, [u8; 32])> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|e| std::io::Error::other(format!("GetFileInformationByHandle failed: {e}")))?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "reparse point rejected",
        ));
    }
    let is_dir = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
    if is_dir != expect_dir {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "entry kind changed",
        ));
    }
    let id = (
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    );
    let byte_len = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    let mtime_100ns = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
        | (info.ftLastWriteTime.dwLowDateTime as u64);
    let digest = if !is_dir && hash_content {
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        hasher.finalize().into()
    } else {
        [0u8; 32]
    };
    Ok((id, byte_len, mtime_100ns, digest))
}

/// Executes a verified, handle-bound Copy Undo over `stamps` with ZERO permanent-delete fallback
/// and ZERO recursive directory deletion (A08). Returns `(recycled_count, preserved_items, remaining_retryable, cancelled)`.
pub(crate) fn execute_verified_copy_undo(
    stamps: &[CopiedItemStamp],
    cancel: &std::sync::atomic::AtomicBool,
    recycle_override: Option<
        &dyn Fn(
            &rf_win::fastrecycle::VerifiedCopyFileSpec,
        ) -> rf_win::fastrecycle::VerifiedRecycleOutcome,
    >,
) -> (usize, Vec<(PathBuf, String)>, Vec<CopiedItemStamp>, bool) {
    let mut file_stamps = Vec::new();
    let mut dir_stamps = Vec::new();
    for s in stamps {
        if s.is_dir {
            dir_stamps.push(s.clone());
        } else {
            file_stamps.push(s.clone());
        }
    }
    dir_stamps.sort_by_key(|s| std::cmp::Reverse(s.dst.components().count()));

    let mut recycled = 0usize;
    let mut preserved: Vec<(PathBuf, String)> = Vec::new();
    let mut retryable: Vec<CopiedItemStamp> = Vec::new();
    let mut cancelled = false;

    for (idx, s) in file_stamps.iter().enumerate() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            cancelled = true;
            retryable.extend_from_slice(&file_stamps[idx..]);
            retryable.extend(dir_stamps.iter().cloned());
            return (recycled, preserved, retryable, cancelled);
        }
        // Overwritten destinations cannot be undone by recycling because the original file is gone.
        if s.overwrote_existing {
            preserved.push((
                s.dst.clone(),
                "overwrote a pre-existing file; preserved because prior contents cannot be restored automatically".to_string(),
            ));
            continue;
        }
        #[cfg(windows)]
        {
            let spec = rf_win::fastrecycle::VerifiedCopyFileSpec {
                dst: s.dst.clone(),
                volume_serial: s.volume_serial,
                file_index_high: s.file_index_high,
                file_index_low: s.file_index_low,
                byte_len: s.byte_len,
                mtime_100ns: s.mtime_100ns,
                sha256: s.sha256,
            };
            let outcome = match recycle_override {
                Some(f) => f(&spec),
                None => rf_win::fastrecycle::recycle_verified_file_handle_bound(&spec),
            };
            match outcome {
                rf_win::fastrecycle::VerifiedRecycleOutcome::Recycled { .. } => recycled += 1,
                rf_win::fastrecycle::VerifiedRecycleOutcome::NotFound => {}
                rf_win::fastrecycle::VerifiedRecycleOutcome::PreservedConflict { path, reason } => {
                    preserved.push((path, reason));
                }
                rf_win::fastrecycle::VerifiedRecycleOutcome::FailedNoFallback { path, reason } => {
                    preserved.push((path, reason));
                    retryable.push(s.clone());
                }
            }
        }
    }

    for d in &dir_stamps {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            cancelled = true;
            retryable.push(d.clone());
            continue;
        }
        #[cfg(windows)]
        match rf_win::fastrecycle::remove_verified_empty_dir_handle_bound(
            &d.dst,
            (d.volume_serial, d.file_index_high, d.file_index_low),
        ) {
            rf_win::fastrecycle::VerifiedDirRemovalOutcome::Removed
            | rf_win::fastrecycle::VerifiedDirRemovalOutcome::NotFound => {}
            rf_win::fastrecycle::VerifiedDirRemovalOutcome::NotEmptyPreserved => {
                preserved.push((
                    d.dst.clone(),
                    "directory is not empty (contains unrelated or preserved files)".to_string(),
                ));
            }
            rf_win::fastrecycle::VerifiedDirRemovalOutcome::ConflictPreserved(reason) => {
                preserved.push((d.dst.clone(), reason));
            }
            rf_win::fastrecycle::VerifiedDirRemovalOutcome::Failed(reason) => {
                preserved.push((d.dst.clone(), reason));
                retryable.push(d.clone());
            }
        }
    }
    (recycled, preserved, retryable, cancelled)
}

/// Pure helper retained for unit tests that validate identity/size/mtime/SHA-256 partitioning.
#[cfg(test)]
pub fn partition_verified_copy_undo(stamps: &[CopiedItemStamp]) -> CopyUndoPlan {
    let mut plan = CopyUndoPlan::default();
    for s in stamps {
        if s.is_dir {
            plan.candidate_dirs_bottom_up.push((
                s.dst.clone(),
                (s.volume_serial, s.file_index_high, s.file_index_low),
            ));
            continue;
        }
        if s.overwrote_existing {
            plan.skipped_modified.push(s.dst.clone());
            continue;
        }
        #[cfg(windows)]
        {
            let mut f = match open_handle_for_stamp(&s.dst, false) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    plan.skipped_modified.push(s.dst.clone());
                    continue;
                }
            };
            match file_info_and_optional_hash(&mut f, false, s.sha256.is_some()) {
                Ok((id, byte_len, mtime_100ns, sha256))
                    if id == (s.volume_serial, s.file_index_high, s.file_index_low)
                        && byte_len == s.byte_len
                        && mtime_100ns == s.mtime_100ns
                        && s.sha256.is_none_or(|exp| exp == sha256) =>
                {
                    plan.recycle_files.push(s.dst.clone());
                }
                _ => {
                    plan.skipped_modified.push(s.dst.clone());
                }
            }
        }
    }
    // Deepest directories first so child files/dirs are removed before parent emptiness is checked.
    plan.candidate_dirs_bottom_up
        .sort_by_key(|(p, _)| std::cmp::Reverse(p.components().count()));
    plan
}

#[cfg(test)]
fn stamp_path_recursive(path: &Path, out: &mut Vec<CopiedItemStamp>) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    let is_dir = meta.is_dir();
    let mut handle = open_handle_for_stamp(path, is_dir)?;
    let ((volume_serial, file_index_high, file_index_low), byte_len, mtime_100ns, sha256) =
        file_info_and_optional_hash(&mut handle, is_dir, !is_dir)?;
    out.push(CopiedItemStamp {
        op_id: 0,
        dst: path.to_path_buf(),
        is_dir,
        volume_serial,
        file_index_high,
        file_index_low,
        byte_len,
        mtime_100ns,
        sha256: (!is_dir).then_some(sha256),
        overwrote_existing: false,
    });
    if is_dir {
        for entry in std::fs::read_dir(path)? {
            let e = entry?;
            stamp_path_recursive(&e.path(), out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub fn stamp_copied_pairs(pairs: &[(PathBuf, PathBuf)]) -> Vec<CopiedItemStamp> {
    let mut stamps = Vec::new();
    #[cfg(windows)]
    for (_, dst) in pairs {
        if let Err(e) = stamp_path_recursive(dst, &mut stamps) {
            log::warn!("undo stamp '{}': {e}", dst.display());
        }
    }
    #[cfg(not(windows))]
    let _ = pairs;
    stamps
}

/// After verified files have been recycled, selects copied directories that still match their
/// stamped `NodeIdentity`, are not reparse points, and are genuinely empty (`0` remaining children).
pub fn filter_empty_verified_dirs(
    dirs_bottom_up: &[(PathBuf, (u32, u32, u32))],
    skipped_modified: &mut Vec<PathBuf>,
) -> Vec<PathBuf> {
    let mut safe_dirs = Vec::new();
    for (dir, expected_id) in dirs_bottom_up {
        #[cfg(windows)]
        {
            let mut f = match open_handle_for_stamp(dir, true) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    skipped_modified.push(dir.clone());
                    continue;
                }
            };
            let Ok((actual_id, _, _, _)) = file_info_and_optional_hash(&mut f, true, false) else {
                skipped_modified.push(dir.clone());
                continue;
            };
            if actual_id != *expected_id {
                skipped_modified.push(dir.clone());
                continue;
            }
            match std::fs::read_dir(dir) {
                Ok(mut rd) => match rd.next() {
                    None => safe_dirs.push(dir.clone()),
                    Some(_) => skipped_modified.push(dir.clone()),
                },
                Err(_) => skipped_modified.push(dir.clone()),
            }
        }
    }
    safe_dirs
}

/// Formats bilingual EN/AR notice explaining how many modified/new items were preserved during Undo.
pub fn copy_undo_skipped_notice(skipped: &[PathBuf], is_rtl: bool) -> String {
    let n = skipped.len();
    let sample: Vec<String> = skipped
        .iter()
        .take(5)
        .map(|p| {
            p.file_name()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        })
        .collect();
    if is_rtl {
        format!(
            "تم الحفاظ على {n} عنصر(عناصر) لأنه تم تعديلها أو استبدالها أو إضافة ملفات جديدة بداخلها بعد النسخ:\n• {}",
            sample.join("\n• ")
        )
    } else {
        format!(
            "Preserved {n} item(s) during Copy Undo because they were modified, replaced, or gained new children after copying:\n• {}",
            sample.join("\n• ")
        )
    }
}

#[derive(Debug, Clone)]
pub enum UndoOp {
    Renamed {
        from: PathBuf,
        to: PathBuf,
    },
    /// Atomic two-phase batch rename (all pairs undone/redone in one swap-safe Ctrl+Z / Ctrl+Y).
    BatchRenamed {
        dir: PathBuf,
        pairs: Vec<(String, String)>,
    },
    Created {
        path: PathBuf,
    },
    /// Several items made by one command (the shortcuts of "Paste shortcut" or "Create shortcut"): one Ctrl+Z takes them all away.
    CreatedAll {
        paths: Vec<PathBuf>,
    },
    /// Verified copy operation stamped with identity + SHA-256 content hashes (Codex A08).
    Copied {
        pairs: Vec<(PathBuf, PathBuf)>,
        stamps: Vec<CopiedItemStamp>,
    },
    /// (source, result) pairs reported by the shell (used for `Transfer::Move`).
    Transferred {
        kind: Transfer,
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    /// (original path, path inside the Recycle Bin)
    Recycled {
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    /// "Flatten folder" on `dir`.
    Flattened {
        dir: PathBuf,
        rec: crate::ops::Flattened,
    },
    /// One run of the folder organizer (all its moves, renames and recycled files).
    Organized {
        rec: crate::organizer::Record,
    },
}

static STACK: Mutex<Vec<UndoOp>> = Mutex::new(Vec::new());
static REDO: Mutex<Vec<UndoOp>> = Mutex::new(Vec::new());
const MAX: usize = 50;

/// Records a new user operation (a new operation drops whatever could be redone).
pub fn push(op: UndoOp) {
    REDO.lock().clear();
    let mut s = STACK.lock();
    s.push(op);
    if s.len() > MAX {
        s.remove(0);
    }
}

/// Pure testable helper (Codex A07): pushes `op` to `target` stack ONLY when `succeeded == true`.
fn commit_transition(target: &Mutex<Vec<UndoOp>>, op: UndoOp, succeeded: bool) {
    if succeeded {
        let mut s = target.lock();
        s.push(op);
        if s.len() > MAX {
            s.remove(0);
        }
    }
}

/// Aggregates async completion outcomes across multi-group Undo/Redo operations (A07).
/// Only pushes the inverse operation to `target_opposite` when ALL groups finished with `ok == true`.
/// On partial failure or cancellation, preserves the retryable operation on `target_retry` and
/// does NOT push an inaccurate inverse entry.
struct GroupOutcomeAggregator {
    remaining: usize,
    all_ok: bool,
    op: Option<UndoOp>,
    target_opposite: &'static Mutex<Vec<UndoOp>>,
    target_retry: &'static Mutex<Vec<UndoOp>>,
}

impl GroupOutcomeAggregator {
    fn new(
        group_count: usize,
        op: UndoOp,
        target_opposite: &'static Mutex<Vec<UndoOp>>,
        target_retry: &'static Mutex<Vec<UndoOp>>,
    ) -> std::sync::Arc<Mutex<Self>> {
        std::sync::Arc::new(Mutex::new(Self {
            remaining: group_count,
            all_ok: true,
            op: Some(op),
            target_opposite,
            target_retry,
        }))
    }

    fn finish_one(agg: &std::sync::Arc<Mutex<Self>>, ok: bool) {
        let mut g = agg.lock();
        if !ok {
            g.all_ok = false;
        }
        if g.remaining == 0 {
            return;
        }
        g.remaining -= 1;
        if g.remaining == 0 {
            if let Some(op) = g.op.take() {
                if g.all_ok {
                    commit_transition(g.target_opposite, op, true);
                } else {
                    commit_transition(g.target_retry, op, true);
                }
            }
        }
    }
}

/// A short name for what an operation did, for a menu entry that says what it would undo ("Geri al: Silme").
fn label(op: &UndoOp) -> &'static str {
    match op {
        UndoOp::Renamed { .. } | UndoOp::BatchRenamed { .. } => t!("Yeniden adlandırma"),
        UndoOp::Created { .. } | UndoOp::CreatedAll { .. } => t!("Oluşturma"),
        UndoOp::Copied { .. }
        | UndoOp::Transferred {
            kind: Transfer::Copy,
            ..
        } => t!("Kopyalama"),
        UndoOp::Transferred {
            kind: Transfer::Move,
            ..
        } => t!("Taşıma"),
        UndoOp::Recycled { .. } => t!("Silme"),
        UndoOp::Flattened { .. } => t!("Klasörü düzleştirme"),
        UndoOp::Organized { .. } => t!("Düzenleme"),
    }
}

/// What Ctrl+Z would undo now and what Ctrl+Y would redo (`None`: nothing).
pub fn next_labels() -> (Option<&'static str>, Option<&'static str>) {
    (
        STACK.lock().last().map(label),
        REDO.lock().last().map(label),
    )
}

/// Reverses the most recent operation (in the background, through the Status Center).
pub fn undo(cx: &mut App) {
    let Some(op) = STACK.lock().pop() else { return };
    undo_op(op, cx);
}

/// Whether the most recent operation is a copy, move or recycle that made `path` (a copy or
/// move's new item, or the item's place in the Recycle Bin).
pub fn last_made(path: &std::path::Path) -> bool {
    top_made(&STACK.lock(), path)
}

fn top_made(stack: &[UndoOp], path: &std::path::Path) -> bool {
    match stack.last() {
        Some(
            UndoOp::Copied { pairs, .. }
            | UndoOp::Transferred { pairs, .. }
            | UndoOp::Recycled { pairs },
        ) => pairs.iter().any(|(_, made)| made == path),
        _ => false,
    }
}

/// Takes one folder organizer run off the undo stack (the "Geri al" button of its Status Center row
/// undoes it itself) and keeps it for Ctrl+Y.
pub fn forget_organized(token: u64) -> bool {
    let op = {
        let mut s = STACK.lock();
        let at = s
            .iter()
            .rposition(|op| matches!(op, UndoOp::Organized { rec } if rec.token == token));
        at.map(|i| s.remove(i))
    };
    match op {
        Some(op) => {
            REDO.lock().push(op);
            true
        }
        None => false,
    }
}

fn undo_op(op: UndoOp, cx: &mut App) {
    let redo_candidate =
        (!matches!(op, UndoOp::Created { .. } | UndoOp::CreatedAll { .. })).then(|| op.clone());
    let push_redo_if_ok = move |ok: bool| {
        if let Some(ref c) = redo_candidate {
            commit_transition(&REDO, c.clone(), ok);
        }
    };
    match op {
        UndoOp::Renamed { from, to } => {
            let name = from
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            crate::status_center::start_with(
                cx,
                format!("{} {name}", t!("Geri alınıyor: yeniden adlandırma →")),
                move |_| rf_win::fileops::rename(&to, &name),
                Some(Box::new(move |ok, _| push_redo_if_ok(ok))),
            );
        }
        UndoOp::BatchRenamed { dir, pairs } => {
            let inv: Vec<(String, String)> = pairs.into_iter().map(|(o, n)| (n, o)).collect();
            let count = inv.len();
            crate::status_center::start_with(
                cx,
                format!(
                    "{} ({count})",
                    t!("Geri alınıyor: toplu yeniden adlandırma")
                ),
                move |_| {
                    let errs = crate::bulk_rename::run_plan_without_undo(&dir, &inv);
                    anyhow::ensure!(errs.is_empty(), "{}", errs.join("\n"));
                    Ok(true)
                },
                Some(Box::new(move |ok, _| push_redo_if_ok(ok))),
            );
        }
        UndoOp::Created { path } => {
            let retry_op = UndoOp::Created { path: path.clone() };
            crate::status_center::delete_ex_with_done(
                cx,
                vec![path],
                false,
                false,
                Some(Box::new(move |ok, _| {
                    if !ok {
                        commit_transition(&STACK, retry_op.clone(), true);
                    }
                })),
            );
        }
        UndoOp::CreatedAll { paths } => {
            let retry_op = UndoOp::CreatedAll {
                paths: paths.clone(),
            };
            crate::status_center::delete_ex_with_done(
                cx,
                paths,
                false,
                false,
                Some(Box::new(move |ok, _| {
                    if !ok {
                        commit_transition(&STACK, retry_op.clone(), true);
                    }
                })),
            );
        }
        UndoOp::Copied { pairs, stamps } => {
            let skipped_slot = std::sync::Arc::new(Mutex::new(Vec::<PathBuf>::new()));
            let skipped_ui = skipped_slot.clone();
            let title = format!(
                "{} {}",
                t!("Geri alınıyor: kopyalama"),
                crate::i18n::items(stamps.len())
            );
            crate::status_center::start_with(
                cx,
                title,
                move |t| {
                    let (_recycled, preserved, retryable, cancelled) =
                        execute_verified_copy_undo(&stamps, &t.cancel, None);
                    if !retryable.is_empty() {
                        // Preserve retryable Undo state for unrecycled/cancelled items (A08).
                        commit_transition(
                            &STACK,
                            UndoOp::Copied {
                                pairs: pairs.clone(),
                                stamps: retryable,
                            },
                            true,
                        );
                    }
                    let ok = !cancelled && preserved.is_empty();
                    let err_summary = if !preserved.is_empty() {
                        Some(
                            preserved
                                .iter()
                                .take(5)
                                .map(|(p, r)| format!("{}: {r}", p.display()))
                                .collect::<Vec<_>>()
                                .join("; "),
                        )
                    } else {
                        None
                    };
                    *skipped_slot.lock() = preserved.into_iter().map(|(p, _)| p).collect();
                    if cancelled {
                        Ok(false)
                    } else if let Some(msg) = err_summary {
                        Err(anyhow::anyhow!("{msg}"))
                    } else {
                        Ok(ok)
                    }
                },
                Some(Box::new(move |ok, cx| {
                    let skipped = std::mem::take(&mut *skipped_ui.lock());
                    if !skipped.is_empty() {
                        let msg =
                            copy_undo_skipped_notice(&skipped, crate::i18n::active().is_rtl());
                        if let Some(w) =
                            cx.active_window().or_else(|| cx.windows().first().copied())
                        {
                            let _ = w.update(cx, |_, window, cx| {
                                crate::prompt::notice(
                                    t!("Geri alma uyarısı").to_string(),
                                    msg,
                                    window,
                                    cx,
                                );
                            });
                        }
                    }
                    // Only push Redo if ALL items succeeded cleanly (no cancels, conflicts, or failures).
                    push_redo_if_ok(ok);
                    cx.refresh_windows();
                })),
            );
        }
        UndoOp::Transferred {
            kind: Transfer::Copy,
            pairs,
        } => {
            // Fallback for any legacy unstamped Copy entry: refuse blind deletion without identity stamps.
            let msg = if crate::i18n::active().is_rtl() {
                format!(
                    "تم تخطي التراجع التلقائي عن {} عنصر لأن بصمات التحقق غير متوفرة لحماية ملفاتك.",
                    pairs.len()
                )
            } else {
                format!(
                    "Skipped automatic Copy Undo for {} item(s) because identity/SHA-256 verification stamps were unavailable.",
                    pairs.len()
                )
            };
            if let Some(w) = cx.active_window().or_else(|| cx.windows().first().copied()) {
                let _ = w.update(cx, |_, window, cx| {
                    crate::prompt::notice(t!("Geri alma uyarısı").to_string(), msg, window, cx);
                });
            }
        }
        UndoOp::Transferred {
            kind: Transfer::Move,
            pairs,
        } => {
            let full_op = UndoOp::Transferred {
                kind: Transfer::Move,
                pairs: pairs.clone(),
            };
            let mut groups: std::collections::BTreeMap<PathBuf, Vec<(PathBuf, PathBuf)>> =
                Default::default();
            for (src, dst) in pairs {
                if let Some(parent) = src.parent() {
                    groups
                        .entry(parent.to_path_buf())
                        .or_default()
                        .push((src, dst));
                }
            }
            if groups.is_empty() {
                return;
            }
            let agg = GroupOutcomeAggregator::new(groups.len(), full_op, &REDO, &STACK);
            for (dir, group) in groups {
                let agg_cb = agg.clone();
                crate::status_center::undo_move_group_with_done(
                    cx,
                    dir,
                    group,
                    Some(Box::new(move |ok, _| {
                        GroupOutcomeAggregator::finish_one(&agg_cb, ok);
                    })),
                );
            }
        }
        UndoOp::Recycled { pairs } => {
            let n = pairs.len();
            crate::status_center::start_with(
                cx,
                format!(
                    "{} {}",
                    t!("Geri dönüşüm kutusundan geri yükleniyor:"),
                    crate::i18n::items(n)
                ),
                move |t| {
                    let cancel = t.cancel.clone();
                    let r = rf_win::recycle::restore_moved(&pairs, &|| {
                        cancel.load(std::sync::atomic::Ordering::Relaxed)
                    });
                    if !r.taken.is_empty() {
                        let wanted: Vec<String> = r
                            .taken
                            .iter()
                            .map(|(_, bin)| bin.to_string_lossy().into_owned())
                            .collect();
                        let items = rf_win::recycle::items_by_keys(&wanted)?;
                        anyhow::ensure!(
                            items.len() == wanted.len(),
                            t!("öğeler geri dönüşüm kutusunda bulunamadı")
                        );
                        rf_win::recycle::restore(&items)?;
                    }
                    anyhow::ensure!(
                        r.done > 0 || !r.taken.is_empty() || r.gone == 0,
                        t!("öğeler geri dönüşüm kutusunda bulunamadı")
                    );
                    Ok(true)
                },
                Some(Box::new(move |ok, _| push_redo_if_ok(ok))),
            );
        }
        UndoOp::Flattened { dir, rec } => {
            let name = rf_core::history::display_name(&dir);
            crate::status_center::start_with(
                cx,
                format!("{} {name}", t!("Geri alınıyor: düzleştirme →")),
                move |_| crate::ops::unflatten(&rec),
                Some(Box::new(move |ok, _| push_redo_if_ok(ok))),
            );
        }
        UndoOp::Organized { rec } => {
            let redo_op = UndoOp::Organized { rec: rec.clone() };
            let stack_retry = redo_op.clone();
            crate::organizer::undo_run(
                rec,
                Some(Box::new(move |ok, _| {
                    if ok {
                        commit_transition(&REDO, redo_op.clone(), true);
                    } else {
                        commit_transition(&STACK, stack_retry.clone(), true);
                    }
                })),
                cx,
            );
        }
    }
}

/// Repeats the last undone operation.
pub fn redo(cx: &mut App) {
    let Some(op) = REDO.lock().pop() else { return };
    let stack_candidate = op.clone();
    let push_stack_if_ok = move |ok: bool| {
        commit_transition(&STACK, stack_candidate.clone(), ok);
    };
    match op {
        UndoOp::Renamed { from, to } => {
            let name = to
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            crate::status_center::start_with(
                cx,
                format!("{} {name}", t!("Yineleniyor: yeniden adlandırma →")),
                move |_| rf_win::fileops::rename(&from, &name),
                Some(Box::new(move |ok, _| push_stack_if_ok(ok))),
            );
        }
        UndoOp::BatchRenamed { dir, pairs } => {
            let count = pairs.len();
            crate::status_center::start_with(
                cx,
                format!("{} ({count})", t!("Yineleniyor: toplu yeniden adlandırma")),
                move |_| {
                    let errs = crate::bulk_rename::run_plan_without_undo(&dir, &pairs);
                    anyhow::ensure!(errs.is_empty(), "{}", errs.join("\n"));
                    Ok(true)
                },
                Some(Box::new(move |ok, _| push_stack_if_ok(ok))),
            );
        }
        UndoOp::Created { .. } | UndoOp::CreatedAll { .. } => {}
        UndoOp::Copied { pairs, stamps: _ } => {
            // `transfer_ex_with_done(..., record = true, ...)` records fresh `UndoOp::Copied`
            // stamps for the newly created files onto `STACK` automatically! Do NOT push stale
            // recycled-file `stamps` onto `STACK`; only re-queue on `REDO` if any group fails.
            let retry_op = UndoOp::Copied {
                pairs: pairs.clone(),
                stamps: Vec::new(),
            };
            let mut groups: std::collections::BTreeMap<PathBuf, Vec<PathBuf>> = Default::default();
            for (src, dst) in pairs {
                if let Some(parent) = dst.parent() {
                    groups.entry(parent.to_path_buf()).or_default().push(src);
                }
            }
            if groups.is_empty() {
                return;
            }
            let agg = std::sync::Arc::new(Mutex::new((groups.len(), true, Some(retry_op))));
            for (dir, items) in groups {
                let agg_cb = agg.clone();
                crate::status_center::transfer_ex_with_done(
                    cx,
                    Transfer::Copy,
                    items,
                    dir,
                    true,
                    Some(Box::new(move |ok, _| {
                        let mut g = agg_cb.lock();
                        if !ok {
                            g.1 = false;
                        }
                        g.0 = g.0.saturating_sub(1);
                        if g.0 == 0
                            && !g.1
                            && let Some(op) = g.2.take()
                        {
                            commit_transition(&REDO, op, true);
                        }
                    })),
                );
            }
        }
        UndoOp::Transferred { kind, pairs } => {
            let full_op = UndoOp::Transferred {
                kind,
                pairs: pairs.clone(),
            };
            let mut groups: std::collections::BTreeMap<PathBuf, Vec<PathBuf>> = Default::default();
            for (src, dst) in pairs {
                if let Some(parent) = dst.parent() {
                    groups.entry(parent.to_path_buf()).or_default().push(src);
                }
            }
            if groups.is_empty() {
                return;
            }
            let agg = GroupOutcomeAggregator::new(groups.len(), full_op, &STACK, &REDO);
            for (dir, items) in groups {
                let agg_cb = agg.clone();
                crate::status_center::transfer_ex_with_done(
                    cx,
                    kind,
                    items,
                    dir,
                    false,
                    Some(Box::new(move |ok, _| {
                        GroupOutcomeAggregator::finish_one(&agg_cb, ok);
                    })),
                );
            }
        }
        UndoOp::Recycled { pairs } => {
            let full_op = UndoOp::Recycled {
                pairs: pairs.clone(),
            };
            let retry_op = full_op.clone();
            crate::status_center::delete_ex_with_done(
                cx,
                pairs.into_iter().map(|(orig, _)| orig).collect(),
                false,
                false,
                Some(Box::new(move |ok, _| {
                    if ok {
                        commit_transition(&STACK, full_op.clone(), true);
                    } else {
                        commit_transition(&REDO, retry_op.clone(), true);
                    }
                })),
            );
        }
        UndoOp::Flattened { dir, rec } => {
            let name = rf_core::history::display_name(&dir);
            crate::status_center::start_with(
                cx,
                format!("{} {name}", t!("Yineleniyor: düzleştirme →")),
                move |_| crate::ops::reflatten(&rec),
                Some(Box::new(move |ok, _| push_stack_if_ok(ok))),
            );
        }
        UndoOp::Organized { rec } => {
            let stack_op = UndoOp::Organized { rec: rec.clone() };
            let redo_retry = stack_op.clone();
            crate::organizer::redo_run_with_done(
                rec,
                Some(Box::new(move |ok, _| {
                    if ok {
                        commit_transition(&STACK, stack_op.clone(), true);
                    } else {
                        commit_transition(&REDO, redo_retry.clone(), true);
                    }
                })),
                cx,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Mutex, PathBuf, Transfer, UndoOp, commit_transition, filter_empty_verified_dirs,
        partition_verified_copy_undo, stamp_copied_pairs, top_made,
    };

    #[test]
    fn the_undo_button_of_a_card_needs_its_own_record_on_top_of_the_stack() {
        let made = PathBuf::from(r"C:\rf-test-card\made.bin");
        let copy = UndoOp::Copied {
            pairs: vec![(PathBuf::from(r"C:\rf-test-card\src.bin"), made.clone())],
            stamps: Vec::new(),
        };
        let bin = UndoOp::Recycled {
            pairs: vec![(
                PathBuf::from(r"C:\rf-test-card\gone.bin"),
                PathBuf::from(r"C:\$Recycle.Bin\S-1\$R123.bin"),
            )],
        };
        assert!(!top_made(&[], &made), "an empty stack");
        assert!(top_made(&[copy.clone()], &made));
        assert!(!top_made(
            &[copy.clone()],
            std::path::Path::new(r"C:\rf-test-card\src.bin")
        ));
        assert!(top_made(
            std::slice::from_ref(&bin),
            std::path::Path::new(r"C:\$Recycle.Bin\S-1\$R123.bin")
        ));
        assert!(!top_made(
            &[
                copy.clone(),
                UndoOp::Created {
                    path: PathBuf::from(r"C:\rf-test-card\other")
                }
            ],
            &made
        ));
        assert!(top_made(&[bin, copy], &made));
    }

    #[test]
    fn a07_failed_transition_does_not_push_inverse_op() {
        let stack = Mutex::new(Vec::new());
        let op = UndoOp::Renamed {
            from: PathBuf::from("a"),
            to: PathBuf::from("b"),
        };
        commit_transition(&stack, op.clone(), false);
        assert!(
            stack.lock().is_empty(),
            "failed undo/redo must NOT push inverse op"
        );
        commit_transition(&stack, op, true);
        assert_eq!(stack.lock().len(), 1);
    }

    #[test]
    fn a08_copy_undo_preserves_replaced_same_length_edited_and_populated_folder() {
        let root = std::env::temp_dir().join(format!("rf-undo-a08-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("copied_dir");
        std::fs::create_dir_all(&dir).unwrap();

        let untouched = root.join("untouched.txt");
        let replaced = root.join("replaced.txt");
        let edited = root.join("edited_same_len.txt");
        let child_orig = dir.join("child.txt");
        std::fs::write(&untouched, b"KEEP-ME-EXACT").unwrap();
        std::fs::write(&replaced, b"IDENTICAL-BYTES").unwrap();
        std::fs::write(&edited, b"12345678").unwrap();
        std::fs::write(&child_orig, b"CHILD-OK").unwrap();

        let stamps = stamp_copied_pairs(&[
            (root.join("src1"), untouched.clone()),
            (root.join("src2"), replaced.clone()),
            (root.join("src3"), edited.clone()),
            (root.join("src_dir"), dir.clone()),
        ]);

        // 1. Replace `replaced.txt` with a brand-new inode having identical bytes.
        std::fs::remove_file(&replaced).unwrap();
        std::fs::write(&replaced, b"IDENTICAL-BYTES").unwrap();

        // 2. Edit `edited_same_len.txt` in-place with identical 8-byte length AND restored mtime!
        let orig_mtime = std::fs::metadata(&edited).unwrap().modified().unwrap();
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&edited)
            .unwrap();
        use std::io::Write;
        (&f).write_all(b"12345679").unwrap();
        let _ = f.set_modified(orig_mtime);
        drop(f);

        // 3. Add a new unrecorded child inside `copied_dir`.
        let new_child = dir.join("user_added_note.txt");
        std::fs::write(&new_child, b"NEW WORK").unwrap();

        let mut plan = partition_verified_copy_undo(&stamps);
        assert!(
            plan.recycle_files.contains(&untouched),
            "untouched file should be recycled"
        );
        assert!(
            plan.recycle_files.contains(&child_orig),
            "untouched child file should be recycled"
        );
        assert!(
            plan.skipped_modified.contains(&replaced),
            "replaced inode must be preserved"
        );
        assert!(
            plan.skipped_modified.contains(&edited),
            "same-length edited file must be preserved via SHA-256"
        );

        // Simulate recycling only the verified child file:
        std::fs::remove_file(&child_orig).unwrap();
        let safe_dirs =
            filter_empty_verified_dirs(&plan.candidate_dirs_bottom_up, &mut plan.skipped_modified);
        assert!(
            safe_dirs.is_empty(),
            "dir with new child must NOT be removed"
        );
        assert!(plan.skipped_modified.contains(&dir));
        assert!(new_child.is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn move_pair_label_uses_move() {
        let mv = UndoOp::Transferred {
            kind: Transfer::Move,
            pairs: vec![(PathBuf::from("a"), PathBuf::from("b"))],
        };
        assert_eq!(super::label(&mv), super::t!("Taşıma"));
    }
}

#[cfg(test)]
mod a07_a08_v3_tests {
    use super::*;
    use core::prelude::v1::test;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn a07_v3_multi_group_aggregator_preserves_retryable_on_second_group_failure() {
        let opp = Mutex::new(Vec::new());
        let retry = Mutex::new(Vec::new());
        // Leak static test stacks cleanly for one-shot unit test verification.
        let opp_s: &'static Mutex<Vec<UndoOp>> = Box::leak(Box::new(opp));
        let retry_s: &'static Mutex<Vec<UndoOp>> = Box::leak(Box::new(retry));
        let op = UndoOp::Transferred {
            kind: Transfer::Move,
            pairs: vec![
                (PathBuf::from(r"C:\a\1.txt"), PathBuf::from(r"C:\b\1.txt")),
                (PathBuf::from(r"C:\c\2.txt"), PathBuf::from(r"C:\d\2.txt")),
            ],
        };
        let agg = GroupOutcomeAggregator::new(2, op, opp_s, retry_s);
        GroupOutcomeAggregator::finish_one(&agg, true);
        assert!(opp_s.lock().is_empty() && retry_s.lock().is_empty());
        GroupOutcomeAggregator::finish_one(&agg, false);
        assert!(
            opp_s.lock().is_empty(),
            "partial failure must NEVER push bogus Redo"
        );
        assert_eq!(
            retry_s.lock().len(),
            1,
            "partial failure must preserve retryable state"
        );
    }

    #[test]
    fn a08_v3_exact_ownership_no_permanent_fallback_cancel_lock_and_large_batch() {
        let root = std::env::temp_dir().join(format!("rf-a08-v3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("dst");
        let bin = root.join("syn_bin");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&bin).unwrap();

        let make_art = |p: &Path, overwrote: bool| -> rf_win::fileops::CommittedCopyArtifact {
            let mut f = std::fs::File::open(p).unwrap();
            rf_win::fileops::capture_file_artifact_from_handle(
                42,
                root.join("src"),
                p.to_path_buf(),
                &mut f,
                None,
                overwrote,
            )
            .unwrap()
        };

        let owned = dir.join("owned.txt");
        let overwritten = dir.join("overwritten.txt");
        let locked = dir.join("locked.txt");
        let same_size_mtime = dir.join("same_size_mtime.txt");
        let unrelated_added = dir.join("user_concurrent.txt");
        let replaced = dir.join("replaced.txt");
        for (p, b) in [
            (&owned, b"OWNED-DATA" as &[u8]),
            (&overwritten, b"OVERWRITTEN"),
            (&locked, b"LOCKED-FILE"),
            (&same_size_mtime, b"ABCDEFGH"),
            (&unrelated_added, b"USER-WORK-NEVER-TOUCH"),
            (&replaced, b"ORIGINAL-BYTES"),
        ] {
            std::fs::write(p, b).unwrap();
        }
        let dir_id = rf_win::fastdelete::dir_identity(&dir).unwrap();
        let artifacts = vec![
            make_art(&owned, false),
            make_art(&overwritten, true),
            make_art(&locked, false),
            make_art(&same_size_mtime, false),
            make_art(&replaced, false),
            // Pre-existing directory is NOT included in artifacts; only `owned_dir` below is.
            rf_win::fileops::CommittedCopyArtifact::CreatedDir {
                op_id: 42,
                dst: dir.clone(),
                volume_serial: dir_id.0,
                file_index_high: dir_id.1,
                file_index_low: dir_id.2,
            },
        ];
        let stamps = stamps_from_artifacts(&artifacts);

        // Mutate same_size_mtime preserving original mtime!
        {
            let mtime = std::fs::metadata(&same_size_mtime)
                .unwrap()
                .modified()
                .unwrap();
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(&same_size_mtime)
                .unwrap();
            use std::io::Write;
            (&f).write_all(b"ABCDEFGI").unwrap();
            let _ = f.set_modified(mtime);
        }
        // Replace `replaced.txt` with new inode having identical bytes.
        std::fs::remove_file(&replaced).unwrap();
        std::fs::write(&replaced, b"ORIGINAL-BYTES").unwrap();

        // Hold exclusive lock on `locked.txt`.
        use std::os::windows::fs::OpenOptionsExt;
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();

        let bin_clone = bin.clone();
        let cancel = AtomicBool::new(false);
        let (recycled, preserved, retryable, was_cancelled) = execute_verified_copy_undo(
            &stamps,
            &cancel,
            Some(&move |spec| {
                rf_win::fastrecycle::recycle_verified_file_to_bin_dir(spec, &bin_clone, false)
            }),
        );
        drop(_lock);

        assert!(!was_cancelled);
        assert_eq!(recycled, 1, "only untouched owned.txt should recycle");
        assert!(!owned.exists());
        assert!(
            unrelated_added.is_file(),
            "unrelated concurrent file untouched"
        );
        assert!(overwritten.is_file(), "overwritten target preserved");
        assert!(locked.is_file(), "locked file preserved");
        assert!(
            same_size_mtime.is_file(),
            "same-size mtime-preserved edit kept"
        );
        assert!(replaced.is_file(), "replaced inode kept");
        assert!(dir.is_dir(), "non-empty dir preserved atomically");
        assert!(
            retryable.iter().any(|s| s.dst == locked),
            "locked failure must remain retryable"
        );
        assert!(preserved.len() >= 4, "{preserved:?}");

        // Recycle operation failure -> ZERO permanent deletion fallback!
        let fail_file = dir.join("fail_recycle.txt");
        std::fs::write(&fail_file, b"MUST-SURVIVE").unwrap();
        let fail_stamps = stamps_from_artifacts(&[make_art(&fail_file, false)]);
        let (r2, p2, retry2, _) = execute_verified_copy_undo(
            &fail_stamps,
            &AtomicBool::new(false),
            Some(
                &|spec| rf_win::fastrecycle::VerifiedRecycleOutcome::FailedNoFallback {
                    path: spec.dst.clone(),
                    reason: "simulated bin failure".into(),
                },
            ),
        );
        assert_eq!(r2, 0);
        assert_eq!(p2.len(), 1);
        assert_eq!(retry2.len(), 1);
        assert!(
            fail_file.is_file(),
            "failed recycle MUST NEVER permanently delete"
        );

        // Cancellation stops immediately and keeps remaining stamps retryable.
        let c1 = dir.join("c1.txt");
        let c2 = dir.join("c2.txt");
        std::fs::write(&c1, b"1").unwrap();
        std::fs::write(&c2, b"2").unwrap();
        let cstamps = stamps_from_artifacts(&[make_art(&c1, false), make_art(&c2, false)]);
        let (rc, _, retryc, canc) =
            execute_verified_copy_undo(&cstamps, &AtomicBool::new(true), None);
        assert!(canc && rc == 0 && retryc.len() == 2);
        assert!(c1.is_file() && c2.is_file());

        // Large synthetic batch (520 files) verifies exact handle-bound ownership.
        let big = root.join("big");
        std::fs::create_dir_all(&big).unwrap();
        let mut big_arts = Vec::with_capacity(520);
        for i in 0..520usize {
            let p = big.join(format!("f{i:04}.dat"));
            std::fs::write(&p, format!("payload-{i}")).unwrap();
            big_arts.push(make_art(&p, false));
        }
        let user_extra = big.join("extra_user_file.dat");
        std::fs::write(&user_extra, b"EXTRA").unwrap();
        let big_stamps = stamps_from_artifacts(&big_arts);
        let bin2 = bin.clone();
        let (rbig, pbig, _, _) = execute_verified_copy_undo(
            &big_stamps,
            &AtomicBool::new(false),
            Some(&move |spec| {
                rf_win::fastrecycle::recycle_verified_file_to_bin_dir(spec, &bin2, false)
            }),
        );
        assert_eq!(rbig, 520, "all 520 owned files recycled: {pbig:?}");
        assert!(
            user_extra.is_file(),
            "extra user file untouched in large batch"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
