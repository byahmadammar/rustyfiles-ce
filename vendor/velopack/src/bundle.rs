#![allow(missing_docs)]

use std::collections::HashSet;
use std::io::Cursor;
use std::{
    cell::RefCell,
    fs::{self, File},
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    rc::Rc,
};

use regex::Regex;
use semver::Version;
use xml::reader::XmlEvent;
use xml::EventReader;
use zip::ZipArchive;

use crate::{misc, Error};

#[cfg(target_os = "macos")]
use std::os::unix::fs::PermissionsExt;

#[cfg(test)]
type BundleTestHook = Box<dyn FnMut(&Path) + Send>;

#[cfg(test)]
static BEFORE_COMMIT_HOOK: std::sync::Mutex<Option<BundleTestHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
static BEFORE_PUBLISH_ITEM_HOOK: std::sync::Mutex<Option<Box<dyn FnMut(&Path, &Path) + Send>>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
static BEFORE_ROLLBACK_HOOK: std::sync::Mutex<Option<BundleTestHook>> = std::sync::Mutex::new(None);

pub trait ReadSeek: Read + Seek {}

impl<T: Read + Seek> ReadSeek for T {}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

#[cfg(target_os = "windows")]
type NodeInode = (u32, u32, u32);

#[cfg(not(target_os = "windows"))]
type NodeInode = u64;

#[cfg(target_os = "windows")]
fn to_wide_nul(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(target_os = "windows")]
fn handle_inode_and_attrs(f: &File) -> Result<(NodeInode, u32), Error> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info) }
        .map_err(|e| Error::Io(std::io::Error::from_raw_os_error((e.code().0 & 0xFFFF) as i32)))?;
    Ok((
        (info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow),
        info.dwFileAttributes,
    ))
}

#[cfg(target_os = "windows")]
fn open_pinned_non_reparse_dir(dir: &Path) -> Result<(File, NodeInode), Error> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_SHARE_READ_WRITE_NO_DELETE: u32 = 0x0001 | 0x0002;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    let f = fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ_WRITE_NO_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir)?;
    let (inode, attrs) = handle_inode_and_attrs(&f)?;
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return Err(Error::InvalidPackage(format!(
            "Directory is a symlink, reparse point, or non-directory: '{}'",
            dir.display()
        )));
    }
    Ok((f, inode))
}

#[cfg(not(target_os = "windows"))]
fn open_pinned_non_reparse_dir(dir: &Path) -> Result<(File, NodeInode), Error> {
    let m = fs::symlink_metadata(dir)?;
    if is_reparse_or_symlink(&m) || !m.is_dir() {
        return Err(Error::InvalidPackage(format!(
            "Directory is a symlink, reparse point, or non-directory: '{}'",
            dir.display()
        )));
    }
    let f = File::open(dir)?;
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        f.metadata()?.ino()
    };
    #[cfg(not(unix))]
    let inode = 0u64;
    Ok((f, inode))
}

#[cfg(target_os = "windows")]
fn inspect_path_inode_no_follow(path: &Path) -> Result<NodeInode, Error> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    let f = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(0x0007)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let (inode, _) = handle_inode_and_attrs(&f)?;
    Ok(inode)
}

#[cfg(not(target_os = "windows"))]
fn inspect_path_inode_no_follow(path: &Path) -> Result<NodeInode, Error> {
    let m = fs::symlink_metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(m.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        Ok(0)
    }
}

/// Atomically renames `src` to `dst` WITHOUT replacing any existing file or directory at `dst` (`B02-06`).
#[cfg(target_os = "windows")]
fn atomic_move_without_replacement(src: &Path, dst: &Path) -> Result<(), Error> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS};

    let src_w = to_wide_nul(src);
    let dst_w = to_wide_nul(dst);
    // `MOVE_FILE_FLAGS(0)` omits `MOVEFILE_REPLACE_EXISTING`, guaranteeing the NT kernel fails
    // atomically with `ERROR_ALREADY_EXISTS` / `ERROR_FILE_EXISTS` if `dst` appeared concurrently!
    unsafe { MoveFileExW(PCWSTR(src_w.as_ptr()), PCWSTR(dst_w.as_ptr()), MOVE_FILE_FLAGS(0)) }.map_err(|e| {
        let raw = (e.code().0 & 0xFFFF) as i32;
        if raw == 80 || raw == 183 {
            Error::InvalidPackage(format!(
                "Race/collision refused atomic non-replacing publish into '{}'",
                dst.display()
            ))
        } else {
            Error::Io(std::io::Error::from_raw_os_error(raw))
        }
    })
}

#[cfg(not(target_os = "windows"))]
fn atomic_move_without_replacement(src: &Path, dst: &Path) -> Result<(), Error> {
    if fs::symlink_metadata(dst).is_ok() {
        return Err(Error::InvalidPackage(format!(
            "Race/collision refused non-replacing publish into '{}'",
            dst.display()
        )));
    }
    fs::rename(src, dst)?;
    Ok(())
}

