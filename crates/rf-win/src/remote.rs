//! A server's items, FTP or SFTP alike: what the app does to them asks here, and the address says which one does it (issue 1379).
//!
//! Checkpoint A-v2 / A04 Safety Policy:
//! - Automatic local source deletion for remote FTP/SFTP `Move` is **hard-disabled** in this release track.
//! - Intra-batch duplicate target basenames (exact and case-insensitive) and pre-existing remote targets are
//!   rejected BEFORE uploading any bytes so nothing is silently overwritten or collided.
//! - Uploads stream-hash from a single non-reparse source handle, detect mid-read local mutations, verify
//!   empty directories exist remotely, surface NTFS ADS non-preservation notices, and fail on readback
//!   SHA-256 mismatches (files > 64 MiB are explicitly reported as unverified instead of silently passing).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::{ftp, sftp};

fn is_sftp(url: &str) -> bool {
    sftp::is_sftp(Path::new(url))
}

/// Snapshot identity of an open local file handle used to detect mid-read mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalHandleStamp {
    pub volume_serial: u32,
    pub file_index_high: u32,
    pub file_index_low: u32,
    pub byte_len: u64,
    pub mtime_100ns: u64,
}

/// Captures `(volume_serial, file_index, byte_len, mtime_100ns)` directly from an open handle.
pub fn local_handle_stamp(file: &std::fs::File) -> std::io::Result<LocalHandleStamp> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.map_err(
            |e| std::io::Error::other(format!("GetFileInformationByHandle failed: {e}")),
        )?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to upload reparse point / symlink",
            ));
        }
        let byte_len = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
        let mtime_100ns = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
            | (info.ftLastWriteTime.dwLowDateTime as u64);
        Ok(LocalHandleStamp {
            volume_serial: info.dwVolumeSerialNumber,
            file_index_high: info.nFileIndexHigh,
            file_index_low: info.nFileIndexLow,
            byte_len,
            mtime_100ns,
        })
    }
    #[cfg(not(windows))]
    {
        let meta = file.metadata()?;
        let mtime_100ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| (d.as_nanos() / 100) as u64);
        Ok(LocalHandleStamp {
            volume_serial: 0,
            file_index_high: 0,
            file_index_low: 0,
            byte_len: meta.len(),
            mtime_100ns,
        })
    }
}

/// Returns true if `path` has any NTFS named alternate data stream (such as `:Zone.Identifier:$DATA`).
pub fn has_ntfs_ads(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Storage::FileSystem::{
            FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard,
            WIN32_FIND_STREAM_DATA,
        };
        use windows::core::PCWSTR;

        let wide_path: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut data = WIN32_FIND_STREAM_DATA::default();
        let Ok(handle) = (unsafe {
            FindFirstStreamW(
                PCWSTR(wide_path.as_ptr()),
                FindStreamInfoStandard,
                (&mut data as *mut WIN32_FIND_STREAM_DATA).cast(),
                Some(0),
            )
        }) else {
            return false;
        };
        let mut found = false;
        loop {
            let len = data
                .cStreamName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(data.cStreamName.len());
            let name = String::from_utf16_lossy(&data.cStreamName[..len]);
            if !name.is_empty() && !name.eq_ignore_ascii_case("::$DATA") {
                found = true;
                break;
            }
            if unsafe { FindNextStreamW(handle, (&mut data as *mut WIN32_FIND_STREAM_DATA).cast()) }
                .is_err()
            {
                break;
            }
        }
        unsafe {
            let _ = FindClose(handle);
        }
        found
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Opens a local regular file once with `FILE_FLAG_OPEN_REPARSE_POINT` (rejecting symlinks/reparse points).
fn open_local_regular_file(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE (allows detecting concurrent mutation!)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT_RAW)
            .open(path)?;
        let _ = local_handle_stamp(&f)?;
        Ok(f)
    }
    #[cfg(not(windows))]
    {
        std::fs::File::open(path)
    }
}

