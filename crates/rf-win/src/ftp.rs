//! FTP browsing and transfers through WinINet (built into Windows: no extra dependency, uses
//! the system proxy settings). Locations are `ftp://[user[:pass]@]host[:port]/path` strings;
//! inside the app they travel as `PathBuf`s, so backslashes that `Path::join` adds are
//! normalized here. Blocking: call off the UI thread.

use std::path::Path;

use rf_core::Entry;
use windows::Win32::Networking::WinInet::{
    FTP_TRANSFER_TYPE_BINARY, FtpCreateDirectoryW, FtpDeleteFileW, FtpFindFirstFileW, FtpGetFileW,
    FtpOpenFileW, FtpRemoveDirectoryW, FtpRenameFileW, FtpSetCurrentDirectoryW,
    INTERNET_DEFAULT_FTP_PORT, INTERNET_FLAG_NO_CACHE_WRITE, INTERNET_FLAG_PASSIVE,
    INTERNET_FLAG_RELOAD, INTERNET_OPEN_TYPE_PRECONFIG, INTERNET_SERVICE_FTP, InternetCloseHandle,
    InternetConnectW, InternetFindNextFileW, InternetOpenW, InternetReadFile, InternetWriteFile,
};
use windows::Win32::Storage::FileSystem::WIN32_FIND_DATAW;
use windows::core::PCWSTR;

use crate::wide::wide;

#[derive(Clone, PartialEq, Eq)]
pub struct FtpUrl {
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub pass: Option<String>,
    /// Always starts with '/', no trailing '/' except for the root.
    pub path: String,
}

impl std::fmt::Debug for FtpUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FtpUrl")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user.as_ref().map(|_| "[redacted]"))
            .field("pass", &self.pass.as_ref().map(|_| "[redacted]"))
            .field("path", &self.path)
            .finish()
    }
}

pub fn is_ftp(p: &Path) -> bool {
    // byte-safe: never slice inside a multi-byte character (C:\Öğrenci)
    p.to_str()
        .is_some_and(|s| s.len() > 6 && s.as_bytes()[..6].eq_ignore_ascii_case(b"ftp://"))
}

/// An FTP or SFTP server's location: one that is not on this PC's disks, whose items Windows' own file calls cannot reach.
pub fn is_remote(p: &Path) -> bool {
    is_ftp(p) || crate::sftp::is_sftp(p)
}

impl FtpUrl {
    pub fn parse(s: &str) -> Option<FtpUrl> {
        let s = s.replace('\\', "/");
        let rest = s
            .get(..6)
            .filter(|p| p.eq_ignore_ascii_case("ftp://"))
            .map(|_| &s[6..])?;
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (cred, hostport) = match authority.rfind('@') {
            Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
            None => (None, authority),
        };
        let (user, pass) = match cred {
            Some(c) => match c.split_once(':') {
                Some((u, p)) => (Some(u.to_string()), Some(p.to_string())),
                None => (Some(c.to_string()), None),
            },
            None => (None, None),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => {
                (h, p.parse().ok()?)
            }
            _ => (hostport, INTERNET_DEFAULT_FTP_PORT),
        };
        if host.is_empty() {
            return None;
        }
        let mut path = path.replace("//", "/");
        while path.len() > 1 && path.ends_with('/') {
            path.pop();
        }
        Some(FtpUrl {
            host: host.to_string(),
            port,
            user,
            pass,
            path,
        })
    }
}

struct Handle(*mut core::ffi::c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = InternetCloseHandle(self.0);
            }
        }
    }
}

/// WinINet codes live in wininet.dll's message table, which `io::Error` cannot format.
fn wininet_message(code: i32) -> Option<&'static str> {
    Some(match code {
        12002 => crate::tr::tr("zaman aşımı"),
        12007 => crate::tr::tr("sunucu adı çözülemedi"),
        12013 => crate::tr::tr("kullanıcı adı yanlış"),
        12014 => crate::tr::tr("parola yanlış"),
        12015 => crate::tr::tr("oturum açılamadı"),
        12029 => crate::tr::tr("sunucuya bağlanılamadı"),
        12030 => crate::tr::tr("bağlantı kesildi"),
        12031 => crate::tr::tr("bağlantı sunucu tarafından sıfırlandı"),
        12003 => crate::tr::tr("sunucu isteği reddetti"),
        12111 => crate::tr::tr("FTP oturumu iptal edildi"),
        _ => return None,
    })
}

fn describe(e: std::io::Error) -> String {
    match e.raw_os_error().and_then(wininet_message) {
        Some(m) => m.to_string(),
        None => e.to_string(),
    }
}

fn last_err(what: &str) -> std::io::Error {
    let e = std::io::Error::last_os_error();
    std::io::Error::new(e.kind(), format!("{what}: {}", describe(e)))
}