/// Removes a file or empty directory strictly if its live open-handle identity still equals
/// `expected_inode` (`B02-06`), refusing to touch any replacement object and surfacing all failures.
#[cfg(target_os = "windows")]
fn remove_node_if_inode_matches(path: &Path, expected_inode: NodeInode, is_dir: bool) -> Result<(), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FileBasicInfo, FileDispositionInfo, SetFileInformationByHandle, FILE_BASIC_INFO,
        FILE_DISPOSITION_INFO,
    };

    const DELETE_RIGHT: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
    const FILE_ATTRIBUTE_READONLY: u32 = 0x0001;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0080;

    let flags = if is_dir {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    } else {
        FILE_FLAG_OPEN_REPARSE_POINT
    };
    let open_with = |access: u32, custom: u32| {
        fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(0x0007)
            .custom_flags(custom)
            .open(path)
    };
    let (handle, can_clear_ro) = match open_with(DELETE_RIGHT | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES, flags) {
        Ok(f) => (f, true),
        Err(_) => match open_with(DELETE_RIGHT | FILE_READ_ATTRIBUTES, flags) {
            Ok(f) => (f, false),
            Err(_) if !is_dir => match open_with(
                DELETE_RIGHT | FILE_READ_ATTRIBUTES,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ) {
                Ok(f) => (f, false),
                Err(e) => {
                    return Err(format!("failed to open '{}' for rollback: {e}", path.display()));
                }
            },
            Err(e) => {
                return Err(format!("failed to open '{}' for rollback: {e}", path.display()));
            }
        },
    };
    let (actual_inode, attrs) = handle_inode_and_attrs(&handle)
        .map_err(|e| format!("failed to inspect '{}' handle before rollback: {e}", path.display()))?;
    if actual_inode != expected_inode {
        return Err(format!(
            "retained '{}' (object identity changed before rollback: expected {:?}, found {:?})",
            path.display(),
            expected_inode,
            actual_inode
        ));
    }
    if is_dir && (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return Err(format!("retained '{}' (expected directory became non-directory)", path.display()));
    }

    let raw_h = HANDLE(handle.as_raw_handle());
    let was_ro = (attrs & FILE_ATTRIBUTE_READONLY) != 0;
    if was_ro && can_clear_ro {
        let cleared = if is_dir {
            attrs & !FILE_ATTRIBUTE_READONLY
        } else {
            (attrs & !FILE_ATTRIBUTE_READONLY).max(FILE_ATTRIBUTE_NORMAL)
        };
        let basic = FILE_BASIC_INFO {
            CreationTime: 0,
            LastAccessTime: 0,
            LastWriteTime: 0,
            ChangeTime: 0,
            FileAttributes: cleared,
        };
        let _ = unsafe {
            SetFileInformationByHandle(
                raw_h,
                FileBasicInfo,
                (&basic as *const FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
    }

    let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
    unsafe {
        SetFileInformationByHandle(
            raw_h,
            FileDispositionInfo,
            (&disp as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .map_err(|e| {
        if was_ro && can_clear_ro {
            let restore = FILE_BASIC_INFO {
                CreationTime: 0,
                LastAccessTime: 0,
                LastWriteTime: 0,
                ChangeTime: 0,
                FileAttributes: attrs,
            };
            let _ = unsafe {
                SetFileInformationByHandle(
                    raw_h,
                    FileBasicInfo,
                    (&restore as *const FILE_BASIC_INFO).cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
            };
        }
        format!("failed to roll back '{}': {e}", path.display())
    })
}

#[cfg(not(target_os = "windows"))]
fn remove_node_if_inode_matches(path: &Path, expected_inode: NodeInode, is_dir: bool) -> Result<(), String> {
    let actual = inspect_path_inode_no_follow(path)
        .map_err(|e| format!("failed to inspect '{}' before rollback: {e}", path.display()))?;
    if actual != expected_inode {
        return Err(format!("retained '{}' (identity changed before rollback)", path.display()));
    }
    let res = if is_dir { fs::remove_dir(path) } else { fs::remove_file(path) };
    res.map_err(|e| format!("failed to roll back '{}': {e}", path.display()))
}

/// Creates `stage_path` on Windows with an explicit `SE_DACL_PROTECTED` (non-inheriting) DACL
/// granting access strictly to the current process token user, `SYSTEM`, and `BUILTIN\Administrators`
/// so staging never inherits permissive parent directory ACLs (`B02-06`).
#[cfg(target_os = "windows")]
fn create_protected_staging_dir(stage_path: &Path) -> Result<(File, NodeInode), Error> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        AddAccessAllowedAceEx, GetLengthSid, GetTokenInformation, InitializeAcl,
        InitializeSecurityDescriptor, SetSecurityDescriptorControl, SetSecurityDescriptorDacl,
        TokenUser, ACL, ACL_REVISION, CONTAINER_INHERIT_ACE, OBJECT_INHERIT_ACE,
        PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::Storage::FileSystem::CreateDirectoryW;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const GENERIC_ALL_MASK: u32 = 0x1000_0000;
    const SD_REVISION: u32 = 1;

    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|e| Error::InvalidPackage(format!("Failed to open current process token for staging ACL: {e}")))?;
        let _tok_guard = TokenGuard(token);

        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            return Err(Error::InvalidPackage("Failed to size TokenUser buffer for staging ACL".into()));
        }
        let mut token_buf = vec![0u64; (needed as usize).div_ceil(8)];
        GetTokenInformation(
            token,
            TokenUser,
            Some(token_buf.as_mut_ptr().cast()),
            (token_buf.len() * 8) as u32,
            &mut needed,
        )
        .map_err(|e| Error::InvalidPackage(format!("Failed to query TokenUser for staging ACL: {e}")))?;
        let token_user = &*(token_buf.as_ptr() as *const TOKEN_USER);
        let user_sid = token_user.User.Sid;

        // Well-known `NT AUTHORITY\SYSTEM` (S-1-5-18) and `BUILTIN\Administrators` (S-1-5-32-544) SIDs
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
            .map_err(|e| Error::InvalidPackage(format!("InitializeAcl failed: {e}")))?;

        let inherit = CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE;
        for sid in [user_sid, psid_sys, psid_adm] {
            AddAccessAllowedAceEx(pacl, ACL_REVISION, inherit, GENERIC_ALL_MASK, sid)
                .map_err(|e| Error::InvalidPackage(format!("AddAccessAllowedAceEx failed: {e}")))?;
        }

        let mut sd = SECURITY_DESCRIPTOR::default();
        let psd = PSECURITY_DESCRIPTOR((&mut sd as *mut SECURITY_DESCRIPTOR).cast());
        InitializeSecurityDescriptor(psd, SD_REVISION)
            .map_err(|e| Error::InvalidPackage(format!("InitializeSecurityDescriptor failed: {e}")))?;
        SetSecurityDescriptorDacl(psd, true, Some(pacl), false)
            .map_err(|e| Error::InvalidPackage(format!("SetSecurityDescriptorDacl failed: {e}")))?;
        SetSecurityDescriptorControl(psd, SE_DACL_PROTECTED, SE_DACL_PROTECTED)
            .map_err(|e| Error::InvalidPackage(format!("SetSecurityDescriptorControl failed: {e}")))?;

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: (&mut sd as *mut SECURITY_DESCRIPTOR).cast(),
            bInheritHandle: false.into(),
        };
        let stage_w = to_wide_nul(stage_path);
        CreateDirectoryW(PCWSTR(stage_w.as_ptr()), Some(&sa))
            .map_err(|e| Error::Io(std::io::Error::from_raw_os_error((e.code().0 & 0xFFFF) as i32)))?;
    }

    match open_pinned_non_reparse_dir(stage_path) {
        Ok(res) => Ok(res),
        Err(e) => {
            let _ = fs::remove_dir_all(stage_path);
            Err(e)
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn create_protected_staging_dir(stage_path: &Path) -> Result<(File, NodeInode), Error> {
    fs::create_dir(stage_path)?;
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(stage_path, fs::Permissions::from_mode(0o700));
    }
    match open_pinned_non_reparse_dir(stage_path) {
        Ok(res) => Ok(res),
        Err(e) => {
            let _ = fs::remove_dir_all(stage_path);
            Err(e)
        }
    }
}

/// Ensures `root` and every intermediate parent directory of `target_file` underneath `root`
/// exist as real non-reparse directories AND returns pinned open directory handles (omitting
/// `FILE_SHARE_DELETE` on Windows) plus any newly-created `(dir_path, dir_inode)` entries so no
/// parent directory can be deleted, renamed, or replaced with a junction while `target_file` is
/// created or published (`B02-06`).
fn ensure_and_pin_non_reparse_parent_dirs(
    root: &Path,
    target_file: &Path,
    expected_root_id: Option<NodeInode>,
) -> Result<(Vec<File>, Vec<(PathBuf, NodeInode)>), Error> {
    let rel = target_file
        .strip_prefix(root)
        .map_err(|_| Error::InvalidPackage(format!("Extraction path '{}' escaped root '{}'", target_file.display(), root.display())))?;

    let mut pinned_handles: Vec<File> = Vec::new();
    let mut created_dirs: Vec<(PathBuf, NodeInode)> = Vec::new();

    let (root_file, root_id) = match open_pinned_non_reparse_dir(root) {
        Ok(pair) => pair,
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound && expected_root_id.is_none() => {
            fs::create_dir_all(root)?;
            let (f, id) = open_pinned_non_reparse_dir(root)?;
            created_dirs.push((root.to_path_buf(), id));
            (f, id)
        }
        Err(other) => return Err(other),
    };
    if let Some(exp_id) = expected_root_id {
        if root_id != exp_id {
            return Err(Error::InvalidPackage(format!(
                "Target root directory '{}' identity changed before commit",
                root.display()
            )));
        }
    }
    pinned_handles.push(root_file);

    let mut cur = root.to_path_buf();
    let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
    for comp in parent_rel.components() {
        match comp {
            std::path::Component::Normal(seg) => cur.push(seg),
            std::path::Component::CurDir => continue,
            _ => {
                return Err(Error::InvalidPackage(format!(
                    "Disallowed parent component in extraction target: '{}'",
                    target_file.display()
                )));
            }
        }
        match open_pinned_non_reparse_dir(&cur) {
            Ok((f, _)) => pinned_handles.push(f),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur)?;
                let (f, id) = open_pinned_non_reparse_dir(&cur)?;
                created_dirs.push((cur.clone(), id));
                pinned_handles.push(f);
            }
            Err(other) => return Err(other),
        }
    }
    Ok((pinned_handles, created_dirs))
}

fn ensure_non_reparse_parent_dirs(root: &Path, target_file: &Path) -> Result<Vec<File>, Error> {
    ensure_and_pin_non_reparse_parent_dirs(root, target_file, None).map(|(handles, _)| handles)
}

/// Atomically creates a brand-new output file without following reparse points and refusing
/// any pre-existing file, directory, symlink, or duplicate entry collision.
fn create_new_non_reparse_file(path: &Path) -> Result<File, Error> {
    if fs::symlink_metadata(path).is_ok() {
        return Err(Error::InvalidPackage(format!(
            "Refusing unapproved overwrite or collision at extraction target: '{}'",
            path.display()
        )));
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            Error::InvalidPackage(format!(
                "Refusing unapproved overwrite or collision at extraction target: '{}'",
                path.display()
            ))
        } else {
            Error::Io(e)
        }
    })
}

/// Recursively verifies that an existing target directory contains no symlinks or NTFS reparse points.
fn reject_any_reparse_in_existing_tree(dir: &Path) -> Result<(), Error> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::Io(e)),
    };
    if is_reparse_or_symlink(&meta) || !meta.is_dir() {
        return Err(Error::InvalidPackage(format!(
            "Target directory is a symlink, reparse point, or non-directory: '{}'",
            dir.display()
        )));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        let m = fs::symlink_metadata(&p)?;
        if is_reparse_or_symlink(&m) {
            return Err(Error::InvalidPackage(format!(
                "Pre-existing reparse point inside destination directory: '{}'",
                p.display()
            )));
        }
        if m.is_dir() {
            reject_any_reparse_in_existing_tree(&p)?;
        }
    }
    Ok(())
}

/// Fresh private staging directory protected by an explicit non-inheriting owner-only DACL and
/// pinned directory handle, cleaning itself up on drop unless committed (`B02-06`).
struct StagingGuard {
    path: PathBuf,
    parent_path: PathBuf,
    expected_parent_id: NodeInode,
    expected_target_id: Option<NodeInode>,
    stage_id: NodeInode,
    stage_pin: Option<File>,
    committed: bool,
}