/// Deletes `url`: a file, or a directory with all it holds.
pub fn delete(url: &str, is_dir: bool) -> std::io::Result<()> {
    if is_sftp(url) {
        sftp::delete(url, is_dir)
    } else {
        ftp::delete(url, is_dir)
    }
}

/// Renames `url` to `new_name` in the same folder.
pub fn rename(url: &str, new_name: &str) -> std::io::Result<()> {
    if is_sftp(url) {
        sftp::rename(url, new_name)
    } else {
        ftp::rename(url, new_name)
    }
}

/// Makes the folder `name` inside `dir_url`.
pub fn make_dir(dir_url: &str, name: &str) -> std::io::Result<()> {
    if is_sftp(dir_url) {
        sftp::make_dir(dir_url, name)
    } else {
        ftp::make_dir(dir_url, name)
    }
}

/// Makes an empty file `name` in `dir_url`. On SFTP uses exclusive `CREATE|EXCLUDE`; on FTP uses
/// direct `FtpOpenFileW` + staged non-clobbering rename with ZERO `%TEMP%` staging (A04).
pub fn new_file(dir_url: &str, name: &str) -> std::io::Result<()> {
    if is_sftp(dir_url) {
        return sftp::new_file(dir_url, name);
    }
    ftp::create_empty_file_exclusive(dir_url, name)
}

/// Checks whether a remote file or folder exists at `url`.
pub fn exists(url: &str) -> std::io::Result<bool> {
    if is_sftp(url) {
        sftp::exists(url)
    } else {
        ftp::exists(url)
    }
}

/// Checks whether a remote directory specifically exists at `url`.
pub fn dir_exists(url: &str) -> std::io::Result<bool> {
    if is_sftp(url) {
        sftp::dir_exists(url)
    } else {
        ftp::dir_exists(url)
    }
}

/// Checks for exact and case-insensitive duplicate target basenames within a single upload batch.
pub fn find_duplicate_batch_basenames(sources: &[PathBuf]) -> Vec<String> {
    let mut seen_lower = HashSet::new();
    let mut dups = Vec::new();
    for s in sources {
        if let Some(name) = s.file_name().and_then(|n| n.to_str()) {
            let key = name.to_lowercase();
            if !seen_lower.insert(key) {
                dups.push(name.to_string());
            }
        }
    }
    dups
}

/// Pre-checks whether any source leaf name already exists inside `dest_dir_url` so existing remote
/// files are never silently truncated.
pub fn find_existing_targets(
    sources: &[PathBuf],
    dest_dir_url: &str,
) -> std::io::Result<Vec<String>> {
    let mut existing = Vec::new();
    for s in sources {
        if let Some(name) = s.file_name().and_then(|n| n.to_str()) {
            let child = child_url(dest_dir_url, name);
            if exists(&child)? {
                existing.push(name.to_string());
            }
        }
    }
    Ok(existing)
}

/// Strips any `user[:pass]@` credentials from a remote URL or authority string before
/// emitting it in errors or diagnostics, returning `scheme://host[:port]/path` (or
/// `host[:port]/path` for bare authority strings). Match the FTP and SFTP parsers:
/// only a normalized slash ends the authority. Both `?` and `#` can be part of a
/// password before the last `@` (P1-01).
pub fn redact_remote_url(url: &str) -> String {
    let normalized = url.replace('\\', "/");
    let (prefix, rest) = match normalized.find("://") {
        Some(idx) => (&normalized[..idx + 3], &normalized[idx + 3..]),
        None => ("", normalized.as_str()),
    };
    let auth_end = rest.find('/').unwrap_or(rest.len());
    let (authority, suffix) = rest.split_at(auth_end);
    let hostport = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    format!("{prefix}{hostport}{suffix}")
}