/// (session, connection) — the session must outlive the connection; keep both.
fn connect(u: &FtpUrl) -> std::io::Result<(Handle, Handle)> {
    let agent = wide("rustyfiles");
    let session = Handle(unsafe {
        InternetOpenW(
            PCWSTR(agent.as_ptr()),
            INTERNET_OPEN_TYPE_PRECONFIG.0,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err(last_err("InternetOpen"));
    }
    let host = wide(&u.host);
    let user = u.user.as_deref().map(wide);
    let pass = u.pass.as_deref().map(wide);
    let p = |w: &Option<Vec<u16>>| w.as_ref().map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
    let conn = Handle(unsafe {
        InternetConnectW(
            session.0,
            PCWSTR(host.as_ptr()),
            u.port,
            p(&user),
            p(&pass),
            INTERNET_SERVICE_FTP,
            INTERNET_FLAG_PASSIVE,
            None,
        )
    });
    if conn.0.is_null() {
        return Err(last_err(crate::tr::tr("FTP bağlantısı")));
    }
    Ok((session, conn))
}

/// Lists a remote directory.
pub fn list(url: &str) -> std::io::Result<Vec<Entry>> {
    let u = parsed(url)?;
    let (_s, conn) = connect(&u)?;
    list_on(&conn, &u.path)
}

/// Checks whether a remote entry exists at `url` by listing its parent directory.
pub fn exists(url: &str) -> std::io::Result<bool> {
    let u = parsed(url)?;
    if u.path == "/" {
        return Ok(true);
    }
    let (parent, name) = match u.path.rsplit_once('/') {
        Some(("", n)) => ("/", n),
        Some((p, n)) => (p, n),
        None => ("/", u.path.as_str()),
    };
    let (_s, conn) = connect(&u)?;
    let entries = list_on(&conn, parent)?;
    Ok(entries.iter().any(|e| e.name.as_ref() == name))
}

/// Checks whether a remote directory specifically exists at `url`.
pub fn dir_exists(url: &str) -> std::io::Result<bool> {
    let u = parsed(url)?;
    if u.path == "/" {
        return Ok(true);
    }
    let (parent, name) = match u.path.rsplit_once('/') {
        Some(("", n)) => ("/", n),
        Some((p, n)) => (p, n),
        None => ("/", u.path.as_str()),
    };
    let (_s, conn) = connect(&u)?;
    let entries = list_on(&conn, parent)?;
    Ok(entries
        .iter()
        .any(|e| e.name.as_ref() == name && e.is_dir()))
}

/// Policy controlling plain FTP upload publication safety (A04).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FtpPublishPolicy {
    /// Rejects automatic publication on plain FTP when atomic non-clobbering `RNTO` is not
    /// guaranteed by the server capability list (preserves local source untouched).
    RejectUnguaranteedAutomatic,
    /// Stages to a unique `.rfstage-*.part` sibling, strictly checks parent absence before and
    /// after streaming, and publishes via `FtpRenameFileW` (never `STOR` directly onto target).
    StageAndNonClobberRename,
}

fn split_parent_leaf(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", n)) => ("/", n),
        Some((p, n)) => (p, n),
        None => ("/", path),
    }
}

fn stage_remote_path(parent: &str, target_name: &str) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let stage_name = format!(
        ".{target_name}.rfstage-{}-{ts:x}-{nonce:x}.part",
        std::process::id()
    );
    join(parent, &stage_name)
}

/// Streams an already-open local file handle DIRECTLY over WinINet `FtpOpenFileW` +
/// `InternetWriteFile` (ZERO bytes written to global `%TEMP%`!) into a unique sibling
/// `.rfstage-*.part`, verifies local handle immutability and target absence before renaming,
/// and cleans up the remote staging file on any failure or cancellation (A04).
pub fn upload_file_handle_hashed_with_policy(
    file: &mut std::fs::File,
    remote_file_url: &str,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    policy: FtpPublishPolicy,
) -> std::io::Result<([u8; 32], u64)> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom};
    const GENERIC_WRITE_RAW: u32 = 0x4000_0000;

    let u = parsed(remote_file_url)?;
    if u.path == "/" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot upload a file onto FTP root '/'",
        ));
    }
    let (parent, target_name) = split_parent_leaf(&u.path);
    safe_leaf_name(target_name)?;
    let pre = crate::remote::local_handle_stamp(file)?;
    file.seek(SeekFrom::Start(0))?;

    let (_s, conn) = connect(&u)?;
    // Fail closed if parent listing errors; never treat error as target absence!
    let pre_entries = list_on(&conn, parent)?;
    if pre_entries.iter().any(|e| e.name.as_ref() == target_name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "remote target already exists: {}",
                crate::remote::redact_remote_url(remote_file_url)
            ),
        ));
    }
    if policy == FtpPublishPolicy::RejectUnguaranteedAutomatic {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "plain FTP does not guarantee atomic non-clobbering RNTO publication across concurrent writers; local source preserved (use SFTP for exclusive CREATE|EXCLUDE)",
        ));
    }

    let stage_path = stage_remote_path(parent, target_name);
    let stage_leaf = split_parent_leaf(&stage_path).1;
    if pre_entries.iter().any(|e| e.name.as_ref() == stage_leaf) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("remote staging collision: {stage_path}"),
        ));
    }

    let stage_w = wide(&stage_path);
    let xfer = Handle(unsafe {
        FtpOpenFileW(
            conn.0,
            PCWSTR(stage_w.as_ptr()),
            GENERIC_WRITE_RAW,
            windows::Win32::Networking::WinInet::FTP_FLAGS(
                FTP_TRANSFER_TYPE_BINARY.0 | INTERNET_FLAG_RELOAD,
            ),
            None,
        )
    });
    if xfer.0.is_null() {
        return Err(last_err(crate::tr::tr("FTP yükleme")));
    }

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    let stream_res = (|| -> std::io::Result<()> {
        loop {
            if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "FTP upload cancelled",
                ));
            }
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let mut offset = 0usize;
            while offset < n {
                let mut written: u32 = 0;
                let chunk = &buf[offset..n];
                unsafe {
                    InternetWriteFile(
                        xfer.0,
                        chunk.as_ptr().cast(),
                        chunk.len() as u32,
                        &mut written,
                    )
                }
                .map_err(|e| failed(crate::tr::tr("FTP yükleme"), e))?;
                if written == 0 {
                    return Err(std::io::Error::other(
                        "InternetWriteFile made zero progress during FTP upload",
                    ));
                }
                offset += written as usize;
            }
            hasher.update(&buf[..n]);
            total = total.saturating_add(n as u64);
        }
        Ok(())
    })();
    // Close data handle BEFORE issuing control-channel commands (`FtpDeleteFileW` / `list_on` / `FtpRenameFileW`).
    drop(xfer);

    let cleanup_stage = |conn: &Handle, primary_err: std::io::Error| -> std::io::Error {
        let del_res = unsafe { FtpDeleteFileW(conn.0, PCWSTR(stage_w.as_ptr())) };
        match del_res {
            Ok(()) => primary_err,
            Err(de) => std::io::Error::new(
                primary_err.kind(),
                format!(
                    "{primary_err} (additionally failed cleaning up remote staging file '{stage_path}': {})",
                    describe(std::io::Error::from_raw_os_error(de.code().0 & 0xFFFF))
                ),
            ),
        }
    };

    if let Err(e) = stream_res {
        return Err(cleanup_stage(&conn, e));
    }
    let post = match crate::remote::local_handle_stamp(file) {
        Ok(p) => p,
        Err(e) => return Err(cleanup_stage(&conn, e)),
    };
    if post != pre || total != pre.byte_len {
        return Err(cleanup_stage(
            &conn,
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "local source file changed during FTP upload",
            ),
        ));
    }
    let post_entries = match list_on(&conn, parent) {
        Ok(es) => es,
        Err(e) => return Err(cleanup_stage(&conn, e)),
    };
    if post_entries.iter().any(|e| e.name.as_ref() == target_name) {
        return Err(cleanup_stage(
            &conn,
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "remote target appeared during FTP upload; publication aborted: {}",
                    crate::remote::redact_remote_url(remote_file_url)
                ),
            ),
        ));
    }
    let final_w = wide(&u.path);
    if let Err(e) =
        unsafe { FtpRenameFileW(conn.0, PCWSTR(stage_w.as_ptr()), PCWSTR(final_w.as_ptr())) }
    {
        return Err(cleanup_stage(
            &conn,
            failed(crate::tr::tr("FTP yükleme"), e),
        ));
    }
    Ok((hasher.finalize().into(), total))
}

