//! Our own parallel permanent delete (Shift+Delete). The shell engine removes one file at a
//! time with a lot of bookkeeping per item; deleting the files of a tree in parallel and then
//! the emptied folders (deepest first) is much faster on SSDs.
//!
//! Only for permanent deletes: the recycle bin stays with the shell engine. Links and
//! junctions are removed as links (their targets are never entered). Whatever fails here
//! (in use, access denied, …) is handed to the shell engine at the end, which can retry or
//! ask for elevation.
//!
//! Blocking: call from a worker thread.

use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_DISPOSITION_INFO,
    FileBasicInfo, FileDispositionInfo, GetFileInformationByHandle, SetFileInformationByHandle,
};

use crate::fileops::Tracker;

const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
const FILE_SHARE_READ_ONLY: u32 = 0x0000_0001;
const FILE_LIST_DIRECTORY_RIGHT: u32 = 0x0001;
const FILE_READ_DATA_RIGHT: u32 = 0x0001;
const FILE_READ_ATTRIBUTES_RIGHT: u32 = 0x0080;
const FILE_WRITE_ATTRIBUTES_RIGHT: u32 = 0x0100;
const DELETE_RIGHT: u32 = 0x0001_0000;
const ERROR_DIR_NOT_EMPTY_RAW: i32 = 145;

/// Operation-scoped test callbacks and worker overrides propagated directly into
/// [`remove_verified_items_with_hooks`] worker threads without global or TLS state (`B03-03`, `B04-01`).
#[cfg(test)]
#[derive(Clone, Copy, Default)]
pub(crate) struct CleanupTestHooks<'a> {
    pub worker_threads: Option<usize>,
    /// Fired after stream comparison and immediately BEFORE `FileDispositionInfo(DeleteFile = true)`
    /// freezes `v.src` against new stream creation (`B04-01`), allowing deterministic injection of
    /// pre-freeze stream-inventory drift to verify `DeleteFile = false` rollback and source retention.
    pub on_before_source_disposition_freeze: Option<&'a (dyn Fn(&Path, &Path) + Send + Sync)>,
    /// Fired inside the active frozen commit window (all `src`/`dst` file and named-stream handles
    /// pinned open and `DeleteFile = true` active on `v.src`, right before post-freeze inventory
    /// verification and handle close).
    pub on_file_commit_before_delete: Option<&'a (dyn Fn(&Path, &Path) + Send + Sync)>,
    pub on_dir_commit_before_delete: Option<&'a (dyn Fn(&Path, &Path) + Send + Sync)>,
}

/// Exact NTFS/Win32 kernel identity and unmutated state of a plain file handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileIdentity {
    pub volume_serial: u32,
    pub file_index_high: u32,
    pub file_index_low: u32,
    pub size: u64,
    pub write_time: u64,
}

/// Reads [`FileIdentity`] from an already-opened file handle, rejecting directories and reparse points.
pub fn file_identity_of_handle(file: &std::fs::File) -> std::io::Result<FileIdentity> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "file identity target is a directory or reparse point",
        ));
    }
    let size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    let write_time = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
        | (info.ftLastWriteTime.dwLowDateTime as u64);
    Ok(FileIdentity {
        volume_serial: info.dwVolumeSerialNumber,
        file_index_high: info.nFileIndexHigh,
        file_index_low: info.nFileIndexLow,
        size,
        write_time,
    })
}

/// Captures [`FileIdentity`] without following a final reparse point.
pub fn file_identity(p: &Path) -> std::io::Result<FileIdentity> {
    let f = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES_RIGHT)
        .share_mode(7)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(p)?;
    file_identity_of_handle(&f)
}

/// Reads the NTFS `(volume_serial, file_index_high, file_index_low)` of an already-opened plain
/// directory handle, rejecting junctions, symlinks, and non-directories.
pub fn dir_identity_of_handle(dir_handle: &std::fs::File) -> std::io::Result<(u32, u32, u32)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(dir_handle.as_raw_handle()), &mut info) }
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "directory identity target is not a plain directory",
        ));
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

/// Captures the NTFS `(volume_serial, file_index_high, file_index_low)` of a plain directory
/// without following a final reparse point (rejecting junctions and symlinks).
pub fn dir_identity(p: &Path) -> std::io::Result<(u32, u32, u32)> {
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let f = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES_RIGHT)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(p)?;
    dir_identity_of_handle(&f)
}

/// Returns `true` if `root` or any intermediate ancestor directory between `root` and `target`
/// (excluding `target`'s own leaf, which is opened with `FILE_FLAG_OPEN_REPARSE_POINT`) has turned
/// into a reparse point (junction / directory symlink) or cannot be inspected.
pub fn has_reparse_between(root: &Path, target: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    let root_norm = norm(root);
    let mut chain = Vec::new();
    let mut cur = target.parent();
    while let Some(dir) = cur {
        if dir.as_os_str().is_empty() {
            break;
        }
        let d_norm = norm(dir);
        let under_root = d_norm == root_norm
            || d_norm
                .strip_prefix(&root_norm)
                .is_some_and(|r| r.starts_with('\\'));
        if !under_root {
            break;
        }
        chain.push(dir);
        if d_norm == root_norm {
            break;
        }
        cur = dir.parent();
    }
    for dir in chain.into_iter().rev() {
        match std::fs::symlink_metadata(dir) {
            Ok(m) if !is_reparse(&m) => {}
            _ => return true,
        }
    }
    false
}

/// A verified move source file bound to the exact source AND destination object identities
/// observed during copy & verification. During per-file commit ([`remove_verified_file_handle`]),
/// both `src` and `dst` are opened simultaneously with `FILE_SHARE_READ`-only sharing (denying
/// concurrent writes and deletion/renames), re-checked for identity, default-stream byte equality,
/// and named NTFS `$DATA` stream equality (`B04-01`), and `src` is marked deleted while `dst`
/// remains write/delete-protected.
#[derive(Clone, Debug)]
pub struct VerifiedSource {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub src_root: PathBuf,
    pub dst_root: PathBuf,
    pub id: FileIdentity,
    pub parent_id: Option<(u32, u32, u32)>,
    pub dst_id: Option<FileIdentity>,
    pub dst_parent_id: Option<(u32, u32, u32)>,
    /// True ONLY when explicit WSL policy (`DROP_WSL_ZONE && on_wsl(&dst)`) intentionally omitted
    /// `:Zone.Identifier` (`B04-01`). All other named `$DATA` streams must still match.
    pub omit_wsl_zone_identifier: bool,
}

/// Metadata for a supported named NTFS alternate data stream (`:<name>:$DATA`) (`B04-01`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct NamedDataStreamInfo {
    pub name: String,
    pub size: u64,
}

/// Complete stream inventory queried directly from an open file `HANDLE` via
/// `GetFileInformationByHandleEx(FileStreamInfo)` (`B04-01`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStreamInventory {
    /// True on filesystems supporting `FileStreamInfo` (NTFS / ReFS); false when the destination
    /// returns `ERROR_INVALID_FUNCTION` (1), `ERROR_NOT_SUPPORTED` (50), or `ERROR_INVALID_PARAMETER` (87).
    pub fs_supports_streams: bool,
    /// Sorted case-insensitively by stream name (`:<name>:$DATA`, excluding `::$DATA`).
    pub named_data: Vec<NamedDataStreamInfo>,
    /// Any non-`$DATA` or malformed stream entry whose user-mode preservation cannot be guaranteed.
    pub unsupported_raw: Vec<String>,
}

const FILE_STREAM_INFO_FIXED_HEADER_LEN: usize = 24;