/// Joins a child name onto an FTP or SFTP directory URL.
pub fn child_url(dir_url: &str, name: &str) -> String {
    format!(
        "{}/{name}",
        dir_url.replace('\\', "/").trim_end_matches('/')
    )
}

/// Maximum per-file size read back for cryptographic SHA-256 verification.
/// Larger files are uploaded and explicitly reported as unverified (never silently marked verified).
pub const MAX_REMOTE_VERIFY_BYTES: u64 = 64 * 1024 * 1024;

/// Per-item verification outcome returned by [`upload_and_verify_batch_with`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemVerifyStatus {
    VerifiedSha256,
    VerifiedEmptyDir,
    UnverifiedSizeCapExceeded { byte_len: u64 },
}

/// Aggregate result of an atomic-checked, stream-hashed remote batch upload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteBatchReport {
    pub files_verified: usize,
    pub empty_dirs_verified: usize,
    pub unverified_large_files: Vec<String>,
    pub ads_sources_count: usize,
    pub local_deletion_disabled_by_policy: bool,
}

impl RemoteBatchReport {
    /// Formats bilingual EN/AR notices when Move preserved sources, files exceeded the 64 MiB
    /// readback cap, or NTFS alternate data streams (ADS) could not be preserved remotely.
    pub fn user_warning(&self, is_move: bool, is_rtl: bool) -> Option<String> {
        let mut lines = Vec::new();
        if is_move {
            if is_rtl {
                lines.push("تم تنفيذ النقل إلى الخادم البعيد كنسخة مُتحقق منها فقط، وتم الاحتفاظ بجميع الملفات المحلية الأصلية لحماية بياناتك.".to_string());
            } else {
                lines.push("Remote Move is executed safely as Copy-only in this release. All original local files were preserved.".to_string());
            }
        }
        if !self.unverified_large_files.is_empty() {
            let n = self.unverified_large_files.len();
            if is_rtl {
                lines.push(format!("تحذير: {n} ملف(ات) تجاوزت حد التحقق (64 MiB) وتم رفعها دون التحقق الكامل من بصمة SHA-256."));
            } else {
                lines.push(format!(
                    "Warning: {n} file(s) exceeded the 64 MiB readback verification cap and were NOT fully SHA-256 verified: {}",
                    self.unverified_large_files.join(", ")
                ));
            }
        }
        if self.ads_sources_count > 0 {
            let n = self.ads_sources_count;
            if is_rtl {
                lines.push(format!("ملاحظة: {n} ملف(ات) تحتوي على تدفقات NTFS البديلة (مثل Zone.Identifier) ولن تُحفظ على خادم FTP/SFTP."));
            } else {
                lines.push(format!(
                    "Notice: {n} local source file(s) contained NTFS alternate data streams (e.g., Zone.Identifier) which are not preserved on FTP/SFTP."
                ));
            }
        }
        (!lines.is_empty()).then(|| lines.join("\n\n"))
    }
}

/// Result of post-upload verification for a remote `Move` operation.
/// Per Override #2 and Codex A04: automatic local deletion after remote Move is disabled in this release track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteMoveVerification {
    Verified {
        files_verified: usize,
    },
    PreservedLocalSource {
        reason: String,
        unverified_files: usize,
    },
}

/// Returns `false` unconditionally in this release track (Codex A04):
/// automatic local source deletion after remote FTP/SFTP Move is hard-disabled.
pub fn may_delete_local_after_remote_move(_v: &RemoteMoveVerification) -> bool {
    false
}

/// Computes SHA-256 of a local file.
pub fn sha256_local_file(path: &Path) -> std::io::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// Transport abstraction allowing deterministic offline adversarial tests of [`upload_and_verify_batch_with`].
pub trait RemoteTransport {
    fn exists(&mut self, url: &str) -> std::io::Result<bool>;
    fn dir_exists(&mut self, url: &str) -> std::io::Result<bool>;
    fn make_dir(&mut self, parent_url: &str, name: &str) -> std::io::Result<()>;
    fn upload_file_handle_hashed(
        &mut self,
        file: &mut std::fs::File,
        remote_file_url: &str,
    ) -> std::io::Result<([u8; 32], u64)>;
    fn remote_file_sha256(
        &mut self,
        url: &str,
        max_bytes: u64,
    ) -> std::io::Result<Option<[u8; 32]>>;
}