/// Streams an already-open local file handle directly over FTP without touching global `%TEMP%`.
pub fn upload_file_handle_hashed(
    file: &mut std::fs::File,
    remote_file_url: &str,
) -> std::io::Result<([u8; 32], u64)> {
    upload_file_handle_hashed_with_policy(
        file,
        remote_file_url,
        None,
        FtpPublishPolicy::StageAndNonClobberRename,
    )
}

/// Creates a 0-byte empty remote file directly via `FtpOpenFileW` + staged `FtpRenameFileW`
/// without creating any file in global `%TEMP%` (A04).
pub fn create_empty_file_exclusive(dir_url: &str, name: &str) -> std::io::Result<()> {
    safe_leaf_name(name)?;
    let target_url = child_url(dir_url, name);
    let u = parsed(&target_url)?;
    let (parent, target_name) = split_parent_leaf(&u.path);
    let (_s, conn) = connect(&u)?;
    if list_on(&conn, parent)?
        .iter()
        .any(|e| e.name.as_ref() == target_name)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "remote file already exists: {}",
                crate::remote::redact_remote_url(&target_url)
            ),
        ));
    }
    let stage_path = stage_remote_path(parent, target_name);
    let stage_w = wide(&stage_path);
    const GENERIC_WRITE_RAW: u32 = 0x4000_0000;
    let xfer = Handle(unsafe {
        FtpOpenFileW(
            conn.0,
            PCWSTR(stage_w.as_ptr()),
            GENERIC_WRITE_RAW,
            windows::Win32::Networking::WinInet::FTP_FLAGS(
                FTP_TRANSFER_TYPE_BINARY.0 | INTERNET_FLAG_RELOAD,
            ),
            None,
        )
    });
    if xfer.0.is_null() {
        return Err(last_err(crate::tr::tr("FTP yükleme")));
    }
    drop(xfer);
    if list_on(&conn, parent)?
        .iter()
        .any(|e| e.name.as_ref() == target_name)
    {
        let _ = unsafe { FtpDeleteFileW(conn.0, PCWSTR(stage_w.as_ptr())) };
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "remote file appeared concurrently: {}",
                crate::remote::redact_remote_url(&target_url)
            ),
        ));
    }
    let final_w = wide(&u.path);
    if let Err(e) =
        unsafe { FtpRenameFileW(conn.0, PCWSTR(stage_w.as_ptr()), PCWSTR(final_w.as_ptr())) }
    {
        let _ = unsafe { FtpDeleteFileW(conn.0, PCWSTR(stage_w.as_ptr())) };
        return Err(failed(crate::tr::tr("FTP yükleme"), e));
    }
    Ok(())
}

/// Computes the SHA-256 of a remote FTP file by streaming directly via WinINet `FtpOpenFileW` +
/// `InternetReadFile` into memory (ZERO bytes written to global `%TEMP%`, A04!).
/// Returns `Ok(None)` when size is unknown or exceeds `max_bytes`.
pub fn remote_file_sha256(url: &str, max_bytes: u64) -> std::io::Result<Option<[u8; 32]>> {
    use sha2::{Digest, Sha256};
    const GENERIC_READ_RAW: u32 = 0x8000_0000;

    let u = parsed(url)?;
    if u.path == "/" {
        return Ok(None);
    }
    let (parent, name) = split_parent_leaf(&u.path);
    let (_s, conn) = connect(&u)?;
    let entries = list_on(&conn, parent)?;
    let Some(entry) = entries
        .iter()
        .find(|e| e.name.as_ref() == name && !e.is_dir())
    else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "remote file not found: {}",
                crate::remote::redact_remote_url(url)
            ),
        ));
    };
    if entry.size > max_bytes {
        return Ok(None);
    }
    let remote = wide(&u.path);
    let xfer = Handle(unsafe {
        FtpOpenFileW(
            conn.0,
            PCWSTR(remote.as_ptr()),
            GENERIC_READ_RAW,
            windows::Win32::Networking::WinInet::FTP_FLAGS(
                FTP_TRANSFER_TYPE_BINARY.0 | INTERNET_FLAG_RELOAD,
            ),
            None,
        )
    });
    if xfer.0.is_null() {
        return Err(last_err(crate::tr::tr("FTP indirme")));
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let mut read: u32 = 0;
        unsafe { InternetReadFile(xfer.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut read) }
            .map_err(|e| failed(crate::tr::tr("FTP indirme"), e))?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > max_bytes {
            return Err(std::io::Error::other(
                "remote file grew past verification limit",
            ));
        }
        hasher.update(&buf[..read as usize]);
    }
    Ok(Some(hasher.finalize().into()))
}