impl StagingGuard {
    fn new_beside(target_dir: &Path) -> Result<Self, Error> {
        let parent = target_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| Error::InvalidPackage(format!("Target directory has no parent for staging: '{}'", target_dir.display())))?;
        let (_parent_pin, expected_parent_id) = match open_pinned_non_reparse_dir(parent) {
            Ok(pair) => pair,
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(parent)?;
                open_pinned_non_reparse_dir(parent)?
            }
            Err(other) => return Err(other),
        };
        let expected_target_id = match open_pinned_non_reparse_dir(target_dir) {
            Ok((_tpin, tid)) => Some(tid),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(other) => return Err(other),
        };
        let stage_path = parent.join(format!(".velopack-stage-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
        let (stage_file, stage_id) = create_protected_staging_dir(&stage_path)?;
        Ok(Self {
            path: stage_path,
            parent_path: parent.to_path_buf(),
            expected_parent_id,
            expected_target_id,
            stage_id,
            stage_pin: Some(stage_file),
            committed: false,
        })
    }

    /// Commits all staged entries into `target_dir` atomically without replacing any pre-existing
    /// or late-created file, keeping parent directories pinned without `FILE_SHARE_DELETE` across
    /// publication, verifying object identities on rollback, and surfacing any rollback failures (`B02-06`).
    fn commit_into(mut self, target_dir: &Path, staged_rel_paths: &[PathBuf]) -> Result<(), Error> {
        #[cfg(test)]
        if let Some(hook) = BEFORE_COMMIT_HOOK.lock().unwrap().as_mut() {
            hook(target_dir);
        }

        // Pin `parent_path` without `FILE_SHARE_DELETE` and verify its directory identity has not changed!
        let (_parent_pin, live_parent_id) = open_pinned_non_reparse_dir(&self.parent_path)?;
        if live_parent_id != self.expected_parent_id {
            return Err(Error::InvalidPackage(format!(
                "Staging parent directory '{}' identity changed before commit",
                self.parent_path.display()
            )));
        }

        // Verify staging root itself still matches `self.stage_id`
        if let Some(ref spin) = self.stage_pin {
            #[cfg(target_os = "windows")]
            {
                let (live_stage_id, _) = handle_inode_and_attrs(spin)?;
                if live_stage_id != self.stage_id {
                    return Err(Error::InvalidPackage("Staging root identity changed before commit".into()));
                }
            }
            let _ = spin;
        }

        // Path A: `target_dir` did not exist when staging began — publish the whole directory in
        // one atomic non-replacing `MoveFileExW(..., MOVE_FILE_FLAGS(0))` while `_parent_pin` holds
        // `parent_path` against deletion/junction swap!
        if self.expected_target_id.is_none() {
            if fs::symlink_metadata(target_dir).is_ok() {
                return Err(Error::InvalidPackage(format!(
                    "Late destination directory or file appeared before commit: '{}'",
                    target_dir.display()
                )));
            }
            self.stage_pin = None;
            atomic_move_without_replacement(&self.path, target_dir)?;
            let (_published_pin, published_id) = open_pinned_non_reparse_dir(target_dir)?;
            if published_id != self.stage_id {
                return Err(Error::InvalidPackage(format!(
                    "Published directory '{}' identity mismatch after atomic move",
                    target_dir.display()
                )));
            }
            self.committed = true;
            return Ok(());
        }

        // Path B: `target_dir` already existed when staging began — verify no reparse points exist
        // anywhere inside `target_dir`, pin `target_dir` and every intermediate parent directory
        // without `FILE_SHARE_DELETE`, and publish each staged item via `MoveFileExW(..., MOVE_FILE_FLAGS(0))`
        // (never deleting/re-creating `target_dir` and never replacing a late destination file!).
        let expected_tid = self.expected_target_id.unwrap();
        let (target_root_pin, live_tid) = open_pinned_non_reparse_dir(target_dir)?;
        if live_tid != expected_tid {
            return Err(Error::InvalidPackage(format!(
                "Target directory '{}' was replaced or redirected before commit",
                target_dir.display()
            )));
        }
        reject_any_reparse_in_existing_tree(target_dir)?;

        for rel in staged_rel_paths {
            let dst = target_dir.join(rel);
            if fs::symlink_metadata(&dst).is_ok() {
                return Err(Error::InvalidPackage(format!(
                    "Refusing unapproved overwrite of pre-existing path in target directory: '{}'",
                    dst.display()
                )));
            }
        }

        let mut sub_parent_pins: Vec<File> = Vec::new();
        let mut created_dirs: Vec<(PathBuf, NodeInode)> = Vec::new();
        let mut moved_items: Vec<(PathBuf, NodeInode)> = Vec::with_capacity(staged_rel_paths.len());

        for rel in staged_rel_paths {
            let src = self.path.join(rel);
            let dst = target_dir.join(rel);
            let step_res = (|| -> Result<NodeInode, Error> {
                let (pins, new_dirs) =
                    ensure_and_pin_non_reparse_parent_dirs(target_dir, &dst, Some(expected_tid))?;
                sub_parent_pins.extend(pins);
                for nd in new_dirs {
                    if !created_dirs.iter().any(|(p, _)| p == &nd.0) {
                        created_dirs.push(nd);
                    }
                }

                #[cfg(test)]
                if let Some(hook) = BEFORE_PUBLISH_ITEM_HOOK.lock().unwrap().as_mut() {
                    hook(&src, &dst);
                }

                let src_inode = inspect_path_inode_no_follow(&src)?;
                atomic_move_without_replacement(&src, &dst)?;
                let dst_inode = inspect_path_inode_no_follow(&dst)?;
                if dst_inode != src_inode {
                    return Err(Error::InvalidPackage(format!(
                        "Published item '{}' identity changed immediately after move",
                        dst.display()
                    )));
                }
                Ok(dst_inode)
            })();

            match step_res {
                Ok(inode) => moved_items.push((dst, inode)),
                Err(commit_err) => {
                    #[cfg(test)]
                    if let Some(hook) = BEFORE_ROLLBACK_HOOK.lock().unwrap().as_mut() {
                        hook(target_dir);
                    }

                    let mut rolled_back = 0usize;
                    let mut rollback_issues: Vec<String> = Vec::new();
                    for (m_path, exp_inode) in moved_items.into_iter().rev() {
                        match remove_node_if_inode_matches(&m_path, exp_inode, false) {
                            Ok(()) => rolled_back += 1,
                            Err(issue) => rollback_issues.push(issue),
                        }
                    }
                    drop(sub_parent_pins);
                    created_dirs.sort_by(|a, b| b.0.components().count().cmp(&a.0.components().count()));
                    for (d_path, exp_dir_inode) in created_dirs {
                        if let Err(issue) = remove_node_if_inode_matches(&d_path, exp_dir_inode, true) {
                            if !issue.contains("145") && !issue.to_ascii_lowercase().contains("not empty") {
                                rollback_issues.push(issue);
                            }
                        }
                    }
                    drop(target_root_pin);
                    if !rollback_issues.is_empty() {
                        return Err(Error::InvalidPackage(format!(
                            "Commit into '{}' failed ({commit_err}); partial recovery summary (rolled_back={rolled_back}, unresolved={}): {}",
                            target_dir.display(),
                            rollback_issues.len(),
                            rollback_issues.join("; ")
                        )));
                    }
                    return Err(commit_err);
                }
            }
        }

        drop(sub_parent_pins);
        drop(target_root_pin);
        Ok(())
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        self.stage_pin = None;
        if !self.committed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Resolves a relative path inside a Velopack bundle strictly underneath `base`,
/// rejecting any path traversal (`..`), root/drive prefixes, NUL bytes, or NTFS ADS colons.
fn safe_join_under(base: &Path, rel: &str) -> Result<PathBuf, Error> {
    if rel.is_empty() || rel.contains('\0') || rel.contains(':') || rel.starts_with('/') || rel.starts_with('\\') {
        return Err(Error::InvalidPackage(format!("Unsafe bundle entry path: '{rel}'")));
    }
    let normalized = rel.replace('\\', "/");
    let mut clean = PathBuf::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.trim_end_matches(['.', ' ']).is_empty() {
            return Err(Error::InvalidPackage(format!("Path traversal in bundle entry: '{rel}'")));
        }
        clean.push(part);
    }
    if clean.as_os_str().is_empty() {
        return Err(Error::InvalidPackage(format!("Empty bundle entry path: '{rel}'")));
    }
    Ok(base.join(clean))
}

/// Validates that a relative symlink target inside a bundle stays strictly underneath `base`.
#[cfg(not(target_os = "linux"))]
fn validate_relative_symlink_target(base: &Path, link_path: &Path, target: &Path) -> Result<(), Error> {
    let target_str = target.to_string_lossy();
    if target.is_absolute() || target_str.contains('\0') || target_str.contains(':') || target_str.starts_with('/') || target_str.starts_with('\\') {
        return Err(Error::InvalidPackage(format!("Unsafe symlink target in bundle: '{target_str}'")));
    }
    let rel_link = link_path
        .strip_prefix(base)
        .map_err(|_| Error::InvalidPackage("Symlink path escaped bundle destination".into()))?;
    let mut depth: isize = (rel_link.components().count() as isize) - 1;
    if depth < 0 {
        return Err(Error::InvalidPackage("Invalid symlink parent depth".into()));
    }
    for comp in target.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(_) => depth += 1,
            std::path::Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(Error::InvalidPackage(format!("Symlink target escapes bundle root: '{target_str}'")));
                }
            }
            _ => return Err(Error::InvalidPackage(format!("Disallowed component in symlink target: '{target_str}'"))),
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct BundleZip<'a> {
    zip: Rc<RefCell<ZipArchive<Box<dyn ReadSeek + 'a>>>>,
    zip_from_file: bool,
    zip_range: Option<&'a [u8]>,
    file_path: Option<PathBuf>,
    manifest: Option<Manifest>,
}

pub fn load_bundle_from_file<'a, P: AsRef<Path>>(file_name: P) -> Result<BundleZip<'a>, Error> {
    let file_name = file_name.as_ref();
    debug!("Loading bundle from file '{:?}'...", file_name);
    let file = misc::retry_io(|| File::open(file_name))?;
    let cursor: Box<dyn ReadSeek> = Box::new(file);
    let zip = ZipArchive::new(cursor)?;
    Ok(BundleZip {
        zip: Rc::new(RefCell::new(zip)),
        zip_from_file: true,
        file_path: Some(file_name.to_owned()),
        zip_range: None,
        manifest: None,
    })
}

pub fn load_bundle_from_memory<'a>(zip_range: &'a [u8]) -> Result<BundleZip<'a>, Error> {
    info!("Loading bundle from embedded zip...");
    let cursor: Box<dyn ReadSeek> = Box::new(Cursor::new(zip_range));
    let zip = ZipArchive::new(cursor)?;
    Ok(BundleZip {
        zip: Rc::new(RefCell::new(zip)),
        zip_from_file: false,
        zip_range: Some(zip_range),
        file_path: None,
        manifest: None,
    })
}