struct LiveTransport;

impl RemoteTransport for LiveTransport {
    fn exists(&mut self, url: &str) -> std::io::Result<bool> {
        exists(url)
    }

    fn dir_exists(&mut self, url: &str) -> std::io::Result<bool> {
        dir_exists(url)
    }

    fn make_dir(&mut self, parent_url: &str, name: &str) -> std::io::Result<()> {
        make_dir(parent_url, name)
    }

    fn upload_file_handle_hashed(
        &mut self,
        file: &mut std::fs::File,
        remote_file_url: &str,
    ) -> std::io::Result<([u8; 32], u64)> {
        if is_sftp(remote_file_url) {
            sftp::upload_file_handle_hashed(file, remote_file_url)
        } else {
            ftp::upload_file_handle_hashed(file, remote_file_url)
        }
    }

    fn remote_file_sha256(
        &mut self,
        url: &str,
        max_bytes: u64,
    ) -> std::io::Result<Option<[u8; 32]>> {
        if is_sftp(url) {
            sftp::remote_file_sha256(url, max_bytes)
        } else {
            ftp::remote_file_sha256(url, max_bytes)
        }
    }
}

fn upload_and_verify_item_with(
    transport: &mut dyn RemoteTransport,
    local: &Path,
    dest_dir_url: &str,
    max_verify_bytes: u64,
    report: &mut RemoteBatchReport,
    depth: u32,
) -> std::io::Result<()> {
    if depth > 64 {
        return Err(std::io::Error::other(
            "directory nesting too deep for remote upload",
        ));
    }
    let name = local.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid local name: {}", local.display()),
        )
    })?;
    let meta = std::fs::symlink_metadata(local)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to upload symlink: {}", local.display()),
        ));
    }
    let remote_url = child_url(dest_dir_url, name);
    if meta.is_dir() {
        if let Err(mk_err) = transport.make_dir(dest_dir_url, name)
            && !transport.dir_exists(&remote_url).unwrap_or(false)
        {
            return Err(mk_err);
        }
        let mut child_count = 0usize;
        let mut child_paths = Vec::new();
        for entry in std::fs::read_dir(local)? {
            let e = entry?;
            child_paths.push(e.path());
            child_count += 1;
        }
        let dups = find_duplicate_batch_basenames(&child_paths);
        if !dups.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "duplicate target basename(s) inside '{}': {}",
                    local.display(),
                    dups.join(", ")
                ),
            ));
        }
        for cp in child_paths {
            upload_and_verify_item_with(
                transport,
                &cp,
                &remote_url,
                max_verify_bytes,
                report,
                depth + 1,
            )?;
        }
        if child_count == 0 {
            if !transport.dir_exists(&remote_url)? {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "empty directory missing on remote server after creation: {}",
                        redact_remote_url(&remote_url)
                    ),
                ));
            }
            report.empty_dirs_verified += 1;
        }
        return Ok(());
    }

    if has_ntfs_ads(local) {
        report.ads_sources_count += 1;
    }
    let mut file = open_local_regular_file(local)?;
    let (stream_digest, uploaded_len) =
        transport.upload_file_handle_hashed(&mut file, &remote_url)?;
    if uploaded_len > max_verify_bytes {
        report.unverified_large_files.push(name.to_string());
        return Ok(());
    }
    match transport.remote_file_sha256(&remote_url, max_verify_bytes)? {
        Some(remote_digest) if remote_digest == stream_digest => {
            report.files_verified += 1;
            Ok(())
        }
        Some(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "remote SHA-256 content mismatch for '{name}' (equal-size or corrupted upload rejected)"
            ),
        )),
        None => Err(std::io::Error::other(format!(
            "remote SHA-256 verification unavailable for '{name}' (size {uploaded_len} <= cap {max_verify_bytes})"
        ))),
    }
}