/// Pure safe bounded byte-slice parser for `[MS-FSCC] §2.4.43 FILE_STREAM_INFORMATION` (`B04-01`).
///
/// Decodes `NextEntryOffset` (`0..4`), `StreamNameLength` (`4..8`), `StreamSize` (`8..16`),
/// `StreamAllocationSize` (`16..24`), and UTF-16LE `StreamName` (`24..24+StreamNameLength`)
/// strictly via checked slice bounds and `from_le_bytes` without any `unsafe` pointer casts:
/// - Rejects empty or truncated headers/names, odd or zero `StreamNameLength`, negative `StreamSize`,
///   misaligned `NextEntryOffset` (`NextEntryOffset % 8 != 0`), undersized/overlapping steps
///   (`NextEntryOffset < 24 + StreamNameLength`), and overflowing offsets.
pub fn parse_file_stream_info_buffer(
    buf: &[u8],
) -> std::io::Result<(Vec<NamedDataStreamInfo>, Vec<String>)> {
    if buf.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "empty FILE_STREAM_INFO buffer",
        ));
    }

    let mut named_data: Vec<NamedDataStreamInfo> = Vec::new();
    let mut unsupported_raw: Vec<String> = Vec::new();
    let mut off: usize = 0;

    loop {
        if off % 8 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "misaligned FILE_STREAM_INFO record offset",
            ));
        }
        let Some(hdr_end) = off.checked_add(FILE_STREAM_INFO_FIXED_HEADER_LEN) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "FILE_STREAM_INFO header offset overflow",
            ));
        };
        let Some(hdr) = buf.get(off..hdr_end) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "truncated FILE_STREAM_INFO fixed header",
            ));
        };

        let next_entry_offset = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let name_bytes = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        let stream_size = i64::from_le_bytes([
            hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
        ]);
        let _stream_alloc_size = i64::from_le_bytes([
            hdr[16], hdr[17], hdr[18], hdr[19], hdr[20], hdr[21], hdr[22], hdr[23],
        ]);

        if name_bytes == 0 || name_bytes % 2 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid or odd FILE_STREAM_INFO StreamNameLength",
            ));
        }
        if stream_size < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "negative FILE_STREAM_INFO StreamSize",
            ));
        }
        let Some(name_end) = hdr_end.checked_add(name_bytes) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "FILE_STREAM_INFO StreamNameLength overflow",
            ));
        };
        let Some(raw_name_slice) = buf.get(hdr_end..name_end) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "truncated FILE_STREAM_INFO StreamName payload",
            ));
        };

        let record_min_len = FILE_STREAM_INFO_FIXED_HEADER_LEN
            .checked_add(name_bytes)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "FILE_STREAM_INFO record size overflow",
                )
            })?;

        if next_entry_offset != 0 {
            if next_entry_offset < record_min_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "FILE_STREAM_INFO NextEntryOffset overlaps current record",
                ));
            }
            if next_entry_offset % 8 != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "misaligned FILE_STREAM_INFO NextEntryOffset (must be 8-byte aligned)",
                ));
            }
            let Some(next_off) = off.checked_add(next_entry_offset) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "FILE_STREAM_INFO NextEntryOffset overflow",
                ));
            };
            if next_off
                .checked_add(FILE_STREAM_INFO_FIXED_HEADER_LEN)
                .is_none_or(|end| end > buf.len())
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "FILE_STREAM_INFO NextEntryOffset points past buffer or into truncated record",
                ));
            }
        }

        let u16_units: Vec<u16> = raw_name_slice
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        match String::from_utf16(&u16_units) {
            Ok(decoded) => {
                let raw = decoded.trim_end_matches('\0');
                if !raw.is_empty() && !raw.eq_ignore_ascii_case("::$DATA") {
                    let parsed = raw.strip_prefix(':').and_then(|rest| rest.rsplit_once(':'));
                    match parsed {
                        Some((name, stream_ty))
                            if !name.is_empty()
                                && !name.contains([':', '\\', '/'])
                                && stream_ty.eq_ignore_ascii_case("$DATA") =>
                        {
                            named_data.push(NamedDataStreamInfo {
                                name: name.to_string(),
                                size: stream_size as u64,
                            });
                        }
                        _ => unsupported_raw.push(raw.to_string()),
                    }
                }
            }
            Err(_) => unsupported_raw.push(String::from_utf16_lossy(&u16_units)),
        }

        if next_entry_offset == 0 {
            break;
        }
        off += next_entry_offset;
    }

    named_data.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok((named_data, unsupported_raw))
}

/// Queries all streams attached to an already-opened plain file `HANDLE` (`B04-01`).
pub fn inspect_file_streams_of_handle(
    file: &std::fs::File,
) -> std::io::Result<FileStreamInventory> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            h_file: *mut core::ffi::c_void,
            file_information_class: i32,
            lp_file_information: *mut core::ffi::c_void,
            dw_buffer_size: u32,
        ) -> i32;
    }
    const FILE_STREAM_INFO_CLASS: i32 = 7;
    const MAX_STREAM_INFO_BYTES: usize = 4 << 20; // 4 MiB safety ceiling

    let mut cap: usize = 4096;
    let buf_bytes = loop {
        // Allocate `u64`-aligned backing buffer and pass as mutable bytes to kernel.
        let mut words = vec![0u64; cap.div_ceil(8)];
        let byte_len = words.len() * 8;
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle() as *mut core::ffi::c_void,
                FILE_STREAM_INFO_CLASS,
                words.as_mut_ptr() as *mut core::ffi::c_void,
                byte_len as u32,
            )
        };
        if ok != 0 {
            let mut bytes = Vec::with_capacity(byte_len);
            for w in words {
                bytes.extend_from_slice(&w.to_le_bytes());
            }
            break bytes;
        }
        let err = windows::core::Error::from_thread();
        let win32 = (err.code().0 as u32) & 0xFFFF;
        match win32 {
            // ERROR_MORE_DATA (234): grow buffer up to 4 MiB
            234 => {
                if cap >= MAX_STREAM_INFO_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "NTFS stream table exceeds 4 MiB safety bound",
                    ));
                }
                cap = (cap * 2).min(MAX_STREAM_INFO_BYTES);
            }
            // ERROR_HANDLE_EOF (38): zero streams present on an empty/streamless handle
            38 => {
                return Ok(FileStreamInventory {
                    fs_supports_streams: true,
                    named_data: Vec::new(),
                    unsupported_raw: Vec::new(),
                });
            }
            // ERROR_INVALID_FUNCTION (1) | ERROR_NOT_SUPPORTED (50) | ERROR_INVALID_PARAMETER (87)
            1 | 50 | 87 => {
                return Ok(FileStreamInventory {
                    fs_supports_streams: false,
                    named_data: Vec::new(),
                    unsupported_raw: Vec::new(),
                });
            }
            _ => return Err(std::io::Error::from_raw_os_error(win32 as i32)),
        }
    };

    let (named_data, unsupported_raw) = parse_file_stream_info_buffer(&buf_bytes)?;
    Ok(FileStreamInventory {
        fs_supports_streams: true,
        named_data,
        unsupported_raw,
    })
}

pub(crate) fn build_stream_data_path(base_path: &Path, stream_name: &str) -> PathBuf {
    let mut os = base_path.as_os_str().to_owned();
    os.push(":");
    os.push(stream_name);
    os.push(":$DATA");
    PathBuf::from(os)
}

pub(crate) fn plain_stream_inode_and_size(
    stream_handle: &std::fs::File,
) -> std::io::Result<((u32, u32, u32), u64)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(stream_handle.as_raw_handle()), &mut info) }
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "stream handle target is a directory or reparse point",
        ));
    }
    let inode = (
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    );
    let size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    Ok((inode, size))
}

/// Pinned per-stream kernel handles and verified stream inventories held continuously across
/// `FileDispositionInfo` and source-handle close (`B04-01`).
pub(crate) struct PinnedNamedStreamGuards {
    pub src_inventory: FileStreamInventory,
    pub dst_inventory: FileStreamInventory,
    pub src_streams: Vec<std::fs::File>,
    pub dst_streams: Vec<std::fs::File>,
}