#[allow(dead_code)]
impl BundleZip<'_> {
    pub fn copy_bundle_to_file<T: AsRef<Path>>(&self, output_file_path: T) -> Result<(), Error> {
        let nupkg_path = output_file_path.as_ref();
        if self.zip_from_file {
            misc::retry_io(|| fs::copy(self.file_path.clone().unwrap(), nupkg_path))?;
        } else {
            misc::retry_io(|| fs::write(nupkg_path, self.zip_range.unwrap()))?;
        }
        Ok(())
    }

    pub fn calculate_size(&self) -> (u64, u64) {
        let mut total_uncompressed_size = 0u64;
        let mut total_compressed_size = 0u64;
        let mut archive = self.zip.borrow_mut();

        for i in 0..archive.len() {
            if let Ok(file) = archive.by_index(i) {
                total_uncompressed_size += file.size();
                total_compressed_size += file.compressed_size();
            }
        }

        (total_compressed_size, total_uncompressed_size)
    }

    pub fn get_splash_bytes(&self) -> Option<Vec<u8>> {
        let splash_idx = self.find_zip_file(|name| name.contains("splashimage"));
        if splash_idx.is_none() {
            warn!("Could not find splash image in bundle.");
            return None;
        }

        let mut archive = self.zip.borrow_mut();
        let mut sf = match archive.by_index(splash_idx.unwrap()) {
            Ok(f) => f,
            Err(_) => {
                warn!("Could not find splash image in bundle.");
                return None;
            }
        };

        let mut bytes = Vec::new();
        if sf.read_to_end(&mut bytes).is_err() {
            warn!("Could not find splash image in bundle.");
            return None;
        }

        if bytes.is_empty() {
            warn!("Could not find splash image in bundle.");
            return None;
        }

        Some(bytes)
    }

    pub fn find_zip_file<F>(&self, predicate: F) -> Option<usize>
    where
        F: Fn(&str) -> bool,
    {
        let mut archive = self.zip.borrow_mut();
        for i in 0..archive.len() {
            if let Ok(file) = archive.by_index(i) {
                if let Ok(name) = file.name() {
                    if predicate(&name) {
                        return Some(i);
                    }
                }
            }
        }
        None
    }

    pub fn extract_zip_idx_to_path<T: AsRef<Path>>(&self, index: usize, path: T) -> Result<(), Error> {
        self.extract_zip_idx_to_path_with_progress(index, path, |_| {})
    }

    pub fn extract_zip_idx_to_path_with_progress<T: AsRef<Path>, P: Fn(i16)>(&self, index: usize, path: T, progress: P) -> Result<(), Error> {
        let path = path.as_ref();
        let parent = path
            .parent()
            .ok_or_else(|| Error::InvalidPackage(format!("Extraction path has no parent directory: '{}'", path.display())))?;
        self.extract_zip_idx_to_path_under_root(index, parent, path, progress)
    }

    fn extract_zip_idx_to_path_under_root<P: Fn(i16)>(&self, index: usize, root: &Path, path: &Path, progress: P) -> Result<(), Error> {
        debug!("Extracting zip file to path: {:?}", path);
        let _pinned_parents = ensure_non_reparse_parent_dirs(root, path)?;

        let mut archive = self.zip.borrow_mut();
        let mut file = archive.by_index(index)?;
        let total_size = file.size();
        let mut outfile = create_new_non_reparse_file(path)?;
        #[cfg(target_os = "windows")]
        let created_inode = handle_inode_and_attrs(&outfile)?.0;
        #[cfg(not(target_os = "windows"))]
        let created_inode = inspect_path_inode_no_follow(path)?;
        let mut buffer = [0u8; 64000];

        let write_res = (|| -> Result<(), Error> {
            let mut bytes_written: u64 = 0;
            debug!("Writing file to disk with 64k buffer: {:?}", path);
            loop {
                let len = file.read(&mut buffer)?;
                if len == 0 {
                    break;
                }
                outfile.write_all(&buffer[..len])?;
                bytes_written += len as u64;
                if total_size > 0 {
                    progress(((bytes_written as f64 / total_size as f64) * 100.0) as i16);
                }
            }
            outfile.flush()?;
            Ok(())
        })();

        drop(outfile);
        if let Err(err) = write_res {
            if let Err(cleanup_err) = remove_node_if_inode_matches(path, created_inode, false) {
                return Err(Error::InvalidPackage(format!(
                    "Extraction of '{}' failed ({err}); partial file cleanup issue: {cleanup_err}",
                    path.display()
                )));
            }
            return Err(err);
        }

        Ok(())
    }

    pub fn extract_zip_predicate_to_path<F, T: AsRef<Path>>(&self, predicate: F, path: T) -> Result<usize, Error>
    where
        F: Fn(&str) -> bool,
    {
        self.extract_zip_predicate_to_path_with_progress(predicate, path, |_| {})
    }

    pub fn extract_zip_predicate_to_path_with_progress<F, T: AsRef<Path>, P: Fn(i16)>(
        &self,
        predicate: F,
        path: T,
        progress: P,
    ) -> Result<usize, Error>
    where
        F: Fn(&str) -> bool,
    {
        let idx = self.find_zip_file(predicate);
        if idx.is_none() {
            return Err(Error::InvalidPackage("(zip bundle predicate not found)".to_owned()));
        }
        let idx = idx.unwrap();
        self.extract_zip_idx_to_path_with_progress(idx, path, progress)?;
        Ok(idx)
    }

    pub fn read_manifest(&mut self) -> Result<Manifest, Error> {
        if let Some(manifest) = &self.manifest {
            return Ok(manifest.clone());
        }

        let nuspec_idx = self
            .find_zip_file(|name| name.ends_with(".nuspec"))
            .ok_or(Error::InvalidPackage("No .nuspec manifest found".into()))?;

        let mut contents = String::new();
        let mut archive = self.zip.borrow_mut();
        archive.by_index(nuspec_idx)?.read_to_string(&mut contents)?;
        let app = read_manifest_from_string(&contents)?;

        self.manifest = Some(app.clone());
        Ok(app)
    }

    pub fn len(&self) -> usize {
        let archive = self.zip.borrow();
        archive.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get_file_names(&self) -> Result<Vec<String>, Error> {
        let mut files: Vec<String> = Vec::new();
        let mut archive = self.zip.borrow_mut();
        for i in 0..archive.len() {
            let file = archive.by_index(i)?;
            let key = file.name()?;
            files.push(key.into_owned());
        }
        Ok(files)
    }

    #[cfg(not(target_os = "linux"))]
    fn create_symlink(link_path: &PathBuf, target_path: &PathBuf) -> Result<(), Error> {
        #[cfg(target_os = "windows")]
        {
            let absolute_path = link_path.parent().unwrap().join(target_path);
            trace!(
                "Creating symlink '{:?}' -> '{:?}', target isfile={}, isdir={}, relative={:?}",
                link_path,
                absolute_path,
                absolute_path.is_file(),
                absolute_path.is_dir(),
                target_path
            );
            if absolute_path.is_file() {
                std::os::windows::fs::symlink_file(target_path, link_path)?;
            } else if absolute_path.is_dir() {
                std::os::windows::fs::symlink_dir(target_path, link_path)?;
            } else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("Target path '{:?}' does not exist or is of an invalid type", absolute_path),
                )
                .into());
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            std::os::unix::fs::symlink(target_path, link_path)?;
        }
        Ok(())
    }

    /// Extracts all `_ExecutionStub.exe` files from the archive to the given directory via a fresh
    /// private staging root, rejecting duplicate collisions, reparse points, and propagating any error.
    pub fn extract_stubs_to_dir<P: AsRef<Path>>(&self, dir: P) -> Result<(), Error> {
        let dir = dir.as_ref();
        reject_any_reparse_in_existing_tree(dir)?;
        let stub_suffix = "_ExecutionStub.exe";
        let len = self.len();
        let mut planned: Vec<(usize, String)> = Vec::new();
        let mut seen_names: HashSet<String> = HashSet::new();

        {
            let mut archive = self.zip.borrow_mut();
            for i in 0..len {
                let file = archive.by_index(i)?;
                let name = file.name()?.into_owned();
                let file_name = match name.rsplit(&['/', '\\']).next() {
                    Some(n) if n.ends_with(stub_suffix) => n.to_string(),
                    _ => continue,
                };
                let dest_name = file_name.replace(stub_suffix, ".exe");
                let _ = safe_join_under(dir, &dest_name)?;
                if !seen_names.insert(dest_name.to_lowercase()) {
                    return Err(Error::InvalidPackage(format!(
                        "Duplicate stub output collision in bundle: '{dest_name}'"
                    )));
                }
                planned.push((i, dest_name));
            }
        }

        if planned.is_empty() {
            return Ok(());
        }

        let stage = StagingGuard::new_beside(dir)?;
        let mut staged_rels: Vec<PathBuf> = Vec::with_capacity(planned.len());
        for (idx, dest_name) in planned {
            let staged_path = safe_join_under(&stage.path, &dest_name)?;
            let rel = staged_path
                .strip_prefix(&stage.path)
                .map_err(|_| Error::InvalidPackage("Stub path escaped staging root".into()))?
                .to_path_buf();
            info!("Extracting stub index {} to staged '{:?}'", idx, staged_path);
            self.extract_zip_idx_to_path_under_root(idx, &stage.path, &staged_path, |_| {})?;
            staged_rels.push(rel);
        }
        stage.commit_into(dir, &staged_rels)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn extract_lib_contents_to_path<P: AsRef<Path>, F: Fn(i16)>(&self, current_path: P, progress: F) -> Result<(), Error> {
        let current_path = current_path.as_ref();
        reject_any_reparse_in_existing_tree(current_path)?;
        let files = self.get_file_names()?;
        let num_files = files.len();

        info!("Extracting {} app files to '{:?}' via private staging root...", num_files, current_path);
        let stage = StagingGuard::new_beside(current_path)?;
        let mut seen_outputs: HashSet<String> = HashSet::new();
        let mut staged_rels: Vec<PathBuf> = Vec::new();

        let re = Regex::new(r"lib[\\\/][^\\\/]*[\\\/]").unwrap();
        let stub_regex = Regex::new("_ExecutionStub.exe$").unwrap();
        let symlink_regex = Regex::new(".__symlink$").unwrap();
        let updater_idx = self.find_zip_file(|name| name.ends_with("Squirrel.exe"));

        #[cfg(target_os = "windows")]
        {
            let nuspec_idx = self
                .find_zip_file(|name| name.ends_with(".nuspec"))
                .ok_or_else(|| Error::InvalidPackage("No .nuspec manifest found".into()))?;
            let nuspec_staged = safe_join_under(&stage.path, "sq.version")?;
            seen_outputs.insert("sq.version".to_string());
            self.extract_zip_idx_to_path_under_root(nuspec_idx, &stage.path, &nuspec_staged, |_| {})?;
            staged_rels.push(PathBuf::from("sq.version"));
        }

        // Extract symlinks after regular files, still strictly inside `stage.path`.
        let mut symlinks: Vec<(usize, PathBuf, PathBuf)> = Vec::new();

        for (i, key) in files.iter().enumerate() {
            if Some(i) == updater_idx || !re.is_match(key) || key.ends_with('/') || key.ends_with('\\') {
                debug!("    {} Skipped '{}'", i, key);
                continue;
            }

            let file_path_in_zip = re.replace(key, "").to_string();

            if symlink_regex.is_match(&file_path_in_zip) {
                let sym_key = symlink_regex.replace(&file_path_in_zip, "").to_string();
                let staged_link = safe_join_under(&stage.path, &sym_key)?;
                let rel = staged_link
                    .strip_prefix(&stage.path)
                    .map_err(|_| Error::InvalidPackage("Symlink path escaped staging root".into()))?
                    .to_path_buf();
                let rel_key = rel.to_string_lossy().replace('/', "\\").to_lowercase();
                if !seen_outputs.insert(rel_key) {
                    return Err(Error::InvalidPackage(format!(
                        "Duplicate output collision in bundle: '{sym_key}'"
                    )));
                }
                symlinks.push((i, staged_link, rel));
                continue;
            }

            if stub_regex.is_match(&file_path_in_zip) {
                debug!("    {} Skipped Stub (obsolete) '{}'", i, key);
                continue;
            }

            let staged_file = safe_join_under(&stage.path, &file_path_in_zip)?;
            let rel = staged_file
                .strip_prefix(&stage.path)
                .map_err(|_| Error::InvalidPackage("Entry path escaped staging root".into()))?
                .to_path_buf();
            let rel_key = rel.to_string_lossy().replace('/', "\\").to_lowercase();
            if !seen_outputs.insert(rel_key) {
                return Err(Error::InvalidPackage(format!(
                    "Duplicate output collision in bundle: '{file_path_in_zip}'"
                )));
            }

            debug!("    {} Extracting '{}' to staged '{:?}'", i, key, staged_file);
            self.extract_zip_idx_to_path_under_root(i, &stage.path, &staged_file, |_| {})?;
            staged_rels.push(rel);

            #[cfg(target_os = "macos")]
            {
                if let Err(e) = std::fs::set_permissions(&staged_file, std::fs::Permissions::from_mode(0o755)) {
                    warn!("Failed to set mode 755 on '{:?}': {:?}", staged_file, e);
                }
            }

            progress(((i as f32 / num_files as f32) * 100.0) as i16);
        }

        for (i, link_path, rel) in symlinks {
            let contents = {
                let mut archive = self.zip.borrow_mut();
                let mut file = archive.by_index(i)?;
                let mut s = String::new();
                file.read_to_string(&mut s)?;
                s
            };
            info!("    {} Creating staged symlink '{:?}' -> '{}'", i, link_path, contents);

            let contents = contents.trim_end_matches('/');
            #[cfg(target_os = "windows")]
            let contents = contents.replace('/', "\\");
            let contents = PathBuf::from(contents);
            validate_relative_symlink_target(&stage.path, &link_path, &contents)?;
            let _pinned_sym_parents = ensure_non_reparse_parent_dirs(&stage.path, &link_path)?;
            if fs::symlink_metadata(&link_path).is_ok() {
                return Err(Error::InvalidPackage(format!(
                    "Duplicate symlink collision at '{}'",
                    link_path.display()
                )));
            }
            Self::create_symlink(&link_path, &contents)?;
            staged_rels.push(rel);
        }

        stage.commit_into(current_path, &staged_rels)
    }
}