fn parsed(url: &str) -> std::io::Result<FtpUrl> {
    FtpUrl::parse(url).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            crate::tr::tr("geçersiz FTP adresi"),
        )
    })
}

/// `name` inside the remote directory `dir` (a path on the server).
fn join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// The address of `name` inside the directory at `dir_url`, with slashes whatever `dir_url` had (`Path::join` adds backslashes).
pub fn child_url(dir_url: &str, name: &str) -> String {
    format!(
        "{}/{name}",
        dir_url.replace('\\', "/").trim_end_matches('/')
    )
}

fn failed(what: &str, e: windows::core::Error) -> std::io::Error {
    std::io::Error::other(format!(
        "{what}: {}",
        describe(std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
    ))
}

/// Deletes `url`: a file, or a directory with all it holds (the server's own delete; Windows' FTP folder cannot be asked: its delete
/// through the shell's engine answers "No such interface supported", issue 223).
///
/// Only what the listing said is a directory is emptied: a server that answers a file's listing with its folder's must not have the
/// file's neighbours deleted.
pub fn delete(url: &str, is_dir: bool) -> std::io::Result<()> {
    let u = parsed(url)?;
    let (_s, conn) = connect(&u)?;
    delete_on(&conn, &u.path, is_dir, 0)
}

fn delete_on(conn: &Handle, path: &str, is_dir: bool, depth: u32) -> std::io::Result<()> {
    let w = wide(path);
    if !is_dir {
        return unsafe { FtpDeleteFileW(conn.0, PCWSTR(w.as_ptr())) }
            .map_err(|e| failed(crate::tr::tr("FTP silme"), e));
    }
    // emptied first (the listing is read whole before anything is deleted: one search at a time on a connection)
    if depth > 64 {
        return Err(std::io::Error::other(crate::tr::tr(
            "FTP silme: klasörler çok derin",
        )));
    }
    for e in list_on(conn, path)? {
        delete_on(conn, &join(path, &e.name), e.is_dir(), depth + 1)?;
    }
    unsafe { FtpRemoveDirectoryW(conn.0, PCWSTR(w.as_ptr())) }
        .map_err(|e| failed(crate::tr::tr("FTP silme"), e))
}

/// Renames `url` to `new_name` in the same directory.
pub fn rename(url: &str, new_name: &str) -> std::io::Result<()> {
    let u = parsed(url)?;
    let (_s, conn) = connect(&u)?;
    let parent = u
        .path
        .rsplit_once('/')
        .map_or("/", |(p, _)| if p.is_empty() { "/" } else { p })
        .to_string();
    let (from, to) = (wide(&u.path), wide(join(&parent, new_name)));
    unsafe { FtpRenameFileW(conn.0, PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr())) }
        .map_err(|e| failed(crate::tr::tr("FTP yeniden adlandırma"), e))
}

/// Makes the directory `name` inside `dir_url`.
pub fn make_dir(dir_url: &str, name: &str) -> std::io::Result<()> {
    let u = parsed(dir_url)?;
    let (_s, conn) = connect(&u)?;
    let w = wide(join(&u.path, name));
    unsafe { FtpCreateDirectoryW(conn.0, PCWSTR(w.as_ptr())) }
        .map_err(|e| failed(crate::tr::tr("FTP klasör oluşturma"), e))
}

fn safe_leaf_name(name: &str) -> std::io::Result<&str> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|c| matches!(c, '/' | '\\' | ':') || c.is_control())
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unsafe FTP entry name: {name:?}"),
        ));
    }
    let stem = name.split('.').next().unwrap_or(name);
    if matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("reserved FTP entry name: {name:?}"),
        ));
    }
    Ok(name)
}

/// Downloads `url` into the local folder `dest_dir` under its own name: a file, or a directory with all it holds. Returns what was made.
pub fn download_into(
    url: &str,
    is_dir: bool,
    dest_dir: &Path,
) -> std::io::Result<std::path::PathBuf> {
    let u = parsed(url)?;
    let raw_name = u
        .path
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or("ftp");
    let name = safe_leaf_name(raw_name)?.to_string();
    let (_s, conn) = connect(&u)?;
    let local = dest_dir.join(&name);
    fetch(&conn, &u.path, is_dir, &local, 0)?;
    Ok(local)
}

fn fetch(conn: &Handle, path: &str, is_dir: bool, local: &Path, depth: u32) -> std::io::Result<()> {
    if !is_dir {
        let (remote, l) = (wide(path), wide(local));
        return unsafe {
            FtpGetFileW(
                conn.0,
                PCWSTR(remote.as_ptr()),
                PCWSTR(l.as_ptr()),
                false,
                0,
                FTP_TRANSFER_TYPE_BINARY.0 | INTERNET_FLAG_RELOAD,
                None,
            )
        }
        .map_err(|e| failed(crate::tr::tr("FTP indirme"), e));
    }
    if depth > 64 {
        return Err(std::io::Error::other(crate::tr::tr(
            "FTP indirme: klasörler çok derin",
        )));
    }
    std::fs::create_dir_all(local)?;
    for e in list_on(conn, path)? {
        // a name that could step out of the folder or that Windows cannot make is left out, the rest is still downloaded
        // (one odd name on a Linux server, like "notes:1" or "aux.c", used to stop the whole download)
        let Ok(leaf) = safe_leaf_name(&e.name) else {
            log::warn!("ftp download: left out {:?} in {path}", e.name);
            continue;
        };
        fetch(
            conn,
            &join(path, leaf),
            e.is_dir(),
            &local.join(leaf),
            depth + 1,
        )?;
    }
    Ok(())
}