/// Opens, pins, inventory-checks, and byte-compares every required named NTFS `$DATA` stream
/// on `src_file` and `dst_file`, returning all open stream handles so callers can hold per-stream
/// write/delete locks continuously across source disposition and close (`B04-01`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_and_pin_named_streams(
    src_file: &std::fs::File,
    src_path: &Path,
    src_inode: (u32, u32, u32),
    caller_holds_src_fcb_delete: bool,
    dst_file: &std::fs::File,
    dst_path: &Path,
    dst_inode: (u32, u32, u32),
    omit_zone_identifier: bool,
) -> Result<PinnedNamedStreamGuards, String> {
    use std::io::{Read, Seek, SeekFrom};
    const FILE_SHARE_DELETE_RAW: u32 = 0x0000_0004;
    const STREAM_BUF_LEN: usize = 64 * 1024;

    let src_inv = inspect_file_streams_of_handle(src_file).map_err(|e| {
        format!(
            "failed enumerating source named streams on '{}': {e}",
            src_path.display()
        )
    })?;
    if !src_inv.unsupported_raw.is_empty() {
        return Err(format!(
            "source '{}' contains unsupported stream '{}'",
            src_path.display(),
            src_inv.unsupported_raw[0]
        ));
    }
    // Fail closed on destructive source commit (`caller_holds_src_fcb_delete`) if the source
    // filesystem cannot even report `FileStreamInfo` inventory assurance!
    if caller_holds_src_fcb_delete && !src_inv.fs_supports_streams {
        return Err(format!(
            "source filesystem for '{}' cannot provide FileStreamInfo inventory assurance for destructive delete",
            src_path.display()
        ));
    }

    let expected_streams: Vec<&NamedDataStreamInfo> = src_inv
        .named_data
        .iter()
        .filter(|s| !(omit_zone_identifier && s.name.eq_ignore_ascii_case("Zone.Identifier")))
        .collect();

    let dst_inv = inspect_file_streams_of_handle(dst_file).map_err(|e| {
        format!(
            "failed enumerating destination named streams on '{}': {e}",
            dst_path.display()
        )
    })?;
    if !dst_inv.unsupported_raw.is_empty() {
        return Err(format!(
            "destination '{}' contains unexpected non-$DATA stream '{}'",
            dst_path.display(),
            dst_inv.unsupported_raw[0]
        ));
    }
    if !dst_inv.fs_supports_streams {
        if expected_streams.is_empty() && !caller_holds_src_fcb_delete {
            return Ok(PinnedNamedStreamGuards {
                src_inventory: src_inv,
                dst_inventory: dst_inv,
                src_streams: Vec::new(),
                dst_streams: Vec::new(),
            });
        }
        if expected_streams.is_empty() {
            // Source has 0 named streams (assured via `src_inv.fs_supports_streams == true`);
            // streamless destination has 0 named streams to corrupt.
            return Ok(PinnedNamedStreamGuards {
                src_inventory: src_inv,
                dst_inventory: dst_inv,
                src_streams: Vec::new(),
                dst_streams: Vec::new(),
            });
        }
        return Err(format!(
            "destination '{}' does not support NTFS named streams (missing ':{}:$DATA')",
            dst_path.display(),
            expected_streams[0].name
        ));
    }
    if expected_streams.len() != dst_inv.named_data.len() {
        return Err(format!(
            "named stream count mismatch between '{}' ({} expected) and '{}' ({} found)",
            src_path.display(),
            expected_streams.len(),
            dst_path.display(),
            dst_inv.named_data.len()
        ));
    }

    if expected_streams.is_empty() {
        return Ok(PinnedNamedStreamGuards {
            src_inventory: src_inv,
            dst_inventory: dst_inv,
            src_streams: Vec::new(),
            dst_streams: Vec::new(),
        });
    }

    let mut src_streams: Vec<std::fs::File> = Vec::with_capacity(src_inv.named_data.len());
    let mut dst_streams: Vec<std::fs::File> = Vec::with_capacity(dst_inv.named_data.len());
    let mut compared_src_indices: Vec<(usize, String, u64)> =
        Vec::with_capacity(expected_streams.len());

    // Open & pin ALL source named streams (including an omitted WSL `Zone.Identifier` if present on
    // `src` so no existing stream on `src` can mutate while pinned!).
    for (s_ix, s_meta) in src_inv.named_data.iter().enumerate() {
        let src_s_path = build_stream_data_path(src_path, &s_meta.name);
        let open_src_stream = |share: u32| {
            std::fs::OpenOptions::new()
                .access_mode(FILE_READ_DATA_RIGHT | FILE_READ_ATTRIBUTES_RIGHT)
                .share_mode(share)
                .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&src_s_path)
        };
        // Always try strict `FILE_SHARE_READ_ONLY` (`0x1`) first. Only when our own `src_file`
        // handle holds `DELETE` on `::$DATA` (with `share_mode(0x1)`, which per `[MS-FSA] §2.1.5.1.2`
        // already blocks external `DELETE` opens across all streams of `src` while requiring
        // child stream opens on the same FCB to include `FILE_SHARE_DELETE`) do we retry with
        // `FILE_SHARE_READ_ONLY | FILE_SHARE_DELETE_RAW` (still omitting `FILE_SHARE_WRITE`!).
        let src_s = match open_src_stream(FILE_SHARE_READ_ONLY) {
            Ok(f) => f,
            Err(e) if caller_holds_src_fcb_delete && e.raw_os_error() == Some(32) => {
                open_src_stream(FILE_SHARE_READ_ONLY | FILE_SHARE_DELETE_RAW).map_err(|e2| {
                    format!(
                        "failed locking source stream '{}' against writes: {e2}",
                        src_s_path.display()
                    )
                })?
            }
            Err(e) => {
                return Err(format!(
                    "failed locking source stream '{}' with FILE_SHARE_READ: {e}",
                    src_s_path.display()
                ));
            }
        };
        let (actual_inode, actual_size) = plain_stream_inode_and_size(&src_s).map_err(|e| {
            format!(
                "invalid source stream handle '{}': {e}",
                src_s_path.display()
            )
        })?;
        if actual_inode != src_inode || actual_size != s_meta.size {
            return Err(format!(
                "source stream '{}' changed identity or size while acquiring lock",
                src_s_path.display()
            ));
        }
        if !(omit_zone_identifier && s_meta.name.eq_ignore_ascii_case("Zone.Identifier")) {
            compared_src_indices.push((s_ix, s_meta.name.clone(), s_meta.size));
        }
        src_streams.push(src_s);
    }

    // Open & pin ALL destination named streams strictly with `FILE_SHARE_READ_ONLY` (`0x1` —
    // omitting `FILE_SHARE_WRITE` and `FILE_SHARE_DELETE` when `dst_file` does not hold `DELETE`;
    // only allowing `FILE_SHARE_DELETE_RAW` fallback if `dst_file` itself is an owned staging handle
    // holding `DELETE` with `share_mode(0x1)`!).
    for ((_, exp_name, exp_size), got) in compared_src_indices.iter().zip(dst_inv.named_data.iter())
    {
        if !exp_name.eq_ignore_ascii_case(&got.name) || *exp_size != got.size {
            return Err(format!(
                "named stream metadata mismatch on '{}': expected ':{exp_name}:$DATA' ({exp_size} B), found ':{}:$DATA' ({} B)",
                dst_path.display(),
                got.name,
                got.size
            ));
        }
        let dst_s_path = build_stream_data_path(dst_path, &got.name);
        let open_dst_stream = |share: u32| {
            std::fs::OpenOptions::new()
                .access_mode(FILE_READ_DATA_RIGHT | FILE_READ_ATTRIBUTES_RIGHT)
                .share_mode(share)
                .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&dst_s_path)
        };
        let dst_s = match open_dst_stream(FILE_SHARE_READ_ONLY) {
            Ok(f) => f,
            // During `remove_verified_file_handle` (`caller_holds_src_fcb_delete == true`), `dst_file`
            // was opened WITHOUT `DELETE`, so `FILE_SHARE_READ_ONLY` (`0x1`) MUST succeed directly!
            Err(e) if !caller_holds_src_fcb_delete && e.raw_os_error() == Some(32) => {
                open_dst_stream(FILE_SHARE_READ_ONLY | FILE_SHARE_DELETE_RAW).map_err(|e2| {
                    format!(
                        "failed locking staged destination stream '{}': {e2}",
                        dst_s_path.display()
                    )
                })?
            }
            Err(e) => {
                return Err(format!(
                    "failed locking destination stream '{}' with FILE_SHARE_READ: {e}",
                    dst_s_path.display()
                ));
            }
        };
        let (actual_inode, actual_size) = plain_stream_inode_and_size(&dst_s).map_err(|e| {
            format!(
                "invalid destination stream handle '{}': {e}",
                dst_s_path.display()
            )
        })?;
        if actual_inode != dst_inode || actual_size != got.size {
            return Err(format!(
                "destination stream '{}' changed identity or size while acquiring lock",
                dst_s_path.display()
            ));
        }
        dst_streams.push(dst_s);
    }

    // Re-enumerate both inventories AFTER all per-stream handles are pinned to verify zero streams
    // were added or removed during lock acquisition!
    let src_inv_locked = inspect_file_streams_of_handle(src_file).map_err(|e| {
        format!(
            "failed re-verifying source stream inventory on '{}': {e}",
            src_path.display()
        )
    })?;
    if src_inv_locked != src_inv {
        return Err(format!(
            "source '{}' stream inventory changed while locking streams",
            src_path.display()
        ));
    }
    let dst_inv_locked = inspect_file_streams_of_handle(dst_file).map_err(|e| {
        format!(
            "failed re-verifying destination stream inventory on '{}': {e}",
            dst_path.display()
        )
    })?;
    if dst_inv_locked != dst_inv {
        return Err(format!(
            "destination '{}' stream inventory changed while locking streams",
            dst_path.display()
        ));
    }

    // Compare every pinned stream pair byte-for-byte WITHOUT closing the handles!
    let mut ba = vec![0u8; STREAM_BUF_LEN];
    let mut bb = vec![0u8; STREAM_BUF_LEN];
    for (dst_ix, &(src_ix, ref exp_name, _)) in compared_src_indices.iter().enumerate() {
        let src_s = &mut src_streams[src_ix];
        let dst_s = &mut dst_streams[dst_ix];
        src_s
            .seek(SeekFrom::Start(0))
            .map_err(|e| format!("seek error on source stream ':{exp_name}:$DATA': {e}"))?;
        dst_s
            .seek(SeekFrom::Start(0))
            .map_err(|e| format!("seek error on destination stream ':{exp_name}:$DATA': {e}"))?;

        loop {
            let n = dst_s.read(&mut bb).map_err(|e| {
                format!("read error on destination stream ':{exp_name}:$DATA': {e}")
            })?;
            if n == 0 {
                let extra = src_s
                    .read(&mut ba[..1])
                    .map_err(|e| format!("read error on source stream ':{exp_name}:$DATA': {e}"))?;
                if extra != 0 {
                    return Err(format!(
                        "destination stream ':{exp_name}:$DATA' on '{}' truncated relative to source",
                        dst_path.display()
                    ));
                }
                break;
            }
            let mut m = 0usize;
            while m < n {
                let k = src_s
                    .read(&mut ba[m..n])
                    .map_err(|e| format!("read error on source stream ':{exp_name}:$DATA': {e}"))?;
                if k == 0 {
                    return Err(format!(
                        "destination stream ':{exp_name}:$DATA' on '{}' longer than source",
                        dst_path.display()
                    ));
                }
                m += k;
            }
            if ba[..n] != bb[..n] {
                return Err(format!(
                    "named stream ':{exp_name}:$DATA' byte mismatch on '{}'",
                    dst_path.display()
                ));
            }
        }
    }

    Ok(PinnedNamedStreamGuards {
        src_inventory: src_inv_locked,
        dst_inventory: dst_inv_locked,
        src_streams,
        dst_streams,
    })
}