#[derive(Debug, derivative::Derivative, Clone)]
#[derivative(Default)]
#[allow(missing_docs)]
pub struct Manifest {
    pub id: String,
    #[derivative(Default(value = "Version::new(0, 0, 0)"))]
    pub version: Version,
    pub title: String,
    pub authors: String,
    pub description: String,
    pub machine_architecture: String,
    pub runtime_dependencies: String,
    pub main_exe: String,
    pub os: String,
    pub os_min_version: String,
    pub channel: String,
    pub shortcut_locations: String,
    pub shortcut_aumid: String,
    pub release_notes: String,
    pub release_notes_html: String,
    pub splash_progress_color: String,
}

/// Parse manifest object from an XML string.
pub fn read_manifest_from_string(xml: &str) -> Result<Manifest, Error> {
    let mut obj: Manifest = Default::default();
    let cursor = Cursor::new(xml);
    let parser = EventReader::new(cursor);
    let mut vec: Vec<String> = Vec::new();
    for e in parser {
        match e {
            Ok(XmlEvent::StartElement { name, .. }) => {
                vec.push(name.local_name);
            }
            Ok(XmlEvent::Characters(text)) | Ok(XmlEvent::CData(text)) => {
                if vec.is_empty() {
                    continue;
                }
                let el_name = vec.last().unwrap();
                if el_name == "id" {
                    obj.id = text;
                } else if el_name == "version" {
                    obj.version = Version::parse(&text)?;
                } else if el_name == "title" {
                    obj.title = text;
                } else if el_name == "authors" {
                    obj.authors = text;
                } else if el_name == "description" {
                    obj.description = text;
                } else if el_name == "machineArchitecture" {
                    obj.machine_architecture = text;
                } else if el_name == "runtimeDependencies" {
                    obj.runtime_dependencies = text;
                } else if el_name == "mainExe" {
                    obj.main_exe = text;
                } else if el_name == "os" {
                    obj.os = text;
                } else if el_name == "osMinVersion" {
                    obj.os_min_version = text;
                } else if el_name == "channel" {
                    obj.channel = text;
                } else if el_name == "shortcutLocations" {
                    obj.shortcut_locations = text;
                } else if el_name == "shortcutAumid" {
                    obj.shortcut_aumid = text;
                } else if el_name == "shortcutAmuid" {
                    // legacy typo / backwards compatibility
                    obj.shortcut_aumid = text;
                } else if el_name == "releaseNotes" {
                    obj.release_notes = text;
                } else if el_name == "releaseNotesHtml" {
                    obj.release_notes_html = text;
                } else if el_name == "splashProgressColor" {
                    obj.splash_progress_color = text;
                }
            }
            Ok(XmlEvent::EndElement { .. }) => {
                vec.pop();
            }
            Err(e) => {
                error!("Error: {e}");
                break;
            }
            // There's more: https://docs.rs/xml-rs/latest/xml/reader/enum.XmlEvent.html
            _ => {}
        }
    }

    if obj.id.is_empty() {
        return Err(Error::InvalidPackage("Missing required manifest property: id".into()));
    }

    if obj.version == Version::new(0, 0, 0) {
        return Err(Error::InvalidPackage("Missing required manifest property: version".into()));
    }

    #[cfg(target_os = "windows")]
    if obj.main_exe.is_empty() {
        return Err(Error::InvalidPackage("Missing required manifest property: mainExe".into()));
    }

    if obj.title.is_empty() {
        obj.title = obj.id.clone();
    }

    Ok(obj)
}

#[derive(Debug, Clone, derivative::Derivative)]
#[derivative(Default)]
pub struct EntryNameInfo {
    pub name: String,
    #[derivative(Default(value = "Version::new(0, 0, 0)"))]
    pub version: Version,
    pub is_delta: bool,
    pub file_path: String,
}

impl EntryNameInfo {
    pub fn load_manifest(&self) -> Result<Manifest, Error> {
        let path = Path::new(&self.file_path).to_path_buf();
        let mut bundle = load_bundle_from_file(&path)?;
        bundle.read_manifest()
    }
}

lazy_static::lazy_static! {
    static ref ENTRY_SUFFIX_FULL: Regex = Regex::new(r"(?i)-full.nupkg$").unwrap();
    static ref ENTRY_SUFFIX_DELTA: Regex = Regex::new(r"(?i)-delta.nupkg$").unwrap();
    static ref ENTRY_VERSION_START: Regex = Regex::new(r"[\.-](0|[1-9]\d*)\.(0|[1-9]\d*)($|[^\d])").unwrap();
}

/// Parse a package file path into an EntryNameInfo object. Returns None if couldn't be parsed.
pub fn parse_package_file_path<P: AsRef<Path>>(path: P) -> Option<EntryNameInfo> {
    let path = path.as_ref();
    let name = path.file_name()?.to_string_lossy().to_string();
    if let Some(mut m) = parse_package_file_name(name) {
        m.file_path = path.to_string_lossy().to_string();
        return Some(m);
    }
    None
}

fn parse_package_file_name<T: AsRef<str>>(name: T) -> Option<EntryNameInfo> {
    let name = name.as_ref();
    let full = ENTRY_SUFFIX_FULL.is_match(name);
    let delta = ENTRY_SUFFIX_DELTA.is_match(name);
    if !full && !delta {
        return None;
    }

    let mut entry = EntryNameInfo {
        is_delta: delta,
        ..Default::default()
    };

    let name_and_ver = if full {
        ENTRY_SUFFIX_FULL.replace(name, "")
    } else {
        ENTRY_SUFFIX_DELTA.replace(name, "")
    };
    let ver_idx = ENTRY_VERSION_START.find(&name_and_ver)?;

    let ver_start = ver_idx.start();
    entry.name = name_and_ver[0..ver_start].to_string();
    let ver_start = ver_start + 1;
    let version = name_and_ver[ver_start..].to_string();

    let sv = Version::parse(&version);
    if sv.is_err() {
        return None;
    }

    entry.version = sv.unwrap();
    Some(entry)
}