/// Validates intra-batch duplicate basenames and pre-existing remote targets, uploads every source
/// using single-handle stream hashing, verifies readback SHA-256 (<= `max_verify_bytes`), verifies
/// empty directories exist remotely, and records NTFS ADS / >64 MiB notices.
pub fn upload_and_verify_batch_with(
    transport: &mut dyn RemoteTransport,
    sources: &[PathBuf],
    dest_dir_url: &str,
    max_verify_bytes: u64,
) -> std::io::Result<RemoteBatchReport> {
    let dups = find_duplicate_batch_basenames(sources);
    if !dups.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "duplicate target basename(s) in upload batch: {}",
                dups.join(", ")
            ),
        ));
    }
    let mut existing = Vec::new();
    for s in sources {
        if let Some(name) = s.file_name().and_then(|n| n.to_str()) {
            let child = child_url(dest_dir_url, name);
            if transport.exists(&child)? {
                existing.push(name.to_string());
            }
        }
    }
    if !existing.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "remote target(s) already exist; refusing silent overwrite: {}",
                existing.join(", ")
            ),
        ));
    }
    let mut report = RemoteBatchReport {
        local_deletion_disabled_by_policy: true,
        ..RemoteBatchReport::default()
    };
    for s in sources {
        upload_and_verify_item_with(transport, s, dest_dir_url, max_verify_bytes, &mut report, 0)?;
    }
    Ok(report)
}

/// Live entry point used by Status Center for both remote `Copy` and remote `Move`.
pub fn upload_and_verify_batch(
    sources: &[PathBuf],
    dest_dir_url: &str,
) -> std::io::Result<RemoteBatchReport> {
    let mut transport = LiveTransport;
    upload_and_verify_batch_with(
        &mut transport,
        sources,
        dest_dir_url,
        MAX_REMOTE_VERIFY_BYTES,
    )
}

/// Legacy single-tree verified upload helper (always preserves local source under A04 policy).
pub fn upload_tree_verified(
    local: &Path,
    dir_url: &str,
    max_verify_bytes: u64,
) -> std::io::Result<RemoteMoveVerification> {
    let mut transport = LiveTransport;
    let report = upload_and_verify_batch_with(
        &mut transport,
        &[local.to_path_buf()],
        dir_url,
        max_verify_bytes,
    )?;
    Ok(RemoteMoveVerification::PreservedLocalSource {
        reason: report
            .user_warning(true, false)
            .unwrap_or_else(|| "local source preserved by A04 policy".into()),
        unverified_files: report.unverified_large_files.len(),
    })
}

/// Downloads the file `url` to `dest`.
pub fn download(url: &str, dest: &Path) -> std::io::Result<()> {
    if is_sftp(url) {
        sftp::download(url, dest)
    } else {
        ftp::download(url, dest)
    }
}

/// Downloads `url` into `dest_dir` under its own name: a file, or a folder with all it holds. Returns what was made.
pub fn download_into(url: &str, is_dir: bool, dest_dir: &Path) -> std::io::Result<PathBuf> {
    if is_sftp(url) {
        sftp::download_into(url, is_dir, dest_dir)
    } else {
        ftp::download_into(url, is_dir, dest_dir)
    }
}

/// [`download_into`], saying which server paths inside the item did not come down. Only SFTP knows: on FTP the list is empty.
pub fn download_checked(
    url: &str,
    is_dir: bool,
    dest_dir: &Path,
) -> std::io::Result<sftp::Fetched> {
    if is_sftp(url) {
        sftp::download_checked(url, is_dir, dest_dir)
    } else {
        ftp::download_into(url, is_dir, dest_dir).map(|path| sftp::Fetched {
            path,
            left_out: Vec::new(),
        })
    }
}

