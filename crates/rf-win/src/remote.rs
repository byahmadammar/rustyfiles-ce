//! A server's items, FTP or SFTP alike: what the app does to them asks here, and the address says which one does it (issue 1379).

use std::path::{Path, PathBuf};

use crate::{ftp, sftp};

fn is_sftp(url: &str) -> bool {
    sftp::is_sftp(Path::new(url))
}

/// Deletes `url`: a file, or a folder with all it holds.
pub fn delete(url: &str, is_dir: bool) -> std::io::Result<()> {
    if is_sftp(url) { sftp::delete(url, is_dir) } else { ftp::delete(url, is_dir) }
}

/// Renames `url` to `new_name` in the same folder.
pub fn rename(url: &str, new_name: &str) -> std::io::Result<()> {
    if is_sftp(url) { sftp::rename(url, new_name) } else { ftp::rename(url, new_name) }
}

/// Makes the folder `name` inside `dir_url`.
pub fn make_dir(dir_url: &str, name: &str) -> std::io::Result<()> {
    if is_sftp(dir_url) { sftp::make_dir(dir_url, name) } else { ftp::make_dir(dir_url, name) }
}

/// Makes an empty file `name` in `dir_url`. On SFTP uses exclusive create; on FTP pre-checks
/// existence so existing remote files are never silently truncated.
pub fn new_file(dir_url: &str, name: &str) -> std::io::Result<()> {
    if is_sftp(dir_url) {
        return sftp::new_file(dir_url, name);
    }
    let target_url = ftp::child_url(dir_url, name);
    if ftp::exists(&target_url)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("remote file already exists: {target_url}"),
        ));
    }
    let tmp = std::env::temp_dir().join(format!("rustyfiles-new-{}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    let file = tmp.join(name);
    std::fs::write(&file, b"")?;
    let r = ftp::upload(&file, dir_url);
    let _ = std::fs::remove_file(&file);
    r
}

/// Checks whether a remote file or folder exists at `url`.
pub fn exists(url: &str) -> std::io::Result<bool> {
    if is_sftp(url) { sftp::exists(url) } else { ftp::exists(url) }
}

/// Pre-checks whether any source leaf name already exists inside `dest_dir_url` so existing remote
/// files are never silently truncated.
pub fn find_existing_targets(sources: &[PathBuf], dest_dir_url: &str) -> std::io::Result<Vec<String>> {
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

/// Joins a child name onto an FTP or SFTP directory URL.
pub fn child_url(dir_url: &str, name: &str) -> String {
    format!("{}/{name}", dir_url.replace('\\', "/").trim_end_matches('/'))
}

/// Maximum per-file size read back for cryptographic SHA-256 verification before a remote Move may
/// delete its local source. Larger files degrade safely to Copy-only (preserving the local source).
pub const MAX_REMOTE_VERIFY_BYTES: u64 = 64 * 1024 * 1024;

/// Result of post-upload verification for a remote `Move` operation.
/// Per Override #2: `remote_len == local_len` alone is NEVER sufficient proof of content integrity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteMoveVerification {
    Verified { files_verified: usize },
    PreservedLocalSource { reason: String, unverified_files: usize },
}

/// Returns true ONLY when every uploaded file passed cryptographic content verification.
pub fn may_delete_local_after_remote_move(v: &RemoteMoveVerification) -> bool {
    matches!(v, RemoteMoveVerification::Verified { .. })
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

fn remote_file_sha256(url: &str, max_bytes: u64) -> std::io::Result<Option<[u8; 32]>> {
    if is_sftp(url) {
        sftp::remote_file_sha256(url, max_bytes)
    } else {
        ftp::remote_file_sha256(url, max_bytes)
    }
}

fn verify_tree_against_remote(
    local: &Path,
    remote_dir_url: &str,
    max_verify_bytes: u64,
    verified: &mut usize,
    unverified: &mut usize,
    first_reason: &mut Option<String>,
) {
    let Some(name) = local.file_name().and_then(|n| n.to_str()) else {
        *unverified += 1;
        first_reason.get_or_insert_with(|| format!("invalid local name: {}", local.display()));
        return;
    };
    let remote_item = child_url(remote_dir_url, name);
    if local.is_dir() {
        let Ok(rd) = std::fs::read_dir(local) else {
            *unverified += 1;
            first_reason.get_or_insert_with(|| format!("cannot enumerate local dir: {}", local.display()));
            return;
        };
        for entry in rd {
            match entry {
                Ok(e) => verify_tree_against_remote(&e.path(), &remote_item, max_verify_bytes, verified, unverified, first_reason),
                Err(err) => {
                    *unverified += 1;
                    first_reason.get_or_insert_with(|| format!("dir entry error: {err}"));
                }
            }
        }
        return;
    }
    let meta = match std::fs::metadata(local) {
        Ok(m) => m,
        Err(e) => {
            *unverified += 1;
            first_reason.get_or_insert_with(|| format!("stat failed for '{}': {e}", local.display()));
            return;
        }
    };
    if meta.len() > max_verify_bytes {
        *unverified += 1;
        first_reason.get_or_insert_with(|| {
            format!(
                "'{}' exceeds {} MiB verification cap; local source preserved",
                name,
                max_verify_bytes / (1024 * 1024)
            )
        });
        return;
    }
    let local_hash = match sha256_local_file(local) {
        Ok(h) => h,
        Err(e) => {
            *unverified += 1;
            first_reason.get_or_insert_with(|| format!("local hash failed for '{name}': {e}"));
            return;
        }
    };
    match remote_file_sha256(&remote_item, max_verify_bytes) {
        Ok(Some(remote_hash)) if remote_hash == local_hash => {
            *verified += 1;
        }
        Ok(Some(_)) => {
            *unverified += 1;
            first_reason.get_or_insert_with(|| format!("SHA-256 mismatch on remote '{name}'; local source preserved"));
        }
        Ok(None) => {
            *unverified += 1;
            first_reason.get_or_insert_with(|| format!("remote verification unavailable for '{name}'; local source preserved"));
        }
        Err(e) => {
            *unverified += 1;
            first_reason.get_or_insert_with(|| format!("remote verification failed for '{name}': {e}; local source preserved"));
        }
    }
}

/// Uploads `local` to `dir_url` and verifies uploaded file contents with SHA-256 before allowing
/// a caller to remove the local source. When verification is unavailable, unsuccessful, or exceeds
/// `max_verify_bytes`, returns [`RemoteMoveVerification::PreservedLocalSource`].
pub fn upload_tree_verified(
    local: &Path,
    dir_url: &str,
    max_verify_bytes: u64,
) -> std::io::Result<RemoteMoveVerification> {
    upload_tree(local, dir_url)?;
    let mut verified = 0usize;
    let mut unverified = 0usize;
    let mut first_reason = None;
    verify_tree_against_remote(local, dir_url, max_verify_bytes, &mut verified, &mut unverified, &mut first_reason);
    if unverified > 0 {
        Ok(RemoteMoveVerification::PreservedLocalSource {
            reason: first_reason.unwrap_or_else(|| "remote content verification failed".into()),
            unverified_files: unverified,
        })
    } else if verified == 0 {
        Ok(RemoteMoveVerification::PreservedLocalSource {
            reason: "no files were cryptographically verified on the remote server".into(),
            unverified_files: 0,
        })
    } else {
        Ok(RemoteMoveVerification::Verified { files_verified: verified })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_move_delete_gate_requires_cryptographic_verification() {
        assert!(may_delete_local_after_remote_move(&RemoteMoveVerification::Verified { files_verified: 3 }));
        assert!(!may_delete_local_after_remote_move(&RemoteMoveVerification::PreservedLocalSource {
            reason: "server hash unavailable".into(),
            unverified_files: 1,
        }));
    }

    #[test]
    fn child_url_normalizes_slashes() {
        assert_eq!(child_url(r"ftp://h:21\dir\", "a.txt"), "ftp://h:21/dir/a.txt");
        assert_eq!(child_url("sftp://h/pub", "b.bin"), "sftp://h/pub/b.bin");
    }
}

/// Downloads the file `url` to `dest`.
pub fn download(url: &str, dest: &Path) -> std::io::Result<()> {
    if is_sftp(url) { sftp::download(url, dest) } else { ftp::download(url, dest) }
}

/// Downloads `url` into `dest_dir` under its own name: a file, or a folder with all it holds. Returns what was made.
pub fn download_into(url: &str, is_dir: bool, dest_dir: &Path) -> std::io::Result<PathBuf> {
    if is_sftp(url) { sftp::download_into(url, is_dir, dest_dir) } else { ftp::download_into(url, is_dir, dest_dir) }
}

/// [`download_into`], saying which server paths inside the item did not come down. Only SFTP knows: on FTP the list is empty.
pub fn download_checked(url: &str, is_dir: bool, dest_dir: &Path) -> std::io::Result<sftp::Fetched> {
    if is_sftp(url) {
        sftp::download_checked(url, is_dir, dest_dir)
    } else {
        ftp::download_into(url, is_dir, dest_dir).map(|path| sftp::Fetched { path, left_out: Vec::new() })
    }
}

/// Uploads a local file into the remote folder `dir_url`.
pub fn upload(local: &Path, dir_url: &str) -> std::io::Result<()> {
    if is_sftp(dir_url) { sftp::upload(local, dir_url) } else { ftp::upload(local, dir_url) }
}

/// Uploads a local file or folder, with all it holds, into the remote folder `dir_url`.
pub fn upload_tree(local: &Path, dir_url: &str) -> std::io::Result<()> {
    if is_sftp(dir_url) { sftp::upload_tree(local, dir_url) } else { ftp::upload_tree(local, dir_url) }
}