/// Uploads the local file or folder `local` into the remote directory `dir_url` (a folder with all it holds; one that is already
/// there is written into).
pub fn upload_tree(local: &Path, dir_url: &str) -> std::io::Result<()> {
    if !local.is_dir() {
        return upload(local, dir_url);
    }
    let name = local
        .file_name()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                crate::tr::tr("dosya adı yok"),
            )
        })?
        .to_string_lossy()
        .into_owned();
    if let Err(e) = make_dir(dir_url, &name) {
        // (already there: written into; anything else shows when its files fail)
        log::debug!("ftp mkdir {name}: {e}");
    }
    let inner = child_url(dir_url, &name);
    for e in std::fs::read_dir(local)? {
        upload_tree(&e?.path(), &inner)?;
    }
    Ok(())
}

/// What to hand WinINet to list the folder at `path`: the folder to change into first (if any) and the search pattern. A folder
/// whose name has a space is listed through `FtpSetCurrentDirectoryW` and the pattern `*` (issue 3243: `"{path}/*"` with a space in
/// it came back as ERROR_NO_MORE_FILES, which `list_on` took for an empty folder, though the server had the files).
fn list_plan(path: &str) -> (Option<&str>, String) {
    if path == "/" {
        (None, "/*".to_string())
    } else if path.contains(' ') {
        (Some(path), "*".to_string())
    } else {
        (None, format!("{path}/*"))
    }
}

fn list_on(conn: &Handle, path: &str) -> std::io::Result<Vec<Entry>> {
    let (cd, pattern) = list_plan(path);
    // (if the change fails the old way is tried, so that a server that refuses CWD for this folder lists as it did before)
    let pattern = match cd.map(|dir| wide(dir)) {
        Some(dir) if unsafe { FtpSetCurrentDirectoryW(conn.0, PCWSTR(dir.as_ptr())) }.is_ok() => {
            wide(pattern)
        }
        Some(_) => wide(format!("{path}/*")),
        None => wide(pattern),
    };
    let mut data = WIN32_FIND_DATAW::default();
    let find = Handle(unsafe {
        FtpFindFirstFileW(
            conn.0,
            PCWSTR(pattern.as_ptr()),
            Some(&mut data),
            INTERNET_FLAG_RELOAD | INTERNET_FLAG_NO_CACHE_WRITE,
            None,
        )
    });
    let mut out = Vec::new();
    if find.0.is_null() {
        let e = std::io::Error::last_os_error();
        // ERROR_NO_MORE_FILES (18): empty directory
        if e.raw_os_error() == Some(18) {
            return Ok(out);
        }
        return Err(std::io::Error::new(
            e.kind(),
            crate::tr::tr("FTP listeleme: {error}").replace("{error}", &describe(e)),
        ));
    }
    loop {
        if let Some(e) = crate::listing::to_entry(&data) {
            out.push(e);
        }
        if unsafe { InternetFindNextFileW(find.0, &mut data as *mut _ as *mut _) }.is_err() {
            break;
        }
    }
    Ok(out)
}

/// Downloads `url` (a file) to `dest`.
pub fn download(url: &str, dest: &Path) -> std::io::Result<()> {
    let u = FtpUrl::parse(url).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            crate::tr::tr("geçersiz FTP adresi"),
        )
    })?;
    let (_s, conn) = connect(&u)?;
    let remote = wide(&u.path);
    let local = wide(dest);
    unsafe {
        FtpGetFileW(
            conn.0,
            PCWSTR(remote.as_ptr()),
            PCWSTR(local.as_ptr()),
            false,
            0,
            FTP_TRANSFER_TYPE_BINARY.0 | INTERNET_FLAG_RELOAD,
            None,
        )
    }
    .map_err(|e| {
        std::io::Error::other(format!(
            "FTP indirme: {}",
            describe(std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
        ))
    })
}