/// Non-destructive verification wrapper around [`verify_and_pin_named_streams`] (`B04-01`).
pub(crate) fn verify_matching_named_streams(
    src_file: &std::fs::File,
    src_path: &Path,
    src_inode: (u32, u32, u32),
    dst_file: &std::fs::File,
    dst_path: &Path,
    dst_inode: (u32, u32, u32),
    omit_zone_identifier: bool,
) -> Result<(), String> {
    verify_and_pin_named_streams(
        src_file,
        src_path,
        src_inode,
        false,
        dst_file,
        dst_path,
        dst_inode,
        omit_zone_identifier,
    )
    .map(|_| ())
}

/// A move source folder candidate bound to its top-level planned source root, destination root,
/// original source directory kernel identity, and verified destination directory identity.
#[derive(Clone, Debug)]
pub struct VerifiedDir {
    pub dir: PathBuf,
    pub src_root: PathBuf,
    pub dst_root: PathBuf,
    pub expected_id: Option<(u32, u32, u32)>,
    pub dst_dir: Option<PathBuf>,
    pub expected_dst_id: Option<(u32, u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub enum FileCleanupOutcome {
    Removed,
    SkippedChangedIdentity { reason: String },
    Failed { error: String },
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub enum DirCleanupOutcome {
    Removed,
    RetainedNonEmpty,
    SkippedReparseOrRedirected,
    SkippedChangedIdentity { reason: String },
    Failed { error: String },
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct CleanupReport {
    pub files: Vec<(PathBuf, PathBuf, FileCleanupOutcome)>,
    pub dirs: Vec<(PathBuf, DirCleanupOutcome)>,
}

impl CleanupReport {
    /// Returns `true` when any verified source file was not removed or any source folder failed
    /// for a reason other than legitimately remaining non-empty (e.g. skipped sibling items).
    pub fn has_failures(&self) -> bool {
        self.files
            .iter()
            .any(|(_, _, o)| !matches!(o, FileCleanupOutcome::Removed))
            || self.dirs.iter().any(|(_, o)| {
                matches!(
                    o,
                    DirCleanupOutcome::SkippedReparseOrRedirected
                        | DirCleanupOutcome::SkippedChangedIdentity { .. }
                        | DirCleanupOutcome::Failed { .. }
                )
            })
    }

    pub fn removed_source_set(&self) -> std::collections::HashSet<PathBuf> {
        self.files
            .iter()
            .filter_map(|(src, _, o)| matches!(o, FileCleanupOutcome::Removed).then(|| src.clone()))
            .collect()
    }
}

/// Compare two open handles byte-for-byte from offset 0 (`dst_file` may be opened with
/// `FILE_FLAG_NO_BUFFERING`, so `bb` is 4096-byte page-aligned).
fn same_locked_file_bytes(
    src_file: &mut std::fs::File,
    dst_file: &mut std::fs::File,
) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    const CHUNK: usize = 1 << 20;

    struct Aligned(*mut u8, std::alloc::Layout);
    impl Drop for Aligned {
        fn drop(&mut self) {
            unsafe { std::alloc::dealloc(self.0, self.1) }
        }
    }

    src_file.seek(SeekFrom::Start(0))?;
    dst_file.seek(SeekFrom::Start(0))?;

    let layout = std::alloc::Layout::from_size_align(CHUNK, 4096)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
    let ptr = unsafe { std::alloc::alloc(layout) };
    if ptr.is_null() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            "aligned buffer alloc failed",
        ));
    }
    let _guard = Aligned(ptr, layout);
    let bb = unsafe { std::slice::from_raw_parts_mut(ptr, CHUNK) };
    let mut ba = vec![0u8; CHUNK];

    loop {
        let n = dst_file.read(bb)?;
        if n == 0 {
            return Ok(src_file.read(&mut ba[..1])? == 0);
        }
        let mut m = 0;
        while m < n {
            let k = src_file.read(&mut ba[m..n])?;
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

/// Deletes `v.src` strictly through a per-file atomic commit:
/// 1. Verifies source and destination parent chains against reparse redirection and directory identity swaps.
/// 2. When `v.dst` is bound (every destructive [`crate::fileops::Transfer::Move`]), opens `v.dst` with
///    `FILE_SHARE_READ` ONLY (denying concurrent writes, renames, and deletion) + `FILE_FLAG_NO_BUFFERING`,
///    and verifies its live [`FileIdentity`] matches `v.dst_id`.
/// 3. While keeping `v.dst` write/delete-locked, opens `v.src` with `DELETE | FILE_READ_DATA` and
///    `FILE_SHARE_READ` ONLY (denying concurrent source writes and deletion), verifies its live
///    [`FileIdentity`] matches `v.id`, and streams a full byte-for-byte comparison between the two
///    locked handles (catching any post-verify destination mutation or same-size source edit with a
///    restored timestamp).
/// 4. Marks `v.src` deleted via `SetFileInformationByHandle(FileDispositionInfo)` *before* releasing
///    either `v.src` or `v.dst`, ensuring `v.src` can never be deleted without a surviving verified copy.
fn remove_verified_file_handle(
    v: &VerifiedSource,
    #[cfg(test)] on_before_freeze: Option<&(dyn Fn(&Path, &Path) + Send + Sync)>,
    #[cfg(test)] on_file_commit: Option<&(dyn Fn(&Path, &Path) + Send + Sync)>,
) -> FileCleanupOutcome {
    if has_reparse_between(&v.src_root, &v.src) {
        return FileCleanupOutcome::SkippedChangedIdentity {
            reason: "source ancestor directory became a reparse point or vanished".into(),
        };
    }
    if let (Some(expected_parent), Some(parent_path)) = (v.parent_id, v.src.parent()) {
        match dir_identity(parent_path) {
            Ok(actual_parent) if actual_parent == expected_parent => {}
            Ok(actual_parent) => {
                return FileCleanupOutcome::SkippedChangedIdentity {
                    reason: format!(
                        "source parent folder identity changed (expected {expected_parent:?}, found {actual_parent:?})"
                    ),
                };
            }
            Err(e) => {
                return FileCleanupOutcome::SkippedChangedIdentity {
                    reason: format!(
                        "source parent folder became reparse point or inaccessible: {e}"
                    ),
                };
            }
        }
    }

    if v.dst.as_os_str().is_empty() {
        return FileCleanupOutcome::SkippedChangedIdentity {
            reason: "destination copy path unbound at commit".into(),
        };
    }
    if !v.dst_root.as_os_str().is_empty() && has_reparse_between(&v.dst_root, &v.dst) {
        return FileCleanupOutcome::SkippedChangedIdentity {
            reason: "destination ancestor directory became a reparse point or vanished".into(),
        };
    }
    let Some(expected_dst_id) = v.dst_id else {
        return FileCleanupOutcome::SkippedChangedIdentity {
            reason: "destination verification identity missing at commit".into(),
        };
    };
    if let Some(dst_parent) = v.dst.parent() {
        let Some(expected_dst_parent) = v.dst_parent_id else {
            return FileCleanupOutcome::SkippedChangedIdentity {
                reason: "destination parent folder identity missing at commit".into(),
            };
        };
        match dir_identity(dst_parent) {
            Ok(actual_parent) if actual_parent == expected_dst_parent => {}
            Ok(actual_parent) => {
                return FileCleanupOutcome::SkippedChangedIdentity {
                    reason: format!(
                        "destination parent folder identity changed (expected {expected_dst_parent:?}, found {actual_parent:?})"
                    ),
                };
            }
            Err(e) => {
                return FileCleanupOutcome::SkippedChangedIdentity {
                    reason: format!(
                        "destination parent folder became reparse point or inaccessible: {e}"
                    ),
                };
            }
        }
    }
    let mut dst_file = match std::fs::OpenOptions::new()
        .access_mode(FILE_READ_DATA_RIGHT | FILE_READ_ATTRIBUTES_RIGHT)
        .share_mode(FILE_SHARE_READ_ONLY)
        .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&v.dst)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return FileCleanupOutcome::SkippedChangedIdentity {
                reason: "destination copy vanished before source deletion commit".into(),
            };
        }
        Err(e) => {
            return FileCleanupOutcome::Failed {
                error: format!("destination copy could not be write-locked for commit: {e}"),
            };
        }
    };
    let actual_dst_id = match file_identity_of_handle(&dst_file) {
        Ok(id) => id,
        Err(e) => {
            return FileCleanupOutcome::SkippedChangedIdentity {
                reason: format!("destination path ceased to be a plain file before commit: {e}"),
            };
        }
    };
    if actual_dst_id != expected_dst_id {
        return FileCleanupOutcome::SkippedChangedIdentity {
            reason: format!(
                "destination identity changed after verification (expected {expected_dst_id:?}, found {actual_dst_id:?})"
            ),
        };
    }