#[test]
fn test_parse_package_file_name() {
    // test no rid
    let entry = parse_package_file_name("Velopack-1.0.0-full.nupkg").unwrap();
    assert_eq!(entry.name, "Velopack");
    assert_eq!(entry.version, Version::parse("1.0.0").unwrap());
    assert_eq!(entry.is_delta, false);

    let entry = parse_package_file_name("Velopack-1.0.0-delta.nupkg").unwrap();
    assert_eq!(entry.name, "Velopack");
    assert_eq!(entry.version, Version::parse("1.0.0").unwrap());
    assert_eq!(entry.is_delta, true);

    let entry = parse_package_file_name("My.Cool-App-1.1.0-full.nupkg").unwrap();
    assert_eq!(entry.name, "My.Cool-App");
    assert_eq!(entry.version, Version::parse("1.1.0").unwrap());
    assert_eq!(entry.is_delta, false);

    // test invalid names
    assert!(parse_package_file_name("MyCoolApp-1.2.3-beta1-win7-x64-full.nupkg.zip").is_none());
    assert!(parse_package_file_name("MyCoolApp-1.2.3-beta1-win7-x64-full.zip").is_none());
    assert!(parse_package_file_name("MyCoolApp-1.2.3.nupkg").is_none());
    assert!(parse_package_file_name("MyCoolApp-1.2-full.nupkg").is_none());
}

#[test]
fn test_read_manifest_with_cdata_release_notes() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
<metadata>
<id>TestApp</id>
<title>Test App</title>
<description>Test App</description>
<authors>test</authors>
<version>1.0.0</version>
<channel></channel>
<mainExe>test.exe</mainExe>
<os>win</os>
<rid>win-x64</rid>
<machineArchitecture>x64</machineArchitecture>
<releaseNotes><![CDATA[
Feature A&B: support for <configuration> files
Fixed: paths with '&' and '<' characters
Unicode: café 🎉
]]></releaseNotes>
</metadata>
</package>"#;

    let manifest = read_manifest_from_string(xml).unwrap();
    assert_eq!(manifest.id, "TestApp");
    assert_eq!(manifest.version, Version::parse("1.0.0").unwrap());
    assert_eq!(manifest.machine_architecture, "x64");
    assert!(manifest.release_notes.contains("Feature A&B"));
    assert!(manifest.release_notes.contains("<configuration>"));
    assert!(manifest.release_notes.contains("café 🎉"));
}

#[test]
fn test_read_manifest_plain_and_cdata_mixed() {
    // Verify that plain text elements still work alongside CDATA elements
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
<metadata>
<id>MixedApp</id>
<title>Mixed App</title>
<description>Mixed App</description>
<authors>author</authors>
<version>2.0.0</version>
<channel>stable</channel>
<mainExe>app.exe</mainExe>
<os>win</os>
<rid>win-x64</rid>
<osMinVersion>10.0.19043</osMinVersion>
<machineArchitecture>x64</machineArchitecture>
<releaseNotes><![CDATA[
Notes with special chars: & < > " '
]]></releaseNotes>
</metadata>
</package>"#;

    let manifest = read_manifest_from_string(xml).unwrap();
    assert_eq!(manifest.id, "MixedApp");
    assert_eq!(manifest.version, Version::parse("2.0.0").unwrap());
    assert_eq!(manifest.os_min_version, "10.0.19043");
    assert_eq!(manifest.machine_architecture, "x64");
    assert_eq!(manifest.channel, "stable");
    assert!(manifest.release_notes.contains("& < > \" '"));
}

#[test]
fn test_zip9_bundle_roundtrip_and_extraction() {
    use zip::write::SimpleFileOptions;
    use zip::CompressionMethod;

    let tmp_dir = tempfile::TempDir::new().unwrap();
    let pkg_path = tmp_dir.path().join("RustyFilesCE-1.2.2-full.nupkg");
    let nuspec = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
<metadata>
<id>RustyFilesCE</id>
<title>RustyFiles Community Enhanced</title>
<description>Hardened build</description>
<authors>Community</authors>
<version>1.2.2</version>
<mainExe>rustyfiles.exe</mainExe>
<os>win</os>
<machineArchitecture>x64</machineArchitecture>
</metadata>
</package>"#;

    let mut raw_bytes = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(Cursor::new(&mut raw_bytes));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zw.start_file("RustyFilesCE.nuspec", opts).unwrap();
        zw.write_all(nuspec.as_bytes()).unwrap();
        zw.start_file("splashimage.png", opts).unwrap();
        zw.write_all(b"PNGDATA_TEST").unwrap();
        zw.start_file("RustyFilesCE_ExecutionStub.exe", opts).unwrap();
        zw.write_all(b"STUB_BYTES").unwrap();
        zw.start_file("lib/net45/rustyfiles.exe", opts).unwrap();
        zw.write_all(b"MAIN_EXE_PAYLOAD_12345").unwrap();
        zw.start_file("lib/net45/locales/ar.json", opts).unwrap();
        zw.write_all("{\"Ara\":\"بحث\"}".as_bytes()).unwrap();
        zw.finish().unwrap();
    }
    fs::write(&pkg_path, &raw_bytes).unwrap();

    // Test memory bundle loader
    let mut mem_bundle = load_bundle_from_memory(&raw_bytes).unwrap();
    let m1 = mem_bundle.read_manifest().unwrap();
    assert_eq!(m1.id, "RustyFilesCE");
    assert_eq!(m1.version, Version::parse("1.2.2").unwrap());
    assert_eq!(mem_bundle.get_splash_bytes().as_deref(), Some(&b"PNGDATA_TEST"[..]));
    let (comp, uncomp) = mem_bundle.calculate_size();
    assert!(comp > 0 && uncomp > 0);

    // Test file bundle loader + full extraction
    let mut file_bundle = load_bundle_from_file(&pkg_path).unwrap();
    let m2 = file_bundle.read_manifest().unwrap();
    assert_eq!(m2.main_exe, "rustyfiles.exe");

    let current_dir = tmp_dir.path().join("current");
    fs::create_dir_all(&current_dir).unwrap();
    file_bundle.extract_lib_contents_to_path(&current_dir, |_| {}).unwrap();
    assert_eq!(fs::read(current_dir.join("rustyfiles.exe")).unwrap(), b"MAIN_EXE_PAYLOAD_12345");
    assert_eq!(fs::read_to_string(current_dir.join("locales").join("ar.json")).unwrap(), "{\"Ara\":\"بحث\"}");

    let stub_dir = tmp_dir.path().join("stubs");
    fs::create_dir_all(&stub_dir).unwrap();
    file_bundle.extract_stubs_to_dir(&stub_dir).unwrap();
    assert_eq!(fs::read(stub_dir.join("RustyFilesCE.exe")).unwrap(), b"STUB_BYTES");
}

#[test]
fn test_bundle_rejects_zip_slip_traversal_and_escaping_symlinks() {
    use zip::write::SimpleFileOptions;

    let nuspec = r#"<?xml version="1.0" encoding="utf-8"?>
<package><metadata><id>App</id><version>1.0.0</version><mainExe>a.exe</mainExe></metadata></package>"#;

    for (malicious_entry, expected_reason) in [
        ("lib/net45/../../escaped.dll", "Path traversal"),
        ("lib/net45/sub/../../../escaped.dll", "Path traversal"),
        ("lib/net45/C:/Windows/evil.dll", "Unsafe bundle entry"),
        ("lib/net45/file.txt:ads_stream", "Unsafe bundle entry"),
    ] {
        let mut buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut buf));
            zw.start_file("App.nuspec", SimpleFileOptions::default()).unwrap();
            zw.write_all(nuspec.as_bytes()).unwrap();
            zw.start_file(malicious_entry, SimpleFileOptions::default()).unwrap();
            zw.write_all(b"EVIL").unwrap();
            zw.finish().unwrap();
        }
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let outside_sentinel = tmp_dir.path().join("escaped.dll");
        fs::write(&outside_sentinel, b"OUTSIDE_SENTINEL_INTACT").unwrap();
        let current_dir = tmp_dir.path().join("nested").join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let bundle = load_bundle_from_memory(&buf).unwrap();
        let err = bundle
            .extract_lib_contents_to_path(&current_dir, |_| {})
            .expect_err(&format!("Expected rejection for malicious entry: {malicious_entry}"));
        match &err {
            Error::InvalidPackage(msg) => assert!(
                msg.contains(expected_reason),
                "expected reason '{expected_reason}' for '{malicious_entry}', got '{msg}'"
            ),
            other => panic!("expected Error::InvalidPackage for '{malicious_entry}', got {other:?}"),
        }
        assert_eq!(fs::read(&outside_sentinel).unwrap(), b"OUTSIDE_SENTINEL_INTACT", "outside sentinel must stay intact");
        assert!(fs::read_dir(&current_dir).unwrap().next().is_none(), "target must stay empty after rollback");
    }

    // Also verify escaping .__symlink target is rejected with exact reason and clean rollback
    let mut sym_buf = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(Cursor::new(&mut sym_buf));
        zw.start_file("App.nuspec", SimpleFileOptions::default()).unwrap();
        zw.write_all(nuspec.as_bytes()).unwrap();
        zw.start_file("lib/net45/first_ok.txt", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"BEFORE_SYMLINK").unwrap();
        zw.start_file("lib/net45/link.__symlink", SimpleFileOptions::default()).unwrap();
        zw.write_all(b"../../outside.txt").unwrap();
        zw.finish().unwrap();
    }
    let tmp_dir = tempfile::TempDir::new().unwrap();
    let outside_txt = tmp_dir.path().join("outside.txt");
    fs::write(&outside_txt, b"SENTINEL_OUTSIDE_TXT").unwrap();
    let current_dir = tmp_dir.path().join("nested").join("current");
    fs::create_dir_all(&current_dir).unwrap();
    let bundle = load_bundle_from_memory(&sym_buf).unwrap();
    let sym_err = bundle.extract_lib_contents_to_path(&current_dir, |_| {}).expect_err("escaping symlink must fail");
    match &sym_err {
        Error::InvalidPackage(msg) => assert!(msg.contains("escapes bundle root"), "unexpected symlink error: {msg}"),
        other => panic!("expected Error::InvalidPackage, got {other:?}"),
    }
    assert_eq!(fs::read(&outside_txt).unwrap(), b"SENTINEL_OUTSIDE_TXT");
    assert!(!current_dir.join("first_ok.txt").exists(), "staging rollback must leave zero partial files in current/");
}