/// Uploads a local file into the remote directory `dir_url`.
pub fn upload(local: &Path, dir_url: &str) -> std::io::Result<()> {
    let _u = FtpUrl::parse(dir_url).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            crate::tr::tr("geçersiz FTP adresi"),
        )
    })?;
    let name = local.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            crate::tr::tr("dosya adı yok"),
        )
    })?;
    let target_url = child_url(dir_url, &name.to_string_lossy());
    let mut f = std::fs::File::open(local)?;
    upload_file_handle_hashed(&mut f, &target_url).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_address_has_slashes_whatever_the_folder_had() {
        assert_eq!(
            child_url(r"ftp://h:21\DCIM", "a b.jpg"),
            "ftp://h:21/DCIM/a b.jpg"
        );
        assert_eq!(child_url("ftp://h/", "x"), "ftp://h/x");
        assert_eq!(join("/", "x"), "/x");
        assert_eq!(join("/a", "x"), "/a/x");
    }

    #[test]
    fn a_folder_with_a_space_is_listed_from_inside_it() {
        // issue 3243
        assert_eq!(list_plan("/"), (None, "/*".to_string()));
        assert_eq!(
            list_plan("/IMPRESSORAS"),
            (None, "/IMPRESSORAS/*".to_string())
        );
        assert_eq!(
            list_plan("/_MODULOS/CAIXA TOTEM ANDROID"),
            (Some("/_MODULOS/CAIXA TOTEM ANDROID"), "*".to_string())
        );
    }

    #[test]
    fn parse_urls() {
        let u = FtpUrl::parse("ftp://user:pw@example.com:2121/pub/dir/").unwrap();
        assert_eq!(
            (
                u.host.as_str(),
                u.port,
                u.user.as_deref(),
                u.pass.as_deref(),
                u.path.as_str()
            ),
            ("example.com", 2121, Some("user"), Some("pw"), "/pub/dir")
        );
        let u = FtpUrl::parse(r"ftp://example.com\pub\x").unwrap();
        assert_eq!((u.port, u.path.as_str(), u.user), (21, "/pub/x", None));
        assert_eq!(FtpUrl::parse("ftp://h").unwrap().path, "/");
        assert!(FtpUrl::parse("http://h").is_none());
        assert!(is_ftp(Path::new("FTP://h/x")));
        assert!(!is_ftp(Path::new(r"C:\Öğrenci")));
        assert!(!is_ftp(Path::new(r"C:\aaç")));
    }

    #[test]
    fn safe_leaf_name_rejects_traversal_and_reserved_names() {
        assert_eq!(safe_leaf_name("report.pdf").unwrap(), "report.pdf");
        assert_eq!(safe_leaf_name("my folder").unwrap(), "my folder");
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            r"a\b",
            r"..\..\evil",
            "C:evil",
            "CON",
            "nul.txt",
            "foo.",
            "foo ",
            "a\0b",
        ] {
            assert!(
                safe_leaf_name(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    /// Needs a local server: `python -m pyftpdlib -p 2121 -d <dir>` and RF_FTP_TEST=ftp://127.0.0.1:2121
    #[test]
    fn live_server() {
        let Ok(base) = std::env::var("RF_FTP_TEST") else {
            return;
        };
        let entries = list(&base).expect("list");
        eprintln!(
            "{:?}",
            entries
                .iter()
                .map(|e| e.name.to_string())
                .collect::<Vec<_>>()
        );
        assert!(!entries.is_empty());
        let file = entries.iter().find(|e| !e.is_dir()).expect("a file");
        let dest = std::env::temp_dir().join(format!("rf-ftp-{}", file.name));
        download(&format!("{base}/{}", file.name), &dest).expect("download");
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), file.size);
        let _ = std::fs::remove_file(dest);
    }
}