    let read_flag = FILE_READ_DATA_RIGHT;
    let open_src_with = |access: u32| {
        std::fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(FILE_SHARE_READ_ONLY)
            .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&v.src)
    };
    let (mut file, can_write_attrs) = match open_src_with(
        DELETE_RIGHT | read_flag | FILE_READ_ATTRIBUTES_RIGHT | FILE_WRITE_ATTRIBUTES_RIGHT,
    ) {
        Ok(f) => (f, true),
        Err(_) => match open_src_with(DELETE_RIGHT | read_flag | FILE_READ_ATTRIBUTES_RIGHT) {
            Ok(f) => (f, false),
            Err(e) => {
                return FileCleanupOutcome::Failed {
                    error: e.to_string(),
                };
            }
        },
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if let Err(e) = unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) } {
        return FileCleanupOutcome::Failed {
            error: e.to_string(),
        };
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return FileCleanupOutcome::SkippedChangedIdentity {
            reason: "source path replaced by directory or reparse point".into(),
        };
    }
    let actual = FileIdentity {
        volume_serial: info.dwVolumeSerialNumber,
        file_index_high: info.nFileIndexHigh,
        file_index_low: info.nFileIndexLow,
        size: ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64),
        write_time: ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
            | (info.ftLastWriteTime.dwLowDateTime as u64),
    };
    if actual != v.id {
        return FileCleanupOutcome::SkippedChangedIdentity {
            reason: format!(
                "source identity changed after verification (expected {:?}, found {:?})",
                v.id, actual
            ),
        };
    }

    match same_locked_file_bytes(&mut file, &mut dst_file) {
        Ok(true) => {}
        Ok(false) => {
            return FileCleanupOutcome::SkippedChangedIdentity {
                reason:
                    "locked commit byte comparison failed (source or destination bytes changed)"
                        .into(),
            };
        }
        Err(e) => {
            return FileCleanupOutcome::Failed {
                error: format!("locked commit byte comparison I/O error: {e}"),
            };
        }
    }
    let src_inode = (
        actual.volume_serial,
        actual.file_index_high,
        actual.file_index_low,
    );
    let dst_inode = (
        actual_dst_id.volume_serial,
        actual_dst_id.file_index_high,
        actual_dst_id.file_index_low,
    );
    let stream_guards = match verify_and_pin_named_streams(
        &file,
        &v.src,
        src_inode,
        true,
        &dst_file,
        &v.dst,
        dst_inode,
        v.omit_wsl_zone_identifier,
    ) {
        Ok(guards) => guards,
        Err(stream_reason) => {
            return FileCleanupOutcome::SkippedChangedIdentity {
                reason: format!("locked commit named-stream verification failed: {stream_reason}"),
            };
        }
    };

    #[cfg(test)]
    if let Some(pre_cb) = on_before_freeze {
        pre_cb(&v.src, &v.dst);
    }

    let h = HANDLE(file.as_raw_handle());
    let readonly = info.dwFileAttributes & FILE_ATTRIBUTE_READONLY.0 != 0;
    let restore_readonly = || {
        if readonly && can_write_attrs {
            let restore = FILE_BASIC_INFO {
                CreationTime: 0,
                LastAccessTime: 0,
                LastWriteTime: 0,
                ChangeTime: 0,
                FileAttributes: info.dwFileAttributes,
            };
            let _ = unsafe {
                SetFileInformationByHandle(
                    h,
                    FileBasicInfo,
                    (&restore as *const FILE_BASIC_INFO).cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
            };
        }
    };
    if readonly && can_write_attrs {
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

    // Two-phase source disposition (`B04-01`):
    // 1. Set `DeleteFile = true` while `file`, all `src_streams`, `dst_file`, and all `dst_streams`
    //    remain pinned open; this sets `LCB_STATE_DELETE_ON_CLOSE` / `STATUS_DELETE_PENDING` in the
    //    Windows NT kernel so no new stream (`v.src:<new>:$DATA`) can be created on `v.src`.
    let disp_true = FILE_DISPOSITION_INFO { DeleteFile: true };
    if let Err(e) = unsafe {
        SetFileInformationByHandle(
            h,
            FileDispositionInfo,
            (&disp_true as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } {
        restore_readonly();
        let PinnedNamedStreamGuards {
            src_streams,
            dst_streams,
            ..
        } = stream_guards;
        drop(src_streams);
        drop(file);
        drop(dst_streams);
        drop(dst_file);
        return FileCleanupOutcome::Failed {
            error: e.to_string(),
        };
    }

    #[cfg(test)]
    if let Some(cb) = on_file_commit {
        cb(&v.src, &v.dst);
    }

    // 2. Re-verify `v.src` and `v.dst` stream inventories on the pinned handles AFTER `DeleteFile = true`
    //    froze `v.src` and BEFORE closing `file`. If any stream was added/removed right before the
    //    freeze (or if post-freeze inventory assurance fails), cancel disposition (`DeleteFile = false`)
    //    before closing `file` so `v.src` and all its streams survive untouched!
    let post_freeze_check = (|| -> Result<(), String> {
        let post_src_inv = inspect_file_streams_of_handle(&file)
            .map_err(|e| format!("post-freeze source stream inventory check failed: {e}"))?;
        if post_src_inv != stream_guards.src_inventory {
            return Err(format!(
                "source stream inventory changed before disposition freeze (expected {:?}, found {:?})",
                stream_guards.src_inventory.named_data, post_src_inv.named_data
            ));
        }
        let post_dst_inv = inspect_file_streams_of_handle(&dst_file)
            .map_err(|e| format!("post-freeze destination stream inventory check failed: {e}"))?;
        if post_dst_inv != stream_guards.dst_inventory {
            return Err(format!(
                "destination stream inventory changed during disposition commit (expected {:?}, found {:?})",
                stream_guards.dst_inventory.named_data, post_dst_inv.named_data
            ));
        }
        Ok(())
    })();

    if let Err(drift_reason) = post_freeze_check {
        let disp_false = FILE_DISPOSITION_INFO { DeleteFile: false };
        let rollback_res = unsafe {
            SetFileInformationByHandle(
                h,
                FileDispositionInfo,
                (&disp_false as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        restore_readonly();
        let PinnedNamedStreamGuards {
            src_streams,
            dst_streams,
            ..
        } = stream_guards;
        drop(src_streams);
        drop(file);
        drop(dst_streams);
        drop(dst_file);
        return match rollback_res {
            Ok(()) => FileCleanupOutcome::SkippedChangedIdentity {
                reason: format!(
                    "stream inventory assurance rolled back source deletion: {drift_reason}"
                ),
            },
            Err(rb_err) => FileCleanupOutcome::Failed {
                error: format!(
                    "stream inventory drift ({drift_reason}) and disposition rollback failed: {rb_err}"
                ),
            },
        };
    }

    // 3. Close `src_streams` and `file` (`v.src`) FIRST while `dst_streams` and `dst_file` (`v.dst`)
    //    remain write/delete-protected, guaranteeing `v.dst` and all its verified named streams
    //    survived past `v.src` deletion commit.
    let PinnedNamedStreamGuards {
        src_streams,
        dst_streams,
        ..
    } = stream_guards;
    drop(src_streams);
    drop(file);
    drop(dst_streams);
    drop(dst_file);
    FileCleanupOutcome::Removed
}

/// Acquires a delete- and replacement-blocking directory handle on `dst_path` (`B03-01`).
///
/// NOTE: On Windows NT, `FILE_READ_ATTRIBUTES` alone does NOT engage `IoCheckShareAccess`.
/// Requesting `FILE_LIST_DIRECTORY_RIGHT` (`0x0001`) with `share_mode(FILE_SHARE_READ_ONLY)` (`0x1`,
/// omitting `FILE_SHARE_DELETE` and `FILE_SHARE_WRITE`) registers `ReadAccess` without `SharedDelete`,
/// causing the kernel to reject any concurrent `RemoveDirectoryW`, `MoveFileExW` rename/replace, or
/// `FileDispositionInfo` on `dst_path` (and failing immediately with `ERROR_SHARING_VIOLATION` if
/// another caller already holds `DELETE` or write access on `dst_path`).
fn open_protected_verified_dst_dir(
    dst_path: &Path,
    dst_root: &Path,
    expected_dst_id: (u32, u32, u32),
) -> Result<std::fs::File, DirCleanupOutcome> {
    if !dst_root.as_os_str().is_empty() && has_reparse_between(dst_root, dst_path) {
        return Err(DirCleanupOutcome::SkippedChangedIdentity {
            reason: "destination directory ancestor became a reparse point or vanished".into(),
        });
    }
    let dst_guard = match std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY_RIGHT | FILE_READ_ATTRIBUTES_RIGHT)
        .share_mode(FILE_SHARE_READ_ONLY)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dst_path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(DirCleanupOutcome::SkippedChangedIdentity {
                reason: format!("destination directory missing before source disposition: {e}"),
            });
        }
        Err(e) => {
            return Err(DirCleanupOutcome::Failed {
                error: format!(
                    "destination directory could not be delete-protected for commit: {e}"
                ),
            });
        }
    };
    let actual_dst_id = match dir_identity_of_handle(&dst_guard) {
        Ok(id) => id,
        Err(e) => {
            return Err(DirCleanupOutcome::SkippedChangedIdentity {
                reason: format!("destination directory ceased to be a plain directory: {e}"),
            });
        }
    };
    if actual_dst_id != expected_dst_id {
        return Err(DirCleanupOutcome::SkippedChangedIdentity {
            reason: format!(
                "destination directory identity changed (expected {expected_dst_id:?}, found {actual_dst_id:?})"
            ),
        });
    }
    if !dst_root.as_os_str().is_empty() && has_reparse_between(dst_root, dst_path) {
        return Err(DirCleanupOutcome::SkippedChangedIdentity {
            reason: "destination directory ancestor became a reparse point during lock acquisition"
                .into(),
        });
    }
    Ok(dst_guard)
}

fn remove_verified_dir(
    v: &VerifiedDir,
    #[cfg(test)] on_dir_commit: Option<&(dyn Fn(&Path, &Path) + Send + Sync)>,
) -> DirCleanupOutcome {
    if has_reparse_between(&v.src_root, &v.dir) {
        return DirCleanupOutcome::SkippedReparseOrRedirected;
    }
    let Some(ref dst_path) = v.dst_dir else {
        return DirCleanupOutcome::SkippedChangedIdentity {
            reason: "destination directory path unbound at cleanup".into(),
        };
    };
    let Some(expected_dst_id) = v.expected_dst_id else {
        return DirCleanupOutcome::SkippedChangedIdentity {
            reason: "destination directory was not verified".into(),
        };
    };
    let Some(expected_src_id) = v.expected_id else {
        return DirCleanupOutcome::SkippedChangedIdentity {
            reason: "missing original source directory identity".into(),
        };
    };

    // Pin and validate the destination directory FIRST so `v.dir` is never touched or stripped of
    // attributes unless `dst_path` is locked against deletion and replacement through commit (`B03-01`).
    let dst_guard = match open_protected_verified_dst_dir(dst_path, &v.dst_root, expected_dst_id) {
        Ok(g) => g,
        Err(outcome) => return outcome,
    };

    let open_dir_with = |access: u32| {
        std::fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(FILE_SHARE_READ_ONLY)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&v.dir)
    };
    let (dir_handle, can_write_attrs) = match open_dir_with(
        DELETE_RIGHT
            | FILE_LIST_DIRECTORY_RIGHT
            | FILE_READ_ATTRIBUTES_RIGHT
            | FILE_WRITE_ATTRIBUTES_RIGHT,
    ) {
        Ok(f) => (f, true),
        Err(_) => match open_dir_with(
            DELETE_RIGHT | FILE_READ_ATTRIBUTES_RIGHT | FILE_WRITE_ATTRIBUTES_RIGHT,
        ) {
            Ok(f) => (f, true),
            Err(_) => match open_dir_with(DELETE_RIGHT | FILE_READ_ATTRIBUTES_RIGHT) {
                Ok(f) => (f, false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return DirCleanupOutcome::SkippedChangedIdentity {
                        reason: "source directory vanished before verified cleanup".into(),
                    };
                }
                Err(e) => {
                    return DirCleanupOutcome::Failed {
                        error: e.to_string(),
                    };
                }
            },
        },
    };
    if has_reparse_between(&v.src_root, &v.dir) {
        return DirCleanupOutcome::SkippedReparseOrRedirected;
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if let Err(e) =
        unsafe { GetFileInformationByHandle(HANDLE(dir_handle.as_raw_handle()), &mut info) }
    {
        return DirCleanupOutcome::Failed {
            error: e.to_string(),
        };
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return DirCleanupOutcome::SkippedReparseOrRedirected;
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        return DirCleanupOutcome::SkippedChangedIdentity {
            reason: "source directory path replaced by non-directory".into(),
        };
    }
    let actual_src_id = (
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    );
    if actual_src_id != expected_src_id {
        return DirCleanupOutcome::SkippedChangedIdentity {
            reason: format!(
                "source directory identity changed after planning (expected {expected_src_id:?}, found {actual_src_id:?})"
            ),
        };
    }

    #[cfg(test)]
    if let Some(cb) = on_dir_commit {
        cb(&v.dir, dst_path);
    }

    let h = HANDLE(dir_handle.as_raw_handle());
    let readonly = info.dwFileAttributes & FILE_ATTRIBUTE_READONLY.0 != 0;
    if readonly && can_write_attrs {
        let cleared = info.dwFileAttributes & !FILE_ATTRIBUTE_READONLY.0;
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
    let outcome = match unsafe {
        SetFileInformationByHandle(
            h,
            FileDispositionInfo,
            (&disp as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } {
        Ok(()) => DirCleanupOutcome::Removed,
        Err(e) => {
            if readonly && can_write_attrs {
                let restore = FILE_BASIC_INFO {
                    CreationTime: 0,
                    LastAccessTime: 0,
                    LastWriteTime: 0,
                    ChangeTime: 0,
                    FileAttributes: info.dwFileAttributes,
                };
                let _ = unsafe {
                    SetFileInformationByHandle(
                        h,
                        FileBasicInfo,
                        (&restore as *const FILE_BASIC_INFO).cast(),
                        std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                    )
                };
            }
            let win32_err = (e.code().0 as u32) & 0xFFFF;
            if win32_err == ERROR_DIR_NOT_EMPTY_RAW as u32 {
                DirCleanupOutcome::RetainedNonEmpty
            } else {
                DirCleanupOutcome::Failed {
                    error: e.to_string(),
                }
            }
        }
    };
    // Close `dir_handle` (`v.dir`) FIRST while `dst_guard` (`dst_path`) remains open without
    // `FILE_SHARE_DELETE`, guaranteeing `dst_path` survived source disposition and handle close (`B03-01`).
    drop(dir_handle);
    drop(dst_guard);
    outcome
}

fn is_reparse(m: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    m.file_attributes() & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

/// A link's own directory bit: std reports junctions and folder symlinks as `is_dir() == false`
/// (they are "symlinks"), but they must be removed with RemoveDirectory.
fn dir_attr(m: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    m.file_attributes() & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY.0 != 0
}

/// Removes a file, clearing the read-only attribute if that is what stops it.
fn remove_file(p: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let mut perm = std::fs::symlink_metadata(p)?.permissions();
            if !perm.readonly() {
                return Err(e);
            }
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            std::fs::set_permissions(p, perm)?;
            std::fs::remove_file(p)
        }
        r => r,
    }
}

/// A folder entry: links / junctions to folders are removed with `remove_dir` (the link only).
fn remove_link_or_dir(p: &Path) -> std::io::Result<()> {
    std::fs::remove_dir(p).or_else(|e| {
        // a read-only folder can't be removed either
        let mut perm = std::fs::symlink_metadata(p)?.permissions();
        if !perm.readonly() {
            return Err(e);
        }
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(p, perm)?;
        std::fs::remove_dir(p)
    })
}

/// Walks `root` without following links: files (including links to files), folder links,
/// and real folders in walk order (parents before children).
fn walk(
    root: &Path,
    files: &mut Vec<PathBuf>,
    links: &mut Vec<PathBuf>,
    dirs: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let e = e?;
            let m = e.metadata()?;
            let p = e.path();
            if is_reparse(&m) {
                if dir_attr(&m) {
                    links.push(p)
                } else {
                    files.push(p)
                }
            } else if m.is_dir() {
                stack.push(p);
            } else {
                files.push(p);
            }
        }
        dirs.push(d);
    }
    Ok(())
}

/// Permanently deletes `paths`. Returns like `fileops::delete_tracked`.
pub fn delete_permanent(
    paths: &[PathBuf],
    tracker: Arc<Tracker>,
    threads: usize,
) -> anyhow::Result<bool> {
    delete_inner(paths, tracker, threads, true)
}

/// [`delete_permanent`] for a machine with no shell window (`engine_guard`): the same parallel delete, but what it cannot remove is
/// not handed to the shell, it stays where it is and the answer is `Ok(false)` (or `Ok(false)` after a cancel; the caller looks at the
/// tracker to tell them apart). An item that is already gone counts as deleted.
pub fn delete_without_shell(
    paths: &[PathBuf],
    tracker: Arc<Tracker>,
    threads: usize,
) -> anyhow::Result<bool> {
    delete_inner(paths, tracker, threads, false)
}

/// Removes verified move source files strictly by verified kernel handle identity, then removes
/// emptied source directories deepest-first while distinguishing expected non-empty folders
/// (from skipped or newly added sibling items) from real cleanup failures or junction swaps.
pub fn remove_verified_items(files: &[VerifiedSource], dirs: &[VerifiedDir]) -> CleanupReport {
    remove_verified_items_inner(
        files,
        dirs,
        #[cfg(test)]
        CleanupTestHooks::default(),
    )
}

#[cfg(test)]
pub(crate) fn remove_verified_items_with_hooks(
    files: &[VerifiedSource],
    dirs: &[VerifiedDir],
    hooks: CleanupTestHooks<'_>,
) -> CleanupReport {
    remove_verified_items_inner(files, dirs, hooks)
}

fn remove_verified_items_inner(
    files: &[VerifiedSource],
    dirs: &[VerifiedDir],
    #[cfg(test)] hooks: CleanupTestHooks<'_>,
) -> CleanupReport {
    let next = AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<(usize, FileCleanupOutcome)>> =
        std::sync::Mutex::new(Vec::with_capacity(files.len()));
    let sample_paths: Vec<PathBuf> =
        dirs.first()
            .map(|d| vec![d.dir.clone()])
            .unwrap_or_else(|| {
                files
                    .first()
                    .map(|f| vec![f.src.clone()])
                    .unwrap_or_default()
            });
    let default_threads = threads_for(&sample_paths).min(files.len().max(1));
    #[cfg(test)]
    let threads = hooks
        .worker_threads
        .map(|n| n.max(1).min(files.len().max(1)))
        .unwrap_or(default_threads);
    #[cfg(not(test))]
    let threads = default_threads;
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(v) = files.get(i) else { return };
                    let outcome = remove_verified_file_handle(
                        v,
                        #[cfg(test)]
                        hooks.on_before_source_disposition_freeze,
                        #[cfg(test)]
                        hooks.on_file_commit_before_delete,
                    );
                    if !matches!(outcome, FileCleanupOutcome::Removed) {
                        log::warn!(
                            "move cleanup: source {} retained ({outcome:?})",
                            v.src.display()
                        );
                    }
                    results.lock().unwrap().push((i, outcome));
                }
            });
        }
    });
    let mut ordered = results.into_inner().unwrap();
    ordered.sort_by_key(|(i, _)| *i);
    let file_outcomes: Vec<(PathBuf, PathBuf, FileCleanupOutcome)> = ordered
        .into_iter()
        .map(|(i, o)| (files[i].src.clone(), files[i].dst.clone(), o))
        .collect();

    let mut dir_outcomes = Vec::with_capacity(dirs.len());
    for d in dirs.iter().rev() {
        let outcome = remove_verified_dir(
            d,
            #[cfg(test)]
            hooks.on_dir_commit_before_delete,
        );
        if matches!(
            outcome,
            DirCleanupOutcome::SkippedReparseOrRedirected
                | DirCleanupOutcome::SkippedChangedIdentity { .. }
                | DirCleanupOutcome::Failed { .. }
        ) {
            log::warn!(
                "move cleanup: folder {} retained ({outcome:?})",
                d.dir.display()
            );
        }
        dir_outcomes.push((d.dir.clone(), outcome));
    }
    CleanupReport {
        files: file_outcomes,
        dirs: dir_outcomes,
    }
}