/// Uploads a local file into the remote folder `dir_url`.
pub fn upload(local: &Path, dir_url: &str) -> std::io::Result<()> {
    if is_sftp(dir_url) {
        sftp::upload(local, dir_url)
    } else {
        ftp::upload(local, dir_url)
    }
}

/// Uploads a local file or folder, with all it holds, into the remote folder `dir_url`.
pub fn upload_tree(local: &Path, dir_url: &str) -> std::io::Result<()> {
    if is_sftp(dir_url) {
        sftp::upload_tree(local, dir_url)
    } else {
        ftp::upload_tree(local, dir_url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::collections::{HashMap, HashSet};
    use std::io::Read;

    struct MockRemote {
        files: HashMap<String, Vec<u8>>,
        dirs: HashSet<String>,
        corrupt_readback: Option<Vec<u8>>,
        mutate_source_after_open: Option<PathBuf>,
        drop_empty_dir: bool,
        upload_calls: usize,
    }

    impl MockRemote {
        fn new() -> Self {
            let mut dirs = HashSet::new();
            dirs.insert("sftp://mock/out".to_string());
            Self {
                files: HashMap::new(),
                dirs,
                corrupt_readback: None,
                mutate_source_after_open: None,
                drop_empty_dir: false,
                upload_calls: 0,
            }
        }
    }

    impl RemoteTransport for MockRemote {
        fn exists(&mut self, url: &str) -> std::io::Result<bool> {
            Ok(self.files.contains_key(url) || self.dirs.contains(url))
        }

        fn dir_exists(&mut self, url: &str) -> std::io::Result<bool> {
            Ok(self.dirs.contains(url))
        }

        fn make_dir(&mut self, parent_url: &str, name: &str) -> std::io::Result<()> {
            if !self.drop_empty_dir {
                self.dirs.insert(child_url(parent_url, name));
            }
            Ok(())
        }

        fn upload_file_handle_hashed(
            &mut self,
            file: &mut std::fs::File,
            remote_file_url: &str,
        ) -> std::io::Result<([u8; 32], u64)> {
            self.upload_calls += 1;
            let pre = local_handle_stamp(file)?;
            let mut data = Vec::new();
            file.read_to_end(&mut data)?;
            if let Some(p) = self.mutate_source_after_open.take() {
                std::fs::write(&p, b"MUTATED-MID-UPLOAD-BYTES!")?;
            }
            let post = local_handle_stamp(file)?;
            if post != pre || data.len() as u64 != pre.byte_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "local source file changed during upload",
                ));
            }
            let digest: [u8; 32] = Sha256::digest(&data).into();
            let stored = self.corrupt_readback.clone().unwrap_or(data.clone());
            self.files.insert(remote_file_url.to_string(), stored);
            Ok((digest, data.len() as u64))
        }

        fn remote_file_sha256(
            &mut self,
            url: &str,
            max_bytes: u64,
        ) -> std::io::Result<Option<[u8; 32]>> {
            let Some(bytes) = self.files.get(url) else {
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));
            };
            if bytes.len() as u64 > max_bytes {
                return Ok(None);
            }
            Ok(Some(Sha256::digest(bytes).into()))
        }
    }

    fn test_root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("rf-remote-a04-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn remote_move_delete_gate_is_hard_disabled_by_a04_policy() {
        assert!(!may_delete_local_after_remote_move(
            &RemoteMoveVerification::Verified { files_verified: 99 }
        ));
        assert!(!may_delete_local_after_remote_move(
            &RemoteMoveVerification::PreservedLocalSource {
                reason: "policy".into(),
                unverified_files: 1,
            }
        ));
    }

    #[test]
    fn duplicate_batch_basenames_and_existing_targets_abort_before_upload() {
        let root = test_root("dups");
        let a = root.join("a");
        let b = root.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let f1 = a.join("Report.txt");
        let f2 = b.join("report.txt");
        std::fs::write(&f1, b"one").unwrap();
        std::fs::write(&f2, b"two").unwrap();

        let mut mock = MockRemote::new();
        let err = upload_and_verify_batch_with(
            &mut mock,
            &[f1.clone(), f2],
            "sftp://mock/out",
            MAX_REMOTE_VERIFY_BYTES,
        )
        .expect_err("case-insensitive duplicate basenames must abort");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(mock.upload_calls, 0);

        mock.files.insert(
            "sftp://mock/out/Report.txt".to_string(),
            b"existing".to_vec(),
        );
        let err2 = upload_and_verify_batch_with(
            &mut mock,
            &[f1],
            "sftp://mock/out",
            MAX_REMOTE_VERIFY_BYTES,
        )
        .expect_err("pre-existing remote file must abort without overwrite");
        assert_eq!(err2.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(mock.upload_calls, 0);
        assert_eq!(mock.files["sftp://mock/out/Report.txt"], b"existing");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn equal_size_different_bytes_readback_mismatch_fails_copy() {
        let root = test_root("mismatch");
        let f = root.join("data.bin");
        std::fs::write(&f, b"ABCDEFGH").unwrap();
        let mut mock = MockRemote::new();
        mock.corrupt_readback = Some(b"ABCDEXYZ".to_vec()); // exact same 8 bytes length!
        let err = upload_and_verify_batch_with(
            &mut mock,
            &[f.clone()],
            "sftp://mock/out",
            MAX_REMOTE_VERIFY_BYTES,
        )
        .expect_err("equal-size corrupted readback must fail");
        assert!(err.to_string().contains("mismatch"), "{err}");
        assert!(f.exists(), "local source must remain untouched");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn post_read_source_mutation_is_detected_and_rejected() {
        let root = test_root("mutate");
        let f = root.join("live.log");
        std::fs::write(&f, b"initial").unwrap();
        let mut mock = MockRemote::new();
        mock.mutate_source_after_open = Some(f.clone());
        let err = upload_and_verify_batch_with(
            &mut mock,
            &[f.clone()],
            "sftp://mock/out",
            MAX_REMOTE_VERIFY_BYTES,
        )
        .expect_err("mid-upload source mutation must fail");
        assert!(err.to_string().contains("changed"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn oversized_file_empty_dir_and_ads_notice_are_reported_honestly() {
        let root = test_root("cap-empty-ads");
        let big = root.join("big.bin");
        std::fs::write(&big, vec![0x42u8; 2048]).unwrap();
        let empty = root.join("empty_sub");
        std::fs::create_dir_all(&empty).unwrap();
        #[cfg(windows)]
        {
            let mut ads = big.as_os_str().to_owned();
            ads.push(":Zone.Identifier:$DATA");
            std::fs::write(Path::new(&ads), "[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
        }

        let mut mock = MockRemote::new();
        // Low verification cap simulates > 64 MiB file exceeding readback hash limit.
        let report = upload_and_verify_batch_with(
            &mut mock,
            &[big.clone(), empty.clone()],
            "sftp://mock/out",
            1024,
        )
        .expect("upload should succeed with honest unverified warning");
        assert_eq!(report.files_verified, 0);
        assert_eq!(report.unverified_large_files, vec!["big.bin"]);
        assert_eq!(report.empty_dirs_verified, 1);
        assert!(report.local_deletion_disabled_by_policy);
        #[cfg(windows)]
        assert_eq!(report.ads_sources_count, 1);
        let warn = report.user_warning(true, false).unwrap();
        assert!(
            warn.contains("Copy-only") && warn.contains("big.bin"),
            "{warn}"
        );
        #[cfg(windows)]
        assert!(warn.contains("alternate data streams"), "{warn}");
        assert!(big.exists(), "local source must be preserved on Move");

        // Missing empty directory on remote must fail verification.
        let mut mock_drop = MockRemote::new();
        mock_drop.drop_empty_dir = true;
        let err = upload_and_verify_batch_with(
            &mut mock_drop,
            &[empty],
            "sftp://mock/out",
            MAX_REMOTE_VERIFY_BYTES,
        )
        .expect_err("missing remote empty dir must fail verification");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn child_url_normalizes_slashes() {
        assert_eq!(
            child_url(r"ftp://h:21\dir\", "a.txt"),
            "ftp://h:21/dir/a.txt"
        );
        assert_eq!(child_url("sftp://h/pub", "b.bin"), "sftp://h/pub/b.bin");
    }

    #[test]
    fn p1_01_redact_remote_url_strips_userinfo_with_special_chars() {
        assert_eq!(
            redact_remote_url("ftp://user:p@ss:123@host.example:2121/pub/file.bin"),
            "ftp://host.example:2121/pub/file.bin"
        );
        assert_eq!(
            redact_remote_url("sftp://synth_user:p@ss:123%40sec@127.0.0.1:22/dir/sub"),
            "sftp://127.0.0.1:22/dir/sub"
        );
        assert_eq!(
            redact_remote_url(r"ftp://synth_user:p@ss:123@127.0.0.1:21\dir\file.txt"),
            "ftp://127.0.0.1:21/dir/file.txt"
        );
        assert_eq!(
            redact_remote_url("ftp://only_user@host.example/path"),
            "ftp://host.example/path"
        );
        assert_eq!(
            redact_remote_url("ftp://host.example:21/dir/a@b.txt"),
            "ftp://host.example:21/dir/a@b.txt"
        );
        assert_eq!(
            redact_remote_url("ftp://user:p@ss@host.example?x=1"),
            "ftp://host.example?x=1"
        );
        assert_eq!(
            redact_remote_url("user:p@ss:123@host.example:21/path"),
            "host.example:21/path"
        );
    }

    #[test]
    fn p1_01_redacts_question_and_hash_in_credentials() {
        for scheme in ["ftp", "sftp"] {
            for password in ["first?last", "first#last", "first@mid?#last"] {
                let url = format!("{scheme}://user:{password}@host.example:2121/dir/a@b.txt");
                assert_eq!(
                    redact_remote_url(&url),
                    format!("{scheme}://host.example:2121/dir/a@b.txt")
                );
            }
        }
    }

    #[test]
    fn p1_01_missing_empty_dir_error_redacts_credentials() {
        let root = test_root("p1-01-empty-dir-redact");
        let empty = root.join("empty_sub");
        std::fs::create_dir_all(&empty).unwrap();

        let user_tok = "SYNTH_USER_ALPHA_77";
        let pass_tok = "p@ss:123%40?#SYNTH_SECRET_OMEGA_99";
        let dest = format!("sftp://{user_tok}:{pass_tok}@mock.local:2222/out");

        let mut mock_drop = MockRemote::new();
        mock_drop.drop_empty_dir = true;
        let err =
            upload_and_verify_batch_with(&mut mock_drop, &[empty], &dest, MAX_REMOTE_VERIFY_BYTES)
                .expect_err("missing remote empty dir must fail verification");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        let msg = err.to_string();
        assert!(msg.contains("empty directory missing"), "{msg}");
        assert!(
            msg.contains("sftp://mock.local:2222/out/empty_sub"),
            "{msg}"
        );
        assert!(!msg.contains(user_tok), "username leaked in error: {msg}");
        assert!(!msg.contains(pass_tok), "password leaked in error: {msg}");
        assert!(
            !msg.contains("SYNTH_SECRET_OMEGA_99"),
            "secret leaked: {msg}"
        );
        assert!(!msg.contains("p@ss"), "password fragment leaked: {msg}");
        assert!(
            !msg.contains("%40"),
            "encoded password fragment leaked: {msg}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