#[cfg(target_os = "windows")]
#[test]
fn test_bundle_staging_protects_against_junctions_collisions_overwrites_and_write_failures() {
    use zip::write::SimpleFileOptions;
    use zip::CompressionMethod;

    let nuspec = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
<metadata>
<id>RustyFilesCE</id>
<version>1.2.3</version>
<mainExe>rustyfiles.exe</mainExe>
<os>win</os>
<machineArchitecture>x64</machineArchitecture>
</metadata>
</package>"#;

    let mut valid_pkg = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(Cursor::new(&mut valid_pkg));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zw.start_file("RustyFilesCE.nuspec", opts).unwrap();
        zw.write_all(nuspec.as_bytes()).unwrap();
        zw.start_file("RustyFilesCE_ExecutionStub.exe", opts).unwrap();
        zw.write_all(b"STUB_V123").unwrap();
        zw.start_file("lib/net45/rustyfiles.exe", opts).unwrap();
        zw.write_all(b"NEW_EXE_BYTES").unwrap();
        zw.start_file("lib/net45/locales/ar.json", opts).unwrap();
        zw.write_all(b"NEW_LOCALE_BYTES").unwrap();
        zw.finish().unwrap();
    }

    // 1. Pre-existing NTFS junction inside target (`current/locales -> outside_vault`) AND target itself as junction:
    //    must reject with exact reparse-point reason and keep outside sentinel completely untouched!
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let outside_vault = tmp.path().join("outside_vault");
        fs::create_dir_all(&outside_vault).unwrap();
        let outside_sentinel = outside_vault.join("ar.json");
        fs::write(&outside_sentinel, b"OUTSIDE_SENTINEL_DO_NOT_OVERWRITE").unwrap();

        let current_dir = tmp.path().join("app").join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let junc_locales = current_dir.join("locales");
        let mk = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junc_locales)
            .arg(&outside_vault)
            .output()
            .unwrap();
        assert!(mk.status.success(), "mklink /J locales failed");

        let bundle = load_bundle_from_memory(&valid_pkg).unwrap();
        let err = bundle.extract_lib_contents_to_path(&current_dir, |_| {}).expect_err("junction inside target must fail");
        match &err {
            Error::InvalidPackage(msg) => assert!(msg.contains("reparse point"), "expected reparse point error, got: {msg}"),
            other => panic!("expected InvalidPackage, got {other:?}"),
        }
        assert_eq!(fs::read(&outside_sentinel).unwrap(), b"OUTSIDE_SENTINEL_DO_NOT_OVERWRITE");
        assert!(!current_dir.join("rustyfiles.exe").exists(), "no partial files committed");
        let _ = std::process::Command::new("cmd").args(["/C", "rmdir"]).arg(&junc_locales).output();

        // Also reject when `current_junc` itself is an NTFS junction pointing to `outside_vault`
        let current_junc = tmp.path().join("app").join("current_junc");
        let mk2 = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&current_junc)
            .arg(&outside_vault)
            .output()
            .unwrap();
        assert!(mk2.status.success());
        let err2 = bundle.extract_lib_contents_to_path(&current_junc, |_| {}).expect_err("junction root must fail");
        assert!(matches!(&err2, Error::InvalidPackage(msg) if msg.contains("reparse point")), "{err2:?}");
        let err_stub = bundle.extract_stubs_to_dir(&current_junc).expect_err("stub into junction root must fail");
        assert!(matches!(&err_stub, Error::InvalidPackage(msg) if msg.contains("reparse point")), "{err_stub:?}");
        assert_eq!(fs::read(&outside_sentinel).unwrap(), b"OUTSIDE_SENTINEL_DO_NOT_OVERWRITE");
        let _ = std::process::Command::new("cmd").args(["/C", "rmdir"]).arg(&current_junc).output();
    }

    // 2. Duplicate archive output collision (case-insensitive on Windows) in lib/ AND in stubs
    {
        let mut dup_lib_buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut dup_lib_buf));
            let opts = SimpleFileOptions::default();
            zw.start_file("RustyFilesCE.nuspec", opts).unwrap();
            zw.write_all(nuspec.as_bytes()).unwrap();
            zw.start_file("lib/net45/Plugin.dll", opts).unwrap();
            zw.write_all(b"FIRST_DLL").unwrap();
            zw.start_file("lib/net8.0/plugin.dll", opts).unwrap();
            zw.write_all(b"SECOND_COLLIDING_DLL").unwrap();
            zw.finish().unwrap();
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let current_dir = tmp.path().join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let bundle = load_bundle_from_memory(&dup_lib_buf).unwrap();
        let err = bundle.extract_lib_contents_to_path(&current_dir, |_| {}).expect_err("duplicate output must fail");
        assert!(matches!(&err, Error::InvalidPackage(msg) if msg.contains("Duplicate output collision")), "{err:?}");
        assert!(fs::read_dir(&current_dir).unwrap().next().is_none(), "target stays empty on collision");

        let mut dup_stub_buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut dup_stub_buf));
            let opts = SimpleFileOptions::default();
            zw.start_file("a/RustyFilesCE_ExecutionStub.exe", opts).unwrap();
            zw.write_all(b"STUB_1").unwrap();
            zw.start_file("b/rustyfilesce_ExecutionStub.exe", opts).unwrap();
            zw.write_all(b"STUB_2").unwrap();
            zw.finish().unwrap();
        }
        let stub_dir = tmp.path().join("stubs");
        fs::create_dir_all(&stub_dir).unwrap();
        let stub_bundle = load_bundle_from_memory(&dup_stub_buf).unwrap();
        let stub_err = stub_bundle.extract_stubs_to_dir(&stub_dir).expect_err("duplicate stub must fail");
        assert!(matches!(&stub_err, Error::InvalidPackage(msg) if msg.contains("Duplicate stub output collision")), "{stub_err:?}");
        assert!(fs::read_dir(&stub_dir).unwrap().next().is_none());
    }

    // 3. Unapproved overwrite of pre-existing file in target directory is refused without truncation
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let current_dir = tmp.path().join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let pre_existing = current_dir.join("rustyfiles.exe");
        fs::write(&pre_existing, b"PRE_EXISTING_PROTECTED_BINARY_DO_NOT_TRUNCATE").unwrap();

        let bundle = load_bundle_from_memory(&valid_pkg).unwrap();
        let err = bundle.extract_lib_contents_to_path(&current_dir, |_| {}).expect_err("unapproved overwrite must fail");
        assert!(matches!(&err, Error::InvalidPackage(msg) if msg.contains("overwrite")), "{err:?}");
        assert_eq!(fs::read(&pre_existing).unwrap(), b"PRE_EXISTING_PROTECTED_BINARY_DO_NOT_TRUNCATE");
        assert!(!current_dir.join("locales").exists(), "staging rollback leaves no sibling dirs");
    }

    // 4. Mid-extraction write/CRC failure in both `extract_lib_contents_to_path` and `extract_stubs_to_dir`:
    //    errors MUST propagate (never swallowed as non-fatal) and leave zero partial outputs!
    {
        let mut corrupt_pkg = Vec::new();
        let corrupt_marker = b"CORRUPT_PAYLOAD_TO_TAMPER_CRC32_1234567890";
        let stub_marker = b"STUB_PAYLOAD_TO_TAMPER_CRC32_ABCDEFGHIJ";
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut corrupt_pkg));
            // Stored (uncompressed) so flipping 1 payload byte deterministically triggers a Zip CRC mismatch during read!
            let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            zw.start_file("RustyFilesCE.nuspec", stored).unwrap();
            zw.write_all(nuspec.as_bytes()).unwrap();
            zw.start_file("lib/net45/first_good.txt", stored).unwrap();
            zw.write_all(b"FIRST_GOOD_FILE").unwrap();
            zw.start_file("lib/net45/second_bad.bin", stored).unwrap();
            zw.write_all(corrupt_marker).unwrap();
            zw.start_file("RustyFilesCE_ExecutionStub.exe", stored).unwrap();
            zw.write_all(stub_marker).unwrap();
            zw.finish().unwrap();
        }
        // Flip one byte in `second_bad.bin` AND one byte in `RustyFilesCE_ExecutionStub.exe`
        let pos_lib = corrupt_pkg.windows(corrupt_marker.len()).position(|w| w == corrupt_marker).unwrap();
        corrupt_pkg[pos_lib] ^= 0xFF;
        let pos_stub = corrupt_pkg.windows(stub_marker.len()).position(|w| w == stub_marker).unwrap();
        corrupt_pkg[pos_stub] ^= 0xFF;

        let tmp = tempfile::TempDir::new().unwrap();
        let current_dir = tmp.path().join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let bundle = load_bundle_from_memory(&corrupt_pkg).unwrap();
        let lib_err = bundle.extract_lib_contents_to_path(&current_dir, |_| {}).expect_err("corrupt member must fail extraction");
        assert!(matches!(lib_err, Error::Io(_) | Error::Zip(_)), "expected Io/Zip CRC failure, got {lib_err:?}");
        assert!(fs::read_dir(&current_dir).unwrap().next().is_none(), "target must contain zero partial files after failed write");

        let stub_dir = tmp.path().join("stubs");
        fs::create_dir_all(&stub_dir).unwrap();
        let stub_err = bundle.extract_stubs_to_dir(&stub_dir).expect_err("corrupt stub failure must propagate, not warn-and-succeed");
        assert!(matches!(stub_err, Error::Io(_) | Error::Zip(_)), "expected Io/Zip CRC failure on stub, got {stub_err:?}");
        assert!(fs::read_dir(&stub_dir).unwrap().next().is_none(), "stub target must contain zero partial files");
    }
}