fn delete_inner(
    paths: &[PathBuf],
    tracker: Arc<Tracker>,
    threads: usize,
    shell_fallback: bool,
) -> anyhow::Result<bool> {
    let mut files = Vec::new();
    let mut links = Vec::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut to_shell = Vec::new();
    for p in paths {
        let m = match std::fs::symlink_metadata(p) {
            Ok(m) => m,
            // with no shell to hand it to, an item that is already gone is simply done
            Err(e) if !shell_fallback && e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                to_shell.push(p.clone());
                continue;
            }
        };
        if is_reparse(&m) {
            if dir_attr(&m) {
                links.push(p.clone())
            } else {
                files.push(p.clone())
            }
        } else if m.is_dir() {
            let (mut f, mut l, mut d) = (Vec::new(), Vec::new(), Vec::new());
            if walk(p, &mut f, &mut l, &mut d).is_err() {
                // can't list it all (access denied somewhere): the shell handles the whole item
                to_shell.push(p.clone());
                continue;
            }
            files.extend(f);
            links.extend(l);
            dirs.extend(d);
        } else {
            files.push(p.clone());
        }
    }
    let total = (files.len() + links.len() + dirs.len()).max(1);
    let done = AtomicUsize::new(0);
    let next = AtomicUsize::new(0);
    let report = |name: Option<String>| {
        let d = done.load(Ordering::Relaxed).min(total);
        (tracker.on_progress)(1000, (d * 1000 / total) as u32, name);
    };
    std::thread::scope(|s| {
        for _ in 0..threads.clamp(1, files.len().max(1)) {
            s.spawn(|| {
                while !tracker.cancel.load(Ordering::Relaxed) {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(f) = files.get(i) else { return };
                    if let Err(e) = remove_file(f) {
                        log::info!("fastdelete: {} ({e})", f.display());
                    }
                    let n = done.fetch_add(1, Ordering::Relaxed);
                    if n % 128 == 0 {
                        report(f.file_name().map(|n| n.to_string_lossy().into_owned()));
                    }
                }
            });
        }
    });
    if tracker.cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }
    for l in &links {
        if let Err(e) = remove_link_or_dir(l) {
            log::info!("fastdelete: link {} ({e})", l.display());
        }
        done.fetch_add(1, Ordering::Relaxed);
    }
    // deepest first: walk order puts parents before their children
    for d in dirs.iter().rev() {
        if let Err(e) = remove_link_or_dir(d) {
            log::info!("fastdelete: dir {} ({e})", d.display());
        }
        done.fetch_add(1, Ordering::Relaxed);
    }
    report(None);
    // whatever is still there goes to the shell (it shows what is wrong, offers elevation)
    let left: Vec<PathBuf> = paths
        .iter()
        .filter(|p| std::fs::symlink_metadata(p).is_ok() && !to_shell.contains(p))
        .cloned()
        .collect();
    to_shell.extend(left);
    let mut ok = true;
    if !shell_fallback {
        return Ok(to_shell.is_empty());
    }
    #[cfg(test)]
    if !to_shell.is_empty() {
        panic!("would hand to the shell: {to_shell:?}");
    }
    if !to_shell.is_empty() {
        ok = crate::fileops::delete_tracked(&to_shell, true, tracker)?;
    }
    let mut parents: Vec<&Path> = paths.iter().filter_map(|p| p.parent()).collect();
    parents.dedup();
    for p in parents {
        crate::shell::notify_updated(p);
    }
    Ok(ok)
}