#[cfg(test)]
mod a04_loopback_ftp_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    /// Minimal deterministic RFC 959 loopback FTP server supporting PASSIVE uploads/downloads,
    /// MLSD/LIST, RNFR/RNTO (strict non-clobbering), DELE, and zero-network `127.0.0.1` testing.
    fn spawn_loopback_ftp_with_hooks(
        initial_files: Vec<(String, Vec<u8>)>,
        inject_race_on_rnto: Option<(String, Vec<u8>)>,
        inject_appear_on_stor: Option<(String, Vec<u8>)>,
    ) -> (
        u16,
        Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>,
        std::thread::JoinHandle<()>,
    ) {
        let store: Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>> =
            Arc::new(Mutex::new(initial_files.into_iter().collect()));
        let store_ret = store.clone();
        let ctrl = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = ctrl.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for conn in ctrl.incoming().take(16) {
                let Ok(mut stream) = conn else { break };
                let st = store.clone();
                let race = inject_race_on_rnto.clone();
                let stor_race = inject_appear_on_stor.clone();
                std::thread::spawn(move || {
                    let _ = stream.write_all(b"220 RF-Loopback-FTP Ready\r\n");
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut pasv_listener: Option<TcpListener> = None;
                    let mut rnfr_name: Option<String> = None;
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        let (cmd, arg) = match trimmed.split_once(' ') {
                            Some((c, a)) => (c.to_ascii_uppercase(), a.trim()),
                            None => (trimmed.to_ascii_uppercase(), ""),
                        };
                        match cmd.as_str() {
                            "USER" => {
                                let _ = stream.write_all(b"331 OK\r\n");
                            }
                            "PASS" => {
                                let _ = stream.write_all(b"230 Logged in\r\n");
                            }
                            "SYST" => {
                                let _ = stream.write_all(b"215 UNIX Type: L8\r\n");
                            }
                            "TYPE" => {
                                let _ = stream.write_all(b"200 Type set\r\n");
                            }
                            "PWD" | "XPWD" => {
                                let _ = stream.write_all(b"257 \"/\" is current\r\n");
                            }
                            "CWD" | "NOOP" => {
                                let _ = stream.write_all(b"250 OK\r\n");
                            }
                            "PASV" => {
                                let l = TcpListener::bind("127.0.0.1:0").unwrap();
                                let p = l.local_addr().unwrap().port();
                                let resp = format!(
                                    "227 Entering Passive Mode (127,0,0,1,{},{}).\r\n",
                                    p / 256,
                                    p % 256
                                );
                                pasv_listener = Some(l);
                                let _ = stream.write_all(resp.as_bytes());
                            }
                            "LIST" | "NLST" => {
                                let Some(l) = pasv_listener.take() else {
                                    let _ = stream.write_all(b"425 No PASV\r\n");
                                    continue;
                                };
                                let _ = stream.write_all(b"150 Listing\r\n");
                                if let Ok((mut data, _)) = l.accept() {
                                    let map = st.lock().unwrap();
                                    for (name, bytes) in map.iter() {
                                        let row = format!(
                                            "-rw-r--r-- 1 u g {:>10} Jan 01 12:00 {name}\r\n",
                                            bytes.len()
                                        );
                                        let _ = data.write_all(row.as_bytes());
                                    }
                                    drop(data);
                                }
                                let _ = stream.write_all(b"226 Done\r\n");
                            }
                            "STOR" => {
                                let Some(l) = pasv_listener.take() else {
                                    let _ = stream.write_all(b"425 No PASV\r\n");
                                    continue;
                                };
                                let key = arg.trim_start_matches('/').to_string();
                                let _ = stream.write_all(b"150 Ready\r\n");
                                if let Ok((mut data, _)) = l.accept() {
                                    let mut buf = Vec::new();
                                    let _ = data.read_to_end(&mut buf);
                                    let mut map = st.lock().unwrap();
                                    map.insert(key, buf);
                                    if let Some((ref aname, ref abytes)) = stor_race {
                                        map.entry(aname.clone()).or_insert_with(|| abytes.clone());
                                    }
                                }
                                let _ = stream.write_all(b"226 Stored\r\n");
                            }
                            "RETR" => {
                                let Some(l) = pasv_listener.take() else {
                                    let _ = stream.write_all(b"425 No PASV\r\n");
                                    continue;
                                };
                                let key = arg.trim_start_matches('/');
                                let found = st.lock().unwrap().get(key).cloned();
                                let Some(bytes) = found else {
                                    let _ = stream.write_all(b"550 Not found\r\n");
                                    continue;
                                };
                                let _ = stream.write_all(b"150 Sending\r\n");
                                if let Ok((mut data, _)) = l.accept() {
                                    let _ = data.write_all(&bytes);
                                }
                                let _ = stream.write_all(b"226 Sent\r\n");
                            }
                            "RNFR" => {
                                rnfr_name = Some(arg.trim_start_matches('/').to_string());
                                let _ = stream.write_all(b"350 Ready for RNTO\r\n");
                            }
                            "RNTO" => {
                                let dst = arg.trim_start_matches('/').to_string();
                                if let Some((ref rname, ref rbytes)) = race
                                    && *rname == dst
                                {
                                    st.lock()
                                        .unwrap()
                                        .entry(dst.clone())
                                        .or_insert_with(|| rbytes.clone());
                                }
                                let mut map = st.lock().unwrap();
                                if map.contains_key(&dst) {
                                    let _ = stream.write_all(b"550 Target already exists\r\n");
                                } else if let Some(src) = rnfr_name.take()
                                    && let Some(data) = map.remove(&src)
                                {
                                    map.insert(dst, data);
                                    let _ = stream.write_all(b"250 Renamed\r\n");
                                } else {
                                    let _ = stream.write_all(b"550 RNFR missing\r\n");
                                }
                            }
                            "DELE" => {
                                let key = arg.trim_start_matches('/');
                                st.lock().unwrap().remove(key);
                                let _ = stream.write_all(b"250 Deleted\r\n");
                            }
                            "QUIT" => {
                                let _ = stream.write_all(b"221 Bye\r\n");
                                break;
                            }
                            _ => {
                                let _ = stream.write_all(b"502 Unsupported\r\n");
                            }
                        }
                    }
                });
            }
        });
        (port, store_ret, handle)
    }

    fn spawn_loopback_ftp(
        initial_files: Vec<(String, Vec<u8>)>,
        inject_race_on_rnto: Option<(String, Vec<u8>)>,
    ) -> (
        u16,
        Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>,
        std::thread::JoinHandle<()>,
    ) {
        spawn_loopback_ftp_with_hooks(initial_files, inject_race_on_rnto, None)
    }

    #[test]
    fn p1_01_ftp_errors_and_debug_redact_credentials_with_special_chars() {
        let user_tok = "SYNTH_FTP_USER_88";
        let pass_tok = "p@ss:123%40?#SYNTH_FTP_SECRET_99";
        let parsed_url = FtpUrl::parse(&format!(
            "ftp://{user_tok}:{pass_tok}@127.0.0.1:2121/pub/file.bin"
        ))
        .expect("parse ftp url with special password chars");
        assert_eq!(parsed_url.user.as_deref(), Some(user_tok));
        assert_eq!(parsed_url.pass.as_deref(), Some(pass_tok));
        let dbg = format!("{parsed_url:?}");
        assert!(!dbg.contains(user_tok), "Debug leaked user: {dbg}");
        assert!(!dbg.contains(pass_tok), "Debug leaked pass: {dbg}");
        assert!(
            !dbg.contains("SYNTH_FTP_SECRET_99"),
            "Debug leaked secret: {dbg}"
        );

        let local_root =
            std::env::temp_dir().join(format!("rf-p1-01-ftp-redact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&local_root);
        std::fs::create_dir_all(&local_root).unwrap();
        let src = local_root.join("payload.bin");
        std::fs::write(&src, b"P1-01-REDACTION-PAYLOAD").unwrap();

        let (port, store, _srv) = spawn_loopback_ftp_with_hooks(
            vec![("existing.bin".into(), b"KEEP-EXISTING".to_vec())],
            None,
            Some(("mid_race.bin".into(), b"APPEARED-MID-UPLOAD".to_vec())),
        );
        let assert_clean_err = |err: &std::io::Error, expected_substr: &str, expected_url: &str| {
            let msg = err.to_string();
            assert!(
                msg.contains(expected_substr),
                "expected reason {expected_substr:?} in {msg:?}"
            );
            assert!(
                msg.contains(expected_url),
                "expected redacted url {expected_url:?} in {msg:?}"
            );
            for forbidden in [user_tok, pass_tok, "SYNTH_FTP_SECRET_99", "p@ss", "%40"] {
                assert!(
                    !msg.contains(forbidden),
                    "credential token {forbidden:?} leaked in error: {msg:?}"
                );
            }
        };

        // 1. Pre-existing target collision (ftp.rs:265-270)
        let mut f = std::fs::File::open(&src).unwrap();
        let err_exist = upload_file_handle_hashed(
            &mut f,
            &format!("ftp://{user_tok}:{pass_tok}@127.0.0.1:{port}/existing.bin"),
        )
        .unwrap_err();
        assert_eq!(err_exist.kind(), std::io::ErrorKind::AlreadyExists);
        assert_clean_err(
            &err_exist,
            "remote target already exists",
            &format!("ftp://127.0.0.1:{port}/existing.bin"),
        );

        // 2. Target appears mid-upload before final rename (ftp.rs:381-389)
        let err_mid = upload_file_handle_hashed(
            &mut f,
            &format!("ftp://{user_tok}:{pass_tok}@127.0.0.1:{port}/mid_race.bin"),
        )
        .unwrap_err();
        assert_eq!(err_mid.kind(), std::io::ErrorKind::AlreadyExists);
        assert_clean_err(
            &err_mid,
            "remote target appeared during FTP upload",
            &format!("ftp://127.0.0.1:{port}/mid_race.bin"),
        );
        assert_eq!(
            store.lock().unwrap()["mid_race.bin"],
            b"APPEARED-MID-UPLOAD"
        );

        // 3. create_empty_file_exclusive collision (ftp.rs:431)
        let err_empty = create_empty_file_exclusive(
            &format!("ftp://{user_tok}:{pass_tok}@127.0.0.1:{port}/"),
            "existing.bin",
        )
        .unwrap_err();
        assert_eq!(err_empty.kind(), std::io::ErrorKind::AlreadyExists);
        assert_clean_err(
            &err_empty,
            "remote file already exists",
            &format!("ftp://127.0.0.1:{port}/existing.bin"),
        );

        // 4. remote_file_sha256 missing target (ftp.rs:492)
        let err_missing = remote_file_sha256(
            &format!("ftp://{user_tok}:{pass_tok}@127.0.0.1:{port}/missing.bin"),
            1 << 20,
        )
        .unwrap_err();
        assert_eq!(err_missing.kind(), std::io::ErrorKind::NotFound);
        assert_clean_err(
            &err_missing,
            "remote file not found",
            &format!("ftp://127.0.0.1:{port}/missing.bin"),
        );

        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = std::fs::remove_dir_all(&local_root);
    }

    #[test]
    fn a04_v3_loopback_ftp_streams_without_temp_rejects_existing_and_races() {
        let local_root = std::env::temp_dir().join(format!("rf-a04-ftp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&local_root);
        std::fs::create_dir_all(&local_root).unwrap();
        let src = local_root.join("upload_me.bin");
        let payload = b"STREAMED-OVER-WININET-ZERO-TEMP-1234567890".repeat(64);
        std::fs::write(&src, &payload).unwrap();

        let (port, store, _srv) = spawn_loopback_ftp(
            vec![("existing.bin".into(), b"KEEP-EXISTING".to_vec())],
            Some(("raced.bin".into(), b"RACER-CONTENT".to_vec())),
        );
        let temp_before: std::collections::HashSet<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy().starts_with("rf-ftp-"))
            .collect();

        // 1. Existing remote target rejected without overwriting.
        let mut f = std::fs::File::open(&src).unwrap();
        let err_exist =
            upload_file_handle_hashed(&mut f, &format!("ftp://u:p@127.0.0.1:{port}/existing.bin"))
                .unwrap_err();
        assert_eq!(err_exist.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(store.lock().unwrap()["existing.bin"], b"KEEP-EXISTING");

        // 2. RejectUnguaranteedAutomatic refuses plain FTP publication preserving local source.
        let err_policy = upload_file_handle_hashed_with_policy(
            &mut f,
            &format!("ftp://u:p@127.0.0.1:{port}/policy_test.bin"),
            None,
            FtpPublishPolicy::RejectUnguaranteedAutomatic,
        )
        .unwrap_err();
        assert_eq!(err_policy.kind(), std::io::ErrorKind::Unsupported);
        assert!(!store.lock().unwrap().contains_key("policy_test.bin"));

        // 3. Target appearing during RNTO fails safely and cleans up staging file.
        let err_race =
            upload_file_handle_hashed(&mut f, &format!("ftp://u:p@127.0.0.1:{port}/raced.bin"))
                .unwrap_err();
        assert!(!err_race.to_string().is_empty());
        assert_eq!(store.lock().unwrap()["raced.bin"], b"RACER-CONTENT");
        assert!(
            !store
                .lock()
                .unwrap()
                .keys()
                .any(|k| k.contains(".rfstage-")),
            "staging file must be cleaned up on race failure"
        );

        // 4. Clean streamed upload + readback SHA-256 verification leaves ZERO `rf-ftp-*` in %TEMP%!
        let (digest, len) =
            upload_file_handle_hashed(&mut f, &format!("ftp://u:p@127.0.0.1:{port}/clean.bin"))
                .unwrap();
        assert_eq!(len, payload.len() as u64);
        let remote_digest =
            remote_file_sha256(&format!("ftp://u:p@127.0.0.1:{port}/clean.bin"), 1 << 20)
                .unwrap()
                .unwrap();
        assert_eq!(remote_digest, digest);

        // 5. Cancelled transfer aborts cleanly before publishing.
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let err_cancel = upload_file_handle_hashed_with_policy(
            &mut f,
            &format!("ftp://u:p@127.0.0.1:{port}/cancelled.bin"),
            Some(&cancel),
            FtpPublishPolicy::StageAndNonClobberRename,
        )
        .unwrap_err();
        assert_eq!(err_cancel.kind(), std::io::ErrorKind::Interrupted);
        assert!(!store.lock().unwrap().contains_key("cancelled.bin"));

        let temp_after: std::collections::HashSet<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy().starts_with("rf-ftp-"))
            .collect();
        assert_eq!(
            temp_before, temp_after,
            "streamed FTP upload & verify MUST leave ZERO rf-ftp-* files in %TEMP%"
        );

        // Close listener cleanly.
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = std::fs::remove_dir_all(&local_root);
    }
}