#[cfg(target_os = "windows")]
#[test]
fn test_b02_06_extraction_races_atomic_publish_and_identity_rollback() {
    use std::os::windows::fs::OpenOptionsExt;
    use zip::write::SimpleFileOptions;
    use zip::CompressionMethod;

    static HOOK_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = HOOK_SERIAL.lock().unwrap();

    struct ClearHooks;
    impl Drop for ClearHooks {
        fn drop(&mut self) {
            *BEFORE_COMMIT_HOOK.lock().unwrap() = None;
            *BEFORE_PUBLISH_ITEM_HOOK.lock().unwrap() = None;
            *BEFORE_ROLLBACK_HOOK.lock().unwrap() = None;
        }
    }
    let _clear = ClearHooks;

    let nuspec = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://schemas.microsoft.com/packaging/2010/07/nuspec.xsd">
<metadata>
<id>RustyFilesCE</id>
<version>1.2.3</version>
<mainExe>rustyfiles.exe</mainExe>
<os>win</os>
<machineArchitecture>x64</machineArchitecture>
</metadata>
</package>"#;

    let mut pkg = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(Cursor::new(&mut pkg));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zw.start_file("RustyFilesCE.nuspec", opts).unwrap();
        zw.write_all(nuspec.as_bytes()).unwrap();
        zw.start_file("lib/net45/rustyfiles.exe", opts).unwrap();
        zw.write_all(b"STAGED_EXE_V123").unwrap();
        zw.start_file("lib/net45/locales/ar.json", opts).unwrap();
        zw.write_all(b"STAGED_AR_LOCALE").unwrap();
        zw.finish().unwrap();
    }

    // 0. Staging directory protection: verify `SE_DACL_PROTECTED` non-inheriting owner-only DACL
    //    blocks inherited permissive parent ACEs (`icacls` shows no `(I)` inherited entries!).
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("current");
        let guard = StagingGuard::new_beside(&target).unwrap();
        let ic = std::process::Command::new("icacls").arg(&guard.path).output().unwrap();
        let acl_text = String::from_utf8_lossy(&ic.stdout);
        assert!(
            !acl_text.contains("(I)"),
            "staging directory must block inherited parent ACEs via SE_DACL_PROTECTED, got:\n{acl_text}"
        );
    }

    // 1. Late destination file creation right before publish + preserved outside sentinel:
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let outside_sentinel = tmp.path().join("outside_sentinel.txt");
        fs::write(&outside_sentinel, b"OUTSIDE_SENTINEL_UNTOUCHED").unwrap();
        let current_dir = tmp.path().join("app").join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let pre_keep = current_dir.join("existing_config.toml");
        fs::write(&pre_keep, b"KEEP_EXISTING_CONFIG").unwrap();

        *BEFORE_PUBLISH_ITEM_HOOK.lock().unwrap() = Some(Box::new(|_src, dst| {
            if dst.ends_with("ar.json") {
                let parent_locales = dst.parent().unwrap();
                assert!(
                    fs::remove_dir(parent_locales).is_err(),
                    "pinned parent handle must block concurrent directory removal/junction swap"
                );
                fs::write(dst, b"LATE_DESTINATION_OCCUPANT_DO_NOT_CLOBBER").unwrap();
            }
        }));

        let bundle = load_bundle_from_memory(&pkg).unwrap();
        let err = bundle
            .extract_lib_contents_to_path(&current_dir, |_| {})
            .expect_err("late destination creation must abort commit without overwriting");
        assert!(
            matches!(&err, Error::InvalidPackage(msg) if msg.contains("non-replacing publish")),
            "unexpected error: {err:?}"
        );
        *BEFORE_PUBLISH_ITEM_HOOK.lock().unwrap() = None;

        assert_eq!(
            fs::read(current_dir.join("locales").join("ar.json")).unwrap(),
            b"LATE_DESTINATION_OCCUPANT_DO_NOT_CLOBBER",
            "late destination occupant must NOT be overwritten"
        );
        assert_eq!(fs::read(&pre_keep).unwrap(), b"KEEP_EXISTING_CONFIG");
        assert!(!current_dir.join("rustyfiles.exe").exists(), "published item 1 cleanly rolled back");
        assert!(!current_dir.join("sq.version").exists(), "published sq.version cleanly rolled back");
        assert_eq!(fs::read(&outside_sentinel).unwrap(), b"OUTSIDE_SENTINEL_UNTOUCHED");
    }

    // 2. Target/parent directory swap to junction right before `commit_into` + preserved outside sentinel:
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let outside_vault = tmp.path().join("outside_vault");
        fs::create_dir_all(&outside_vault).unwrap();
        let outside_sentinel = outside_vault.join("rustyfiles.exe");
        fs::write(&outside_sentinel, b"OUTSIDE_VAULT_EXE_SENTINEL").unwrap();

        let current_dir = tmp.path().join("app").join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let vault_for_hook = outside_vault.clone();
        *BEFORE_COMMIT_HOOK.lock().unwrap() = Some(Box::new(move |tdir| {
            fs::remove_dir(tdir).unwrap();
            let mk = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(tdir)
                .arg(&vault_for_hook)
                .output()
                .unwrap();
            assert!(mk.status.success());
        }));

        let bundle = load_bundle_from_memory(&pkg).unwrap();
        let err = bundle
            .extract_lib_contents_to_path(&current_dir, |_| {})
            .expect_err("swapped target directory before commit must be rejected");
        *BEFORE_COMMIT_HOOK.lock().unwrap() = None;
        assert!(matches!(&err, Error::InvalidPackage(_)), "{err:?}");
        assert_eq!(fs::read(&outside_sentinel).unwrap(), b"OUTSIDE_VAULT_EXE_SENTINEL");
        assert!(!outside_vault.join("sq.version").exists(), "nothing committed into redirected vault");
        let _ = std::process::Command::new("cmd").args(["/C", "rmdir"]).arg(&current_dir).output();
    }

    // 3. Replacement of a published file BEFORE rollback -> foreign replacement MUST NOT be deleted,
    //    and partial recovery summary MUST be surfaced!
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let current_dir = tmp.path().join("app").join("current");
        fs::create_dir_all(&current_dir).unwrap();

        *BEFORE_PUBLISH_ITEM_HOOK.lock().unwrap() = Some(Box::new(|_src, dst| {
            if dst.ends_with("ar.json") {
                fs::write(dst, b"TRIGGER_ROLLBACK_OCCUPANT").unwrap();
            }
        }));
        let held_moved = tmp.path().join("moved_aside_published.exe");
        let held_moved_hook = held_moved.clone();
        *BEFORE_ROLLBACK_HOOK.lock().unwrap() = Some(Box::new(move |tdir| {
            let published_exe = tdir.join("rustyfiles.exe");
            fs::rename(&published_exe, &held_moved_hook).unwrap();
            fs::write(&published_exe, b"FOREIGN_REPLACEMENT_MUST_SURVIVE_ROLLBACK").unwrap();
        }));

        let bundle = load_bundle_from_memory(&pkg).unwrap();
        let err = bundle
            .extract_lib_contents_to_path(&current_dir, |_| {})
            .expect_err("rollback after replacement must surface partial recovery error");
        *BEFORE_PUBLISH_ITEM_HOOK.lock().unwrap() = None;
        *BEFORE_ROLLBACK_HOOK.lock().unwrap() = None;

        match &err {
            Error::InvalidPackage(msg) => {
                assert!(
                    msg.contains("partial recovery summary") && msg.contains("identity changed before rollback"),
                    "expected partial recovery summary with identity mismatch, got: {msg}"
                );
            }
            other => panic!("expected InvalidPackage partial recovery error, got {other:?}"),
        }
        assert_eq!(
            fs::read(current_dir.join("rustyfiles.exe")).unwrap(),
            b"FOREIGN_REPLACEMENT_MUST_SURVIVE_ROLLBACK",
            "identity-checked rollback must NOT delete foreign replacement"
        );
        assert!(!current_dir.join("sq.version").exists(), "unchanged sq.version still rolled back");
    }

    // 4. Failed rollback (published file locked without `FILE_SHARE_DELETE`) -> rollback error MUST
    //    be surfaced with partial recovery details instead of silently ignored!
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let current_dir = tmp.path().join("app").join("current");
        fs::create_dir_all(&current_dir).unwrap();

        *BEFORE_PUBLISH_ITEM_HOOK.lock().unwrap() = Some(Box::new(|_src, dst| {
            if dst.ends_with("ar.json") {
                fs::write(dst, b"TRIGGER_ROLLBACK_2").unwrap();
            }
        }));
        let held_lock: std::sync::Arc<std::sync::Mutex<Option<File>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let held_lock_hook = held_lock.clone();
        *BEFORE_ROLLBACK_HOOK.lock().unwrap() = Some(Box::new(move |tdir| {
            let published_exe = tdir.join("rustyfiles.exe");
            let f = fs::OpenOptions::new()
                .read(true)
                .share_mode(0x0001)
                .open(&published_exe)
                .unwrap();
            *held_lock_hook.lock().unwrap() = Some(f);
        }));

        let bundle = load_bundle_from_memory(&pkg).unwrap();
        let err = bundle
            .extract_lib_contents_to_path(&current_dir, |_| {})
            .expect_err("failed rollback must surface partial recovery summary");
        *BEFORE_PUBLISH_ITEM_HOOK.lock().unwrap() = None;
        *BEFORE_ROLLBACK_HOOK.lock().unwrap() = None;
        *held_lock.lock().unwrap() = None;

        match &err {
            Error::InvalidPackage(msg) => {
                assert!(
                    msg.contains("partial recovery summary")
                        && (msg.contains("failed to roll back") || msg.contains("for rollback")),
                    "expected surfaced rollback failure, got: {msg}"
                );
            }
            other => panic!("expected InvalidPackage partial recovery error, got {other:?}"),
        }
    }
}