/// Thread count for deleting under `paths`: SSDs like many at once, spinning disks don't.
pub fn threads_for(paths: &[PathBuf]) -> usize {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    match paths.first().and_then(|p| crate::drives::seek_penalty(p)) {
        Some(true) => 2,
        Some(false) => cores.clamp(2, 16),
        None => cores.clamp(2, 8),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn tracker() -> Arc<Tracker> {
        Arc::new(Tracker::new(
            Box::new(|_, _, _| {}),
            Arc::new(AtomicBool::new(false)),
        ))
    }

    #[test]
    fn deletes_tree_but_not_link_targets() {
        let base = std::env::temp_dir().join(format!("rf-fastdel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let victim = base.join("silinecek");
        let keep = base.join("korunacak");
        std::fs::create_dir_all(victim.join("a/b/c")).unwrap();
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::write(keep.join("önemli.txt"), b"dokunma").unwrap();
        for i in 0..500 {
            std::fs::write(victim.join(format!("a/b/c/f{i}.txt")), b"x").unwrap();
        }
        let ro = victim.join("a/salt-okunur.txt");
        std::fs::write(&ro, b"ro").unwrap();
        let mut perm = std::fs::metadata(&ro).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&ro, perm).unwrap();
        // a junction inside the victim pointing at the folder we must keep (no admin needed)
        let j = victim.join("bağlantı");
        let st = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&j)
            .arg(&keep)
            .output()
            .unwrap();
        assert!(
            st.status.success(),
            "{}",
            String::from_utf8_lossy(&st.stderr)
        );
        let lone = base.join("tek.txt");
        std::fs::write(&lone, b"1").unwrap();
        assert!(delete_permanent(&[victim.clone(), lone.clone()], tracker(), 8).unwrap());
        assert!(!victim.exists() && !lone.exists());
        assert_eq!(std::fs::read(keep.join("önemli.txt")).unwrap(), b"dokunma");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Astra B04-01 (Interim parser review): Pure parser-only tests for `parse_file_stream_info_buffer`
    /// covering valid multi-stream records, truncated fixed headers, truncated `StreamName` payloads,
    /// odd/zero `StreamNameLength`, negative `StreamSize`, misaligned `NextEntryOffset`, overlapping
    /// undersized `NextEntryOffset`, and out-of-bounds `NextEntryOffset`.
    #[test]
    fn b04_01_file_stream_info_parser_rejects_truncated_and_misaligned_records() {
        fn push_record(
            buf: &mut Vec<u8>,
            next_entry_offset: u32,
            utf16_name: &str,
            stream_size: i64,
            pad_to_8: bool,
        ) {
            let name_bytes: Vec<u8> = utf16_name
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            buf.extend_from_slice(&next_entry_offset.to_le_bytes());
            buf.extend_from_slice(&(name_bytes.len() as u32).to_le_bytes());
            buf.extend_from_slice(&stream_size.to_le_bytes());
            buf.extend_from_slice(&stream_size.to_le_bytes()); // StreamAllocationSize
            buf.extend_from_slice(&name_bytes);
            if pad_to_8 {
                while buf.len() % 8 != 0 {
                    buf.push(0);
                }
            }
        }

        // 1. Valid multi-record buffer (unnamed `::$DATA` + two named `$DATA` streams + one non-`$DATA` stream):
        {
            let mut valid = Vec::new();
            // Record 0: "::$DATA" (7 chars = 14 bytes -> 24 + 14 = 38 -> padded to 40)
            push_record(&mut valid, 40, "::$DATA", 1024, true);
            assert_eq!(valid.len(), 40);
            // Record 1: ":Zone.Identifier:$DATA" (22 chars = 44 bytes -> 24 + 44 = 68 -> padded to 72)
            push_record(&mut valid, 72, ":Zone.Identifier:$DATA", 58, true);
            assert_eq!(valid.len(), 112);
            // Record 2: ":CustomTx:$TXF_DATA" (19 chars = 38 bytes -> 24 + 38 = 62 -> padded to 64)
            push_record(&mut valid, 64, ":CustomTx:$TXF_DATA", 16, true);
            assert_eq!(valid.len(), 176);
            // Record 3 (last, NextEntryOffset = 0): ":AuthorNotes:$DATA"
            push_record(&mut valid, 0, ":AuthorNotes:$DATA", 0, false);

            let (named, unsupported) = parse_file_stream_info_buffer(&valid).unwrap();
            assert_eq!(
                named,
                vec![
                    NamedDataStreamInfo {
                        name: "AuthorNotes".into(),
                        size: 0
                    },
                    NamedDataStreamInfo {
                        name: "Zone.Identifier".into(),
                        size: 58
                    },
                ]
            );
            assert_eq!(unsupported, vec![":CustomTx:$TXF_DATA".to_string()]);
        }

        // 2. Empty buffer and truncated fixed headers (< 24 bytes):
        assert!(
            parse_file_stream_info_buffer(&[]).is_err(),
            "empty buffer must fail"
        );
        assert!(
            parse_file_stream_info_buffer(&[0u8; 12]).is_err(),
            "12-byte truncated header must fail"
        );
        assert!(
            parse_file_stream_info_buffer(&[0u8; 23]).is_err(),
            "23-byte truncated header must fail"
        );

        // 3. Truncated StreamName payload (24-byte header claims 20 bytes of name, only 10 present):
        {
            let mut trunc_name = Vec::new();
            trunc_name.extend_from_slice(&0u32.to_le_bytes()); // NextEntryOffset = 0
            trunc_name.extend_from_slice(&20u32.to_le_bytes()); // StreamNameLength = 20
            trunc_name.extend_from_slice(&0i64.to_le_bytes());
            trunc_name.extend_from_slice(&0i64.to_le_bytes());
            trunc_name.extend_from_slice(&[0x41u8; 10]); // truncated!
            assert!(
                parse_file_stream_info_buffer(&trunc_name).is_err(),
                "truncated StreamName payload must fail"
            );
        }

        // 4. Zero StreamNameLength and odd StreamNameLength (non-UTF16 byte count):
        {
            let mut zero_len = vec![0u8; 32];
            zero_len[4..8].copy_from_slice(&0u32.to_le_bytes());
            assert!(
                parse_file_stream_info_buffer(&zero_len).is_err(),
                "zero StreamNameLength must fail"
            );

            let mut odd_len = vec![0u8; 32];
            odd_len[4..8].copy_from_slice(&5u32.to_le_bytes());
            assert!(
                parse_file_stream_info_buffer(&odd_len).is_err(),
                "odd StreamNameLength must fail"
            );
        }

        // 5. Negative StreamSize:
        {
            let mut neg_size = Vec::new();
            push_record(&mut neg_size, 0, ":Bad:$DATA", -1, true);
            assert!(
                parse_file_stream_info_buffer(&neg_size).is_err(),
                "negative StreamSize must fail"
            );
        }

        // 6. Misaligned NextEntryOffset (38 bytes instead of 8-byte aligned 40):
        {
            let mut misaligned = Vec::new();
            push_record(&mut misaligned, 38, "::$DATA", 10, false); // 24 + 14 = 38 (not % 8 == 0!)
            push_record(&mut misaligned, 0, ":Notes:$DATA", 5, false);
            assert!(
                parse_file_stream_info_buffer(&misaligned).is_err(),
                "non-8-byte-aligned NextEntryOffset (38) must fail"
            );
        }

        // 7. Overlapping / undersized NextEntryOffset (32 < 24 + 14 = 38, even though 32 % 8 == 0):
        {
            let mut overlapping = Vec::new();
            push_record(&mut overlapping, 32, "::$DATA", 10, true);
            push_record(&mut overlapping, 0, ":Notes:$DATA", 5, true);
            assert!(
                parse_file_stream_info_buffer(&overlapping).is_err(),
                "overlapping NextEntryOffset < 24 + StreamNameLength must fail"
            );
        }

        // 8. Out-of-bounds NextEntryOffset pointing past buffer or into truncated second header:
        {
            let mut oob = Vec::new();
            push_record(&mut oob, 40, "::$DATA", 10, true); // 40 bytes total, so next_off=40 has 0 bytes left!
            assert!(
                parse_file_stream_info_buffer(&oob).is_err(),
                "NextEntryOffset pointing to end of buffer with no second header must fail"
            );
            oob.extend_from_slice(&[0u8; 16]); // only 16 bytes for second header (< 24)
            assert!(
                parse_file_stream_info_buffer(&oob).is_err(),
                "NextEntryOffset pointing into truncated second header must fail"
            );
        }
    }
}
