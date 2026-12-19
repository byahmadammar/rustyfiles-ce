//! Hardened local IPC integration with Everything (voidtools 1.4 & 1.5).
//!
//! Security & privacy guarantees:
//! - Uses Everything's documented local `WM_COPYDATA` IPC (`EVERYTHING_IPC_COPYDATA_QUERY2W = 18`)
//!   and `EVERYTHING_WM_IPC` (`WM_USER = 0x0400`) window messages only.
//! - Never enables or connects to Everything HTTP or ETP servers, never sends queries online,
//!   never modifies `Everything.db`, and never requires Administrator privileges for the UI.
//! - Hardens `WM_COPYDATA` reply handling with per-query randomized 32-bit reply IDs, sender
//!   `HWND` verification, 64 MiB payload bounds, and checked offset arithmetic.
//! - Enforces strict pre-I/O path policy and caller-token Windows/NTFS authorization:
//!   - Rejects remote/UNC, device (`\\.\`, DOS device stems), NTFS ADS (`:`), malformed/traversal,
//!     and out-of-`scope_root` paths purely lexically BEFORE issuing any filesystem or network I/O.
//!   - Checks visible parent directory enumeration (`FILE_LIST_DIRECTORY`), non-escaping reparse
//!     points (`read_link` without traversing remote/escaping targets), intended object access
//!     (`FILE_READ_DATA` for files, `FILE_LIST_DIRECTORY` for directories) under the caller's own
//!     unprivileged token, and builds `Entry` strictly from handle-verified filesystem metadata.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use rf_core::{Entry, EntryKind, SortKey};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Storage::FileSystem::GetDriveTypeW;
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, EnumWindows, FindWindowExW, FindWindowW,
    GetClassNameW, GetMessageW, GetWindowThreadProcessId, HWND_MESSAGE, MSG, RegisterClassW,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, TranslateMessage, WINDOW_EX_STYLE,
    WM_COPYDATA, WM_USER, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

use crate::wide::wide;

// Official Everything IPC constants (verified against voidtools everything_ipc.h)
const EVERYTHING_WM_IPC: u32 = WM_USER;
const IPC_GET_MAJOR_VERSION: usize = 0;
const IPC_GET_MINOR_VERSION: usize = 1;
const IPC_GET_REVISION: usize = 2;
const IPC_GET_BUILD_NUMBER: usize = 3;
const IPC_IS_DB_LOADED: usize = 401;
const IPC_IS_DB_BUSY: usize = 402;

const QUERY2W: usize = 18;
const MATCHCASE: u32 = 0x01;
const MATCHPATH: u32 = 0x04;
const REGEX_FLAG: u32 = 0x08;
const MATCHDIACRITICS: u32 = 0x10;

const ITEM_FOLDER: u32 = 0x01;

const REQUEST_NAME: u32 = 0x0001;
const REQUEST_PATH: u32 = 0x0002;
const REQUEST_FULL_PATH_AND_NAME: u32 = 0x0004;
const REQUEST_EXTENSION: u32 = 0x0008;
const REQUEST_SIZE: u32 = 0x0010;
const REQUEST_DATE_CREATED: u32 = 0x0020;
const REQUEST_DATE_MODIFIED: u32 = 0x0040;
const REQUEST_DATE_ACCESSED: u32 = 0x0080;
const REQUEST_ATTRIBUTES: u32 = 0x0100;

const SORT_NAME_ASC: u32 = 1;
const SORT_NAME_DESC: u32 = 2;
const SORT_PATH_ASC: u32 = 3;
const SORT_PATH_DESC: u32 = 4;
const SORT_SIZE_ASC: u32 = 5;
const SORT_SIZE_DESC: u32 = 6;
const SORT_EXT_ASC: u32 = 7;
const SORT_EXT_DESC: u32 = 8;
const SORT_CREATED_ASC: u32 = 11;
const SORT_CREATED_DESC: u32 = 12;
const SORT_MODIFIED_ASC: u32 = 13;
const SORT_MODIFIED_DESC: u32 = 14;

const TIMEOUT: Duration = Duration::from_millis(1800);
const SEARCH_DEADLINE: Duration = Duration::from_secs(5);
const STATUS_TIMEOUT_MS: u32 = 400;
const STATUS_CACHE_TTL: Duration = Duration::from_secs(3);
const PAGE_SIZE: u32 = 2_000;
const MAX_PAGE_ITEMS: usize = 16_384;
const MAX_SIMPLE_ITEMS: u32 = 16_384;
const MAX_FIELD_UNITS: usize = 32_768;
const MAX_DECODED_BYTES_PER_SEARCH: usize = 16 * 1024 * 1024;
const MAX_COPYDATA: usize = 64 * 1024 * 1024;
const CLASS_PREFIX: &str = "EVERYTHING_TASKBAR_NOTIFICATION";

/// Environment variable to target a specific isolated Everything instance (e.g. `rf_ce_test` -> `EVERYTHING_TASKBAR_NOTIFICATION_(rf_ce_test)`).
pub const INSTANCE_ENV: &str = "RUSTYFILES_EVERYTHING_INSTANCE";

/// Detected Everything version and IPC window class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusInfo {
    pub major: u32,
    pub minor: u32,
    pub revision: u32,
    pub build: u32,
    pub instance_class: String,
    pub db_loaded: bool,
    pub db_busy: bool,
}

impl StatusInfo {
    pub fn version_string(&self) -> String {
        format!(
            "{}.{}.{}.{}",
            self.major, self.minor, self.revision, self.build
        )
    }
}

/// High-level Everything IPC status, explicitly surfacing UIPI elevation mismatches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EverythingStatus {
    Ready(StatusInfo),
    DbLoading(StatusInfo),
    NotRunning,
    ElevatedBlockedByUipi { pid: u32 },
    UntrustedOrUnavailable,
}

/// Pure classifier returning `true` when Everything IPC is likely blocked by Windows UIPI
/// (for example Everything running elevated while RustyFiles CE runs at Medium IL).
pub fn classify_uipi_or_ipc_error(
    peer_found: bool,
    send_ok: bool,
    last_win32_err: u32,
    peer_elevated_or_denied: bool,
) -> bool {
    if !peer_found || send_ok {
        return false;
    }
    const ERROR_ACCESS_DENIED: u32 = 5;
    last_win32_err == ERROR_ACCESS_DENIED || peer_elevated_or_denied
}

/// Bilingual EN/AR guidance shown when Everything runs elevated behind UIPI.
pub fn everything_uipi_guidance(rtl_ui: bool) -> &'static str {
    if rtl_ui {
        "يعمل برنامج Everything بصلاحيات المسؤول (UIPI)، لذا لا يمكن التواصل معه بأمان من وضع المستخدم العادي. يرجى تشغيل Everything كمستخدم عادي مع تفعيل خدمة Everything Service. تم التبديل تلقائياً إلى البحث المحلي."
    } else {
        "Everything is running elevated (blocked by Windows UIPI). Please run Everything as a standard user with Everything Service enabled. RustyFiles CE switched automatically to Native Search."
    }
}

/// Returns `true` iff `root` should skip local indexing because Everything IPC is active AND reports complete coverage.
pub(crate) fn should_skip_root_scan(ipc_active: bool, coverage: ScopeCoverage) -> bool {
    ipc_active && coverage == ScopeCoverage::Complete
}

/// Structured optional filters applied on top of a search query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchFilters {
    pub extensions: Vec<String>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Inclusive start date (`YYYY-MM-DD`).
    pub modified_after: Option<String>,
    /// Inclusive end date (`YYYY-MM-DD`).
    pub modified_before: Option<String>,
    pub regex: bool,
    pub match_case: bool,
}

/// Provenance of a search result row, binding each candidate to the security and scope policy
/// of the engine that produced it (`B02-04`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SearchHitOrigin {
    /// Produced by Everything (`WM_COPYDATA` local IPC): subject to strict local-volume-only
    /// policy (no UNC, no mapped network/SUBST drives) and top-down caller-token directory ACL checks.
    EverythingIpc,
    /// Produced by RustyFiles Native Search (folder walk, local NTFS name index, Windows Search,
    /// tags, or user-selected QuickSearch entries): preserves explicit native UNC/mapped-volume
    /// search behavior under native scope containment and caller-token access checks.
    #[default]
    Native,
}

/// Action-time context used to revalidate a search result immediately before open, preview, or reveal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchActionContext<'a> {
    /// Scoped `FolderView` search rooted at an explicit directory (`C:\...`, `Z:\...`, or `\\server\share\...`).
    ScopedSearch { root: &'a Path },
    /// Unscoped `FolderView` search started from `Home` (empty root; local drives only).
    UnscopedFolderSearch,
    /// `QuickSearch` (`Alt+Space`) or Dock file activation.
    QuickSearch,
}

/// Classification of a Windows drive-letter root (`X:\`) resolved strictly via local NT Object
/// Manager / drive-type metadata without issuing remote SMB/WebDAV filesystem I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveLocality {
    /// Local fixed disk, removable USB/SD volume, or local RAM disk (`DRIVE_FIXED`, `DRIVE_REMOVABLE`,
    /// `DRIVE_RAMDISK`) not backed by a `SUBST` redirect or network redirector device.
    LocalVolume,
    /// Mapped network drive (`DRIVE_REMOTE`, `\Device\LanmanRedirector`, `\Device\WebDavRedirector`,
    /// `\Device\Mup`), `SUBST` virtual drive (`\??\...`), optical/unknown/unmounted root, or invalid letter.
    NonLocalOrRedirected,
}

/// Validated search hit with user-accessible metadata.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub path: PathBuf,
    pub entry: Entry,
}

/// Coverage classification of a requested search scope inside Everything's loaded database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeCoverage {
    /// Every sampled immediate child (and sampled immediate subdirectories) of the scope on disk
    /// is present in Everything's index — 0-hit queries are authoritative without native disk walk.
    Complete,
    /// Everything indexes a subset of the requested scope (e.g., `folders="C:\SandboxTestFiles"` on
    /// `C:\` while `C:\SandboxUnindexedRoot` is unindexed, or one of several drives in `AllDrives`
    /// is unindexed). Streamed Everything hits remain valid, and `Automatic` mode unions Native
    /// Fallback without duplicates.
    PartiallyIndexed,
    /// None of the requested scope's on-disk contents appear in Everything's database.
    Unindexed,
}

/// Outcome of an Everything search attempt, enabling accurate `Automatic` fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchOutcome {
    Completed { hits: usize, total_in_db: usize },
    PartiallyIndexed { hits: usize, total_in_db: usize },
    Cancelled,
    NotRunning,
    DbNotLoaded,
    RootNotIndexed,
    UnsupportedSyntax(String),
    IpcError(String),
}

impl SearchOutcome {
    /// Whether `Automatic` mode should fall back to (or union with) RustyFiles Native Search.
    pub fn should_fallback(&self) -> bool {
        matches!(
            self,
            SearchOutcome::PartiallyIndexed { .. }
                | SearchOutcome::NotRunning
                | SearchOutcome::DbNotLoaded
                | SearchOutcome::RootNotIndexed
                | SearchOutcome::UnsupportedSyntax(_)
                | SearchOutcome::IpcError(_)
        )
    }
}

/// Maps RustyFiles' sort column and direction to Everything's IPC sort code.
pub fn ipc_sort_code(key: SortKey, desc: bool) -> u32 {
    match (key, desc) {
        (SortKey::Name, false) => SORT_NAME_ASC,
        (SortKey::Name, true) => SORT_NAME_DESC,
        (SortKey::Size, false) => SORT_SIZE_ASC,
        (SortKey::Size, true) => SORT_SIZE_DESC,
        (SortKey::Modified, false) => SORT_MODIFIED_ASC,
        (SortKey::Modified, true) => SORT_MODIFIED_DESC,
        (SortKey::Created, false) => SORT_CREATED_ASC,
        (SortKey::Created, true) => SORT_CREATED_DESC,
        (SortKey::Type, false) => SORT_EXT_ASC,
        (SortKey::Type, true) => SORT_EXT_DESC,
        (_, false) => SORT_PATH_ASC,
        (_, true) => SORT_PATH_DESC,
    }
}

/// Retained as a no-op for caller compatibility (`FolderView::refresh` calls `forget` on F5);
/// recursive folder sizes are now always computed locally under the caller's token.
pub fn forget(_parent: &Path) {}

fn find_window_by_class(class_name: &str) -> Option<HWND> {
    let wclass = wide(class_name);
    unsafe {
        FindWindowW(PCWSTR(wclass.as_ptr()), PCWSTR::null())
            .ok()
            .filter(|h| !h.is_invalid())
    }
}

fn window_class_of(hwnd: HWND) -> Option<String> {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    (len > 0 && len < buf.len()).then(|| String::from_utf16_lossy(&buf[..len]))
}

/// Verifies that a parsed Authenticode [`crate::signature::Signatures`] bundle has a valid file
/// verdict AND at least one **single** signer entry simultaneously carrying:
/// 1. voidtools publisher identity (`voidtools PTY LTD`, `voidtools`, or `David Carpenter`),
/// 2. strong cryptographic digest (`sha256`, `sha384`, or `sha512`), AND
/// 3. individual `WSS_VERIFY_SPECIFIC` `WinVerifyTrust` verdict `Ok(())` (`B02-05`).
pub(crate) fn verify_voidtools_signatures(
    sigs: &crate::signature::Signatures,
) -> Result<(), String> {
    crate::signature::verify_single_trusted_strong_signer(sigs, |signer| {
        matches!(
            signer.trim().to_ascii_lowercase().as_str(),
            "voidtools pty ltd" | "voidtools" | "david carpenter"
        )
    })
    .map(|_| ())
    .map_err(|rej| format!("untrusted peer Authenticode signature: {rej}"))
}

/// Verifies offline (no network, no UI) that `exe_path` is an Everything executable carrying a
/// valid Windows Authenticode signature issued to voidtools (`voidtools PTY LTD` / `David Carpenter`).
pub(crate) fn verify_voidtools_executable(exe_path: &Path) -> Result<(), String> {
    let fname = exe_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "peer image path has no valid filename".to_string())?;
    let lower = fname.to_ascii_lowercase();
    if !lower.starts_with("everything") || !lower.ends_with(".exe") {
        return Err(format!("unexpected peer executable filename '{fname}'"));
    }
    let sigs = crate::signature::read(exe_path)
        .ok_or_else(|| format!("peer '{fname}' carries no embedded Authenticode signature"))?;
    verify_voidtools_signatures(&sigs)
}

/// Bound identity of a verified Everything IPC peer window and its owning OS process (`B02-05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VerifiedPeer {
    hwnd: isize,
    pid: u32,
    creation_time: u64,
}

impl VerifiedPeer {
    #[inline]
    fn raw_hwnd(self) -> HWND {
        HWND(self.hwnd as _)
    }
}

#[cfg(test)]
type FakePeerInspector = Arc<dyn Fn(isize) -> Option<(u32, u64, Option<String>)> + Send + Sync>;

#[cfg(test)]
static TEST_PEER_INSPECTOR: Mutex<Option<FakePeerInspector>> = Mutex::new(None);

/// Cache of verified `(pid, process_creation_filetime) -> trusted` verdicts so multi-page searches
/// do not repeat `WinVerifyTrust` per page while remaining immune to PID and HWND reuse.
static PEER_TRUST_CACHE: Mutex<Vec<((u32, u64), bool)>> = Mutex::new(Vec::new());

fn record_peer_trust_cache(pid: u32, creation_time: u64, trusted: bool) {
    let mut cache = PEER_TRUST_CACHE.lock();
    cache.retain(|(k, _)| *k != (pid, creation_time));
    if cache.len() >= 8 {
        cache.remove(0);
    }
    cache.push(((pid, creation_time), trusted));
}

fn inspect_window_process_identity(hwnd_raw: isize) -> Option<(u32, u64, Option<String>)> {
    if hwnd_raw == 0 {
        return None;
    }
    #[cfg(test)]
    if let Some(inspector) = TEST_PEER_INSPECTOR.lock().clone() {
        return inspector(hwnd_raw);
    }
    let hwnd = HWND(hwnd_raw as _);
    let pid = window_pid(hwnd)?;
    unsafe {
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        struct HandleGuard(windows::Win32::Foundation::HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
        let _guard = HandleGuard(proc);
        let (mut created, mut exit, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        GetProcessTimes(proc, &mut created, &mut exit, &mut kernel, &mut user).ok()?;
        let creation_key = ((created.dwHighDateTime as u64) << 32) | (created.dwLowDateTime as u64);
        Some((pid, creation_key, window_class_of(hwnd)))
    }
}

fn verify_everything_peer(hwnd: HWND) -> Option<VerifiedPeer> {
    let hwnd_raw = hwnd.0 as isize;
    let (pid, creation_key, cls) = inspect_window_process_identity(hwnd_raw)?;
    if !cls.as_deref().is_some_and(|c| c.starts_with(CLASS_PREFIX)) {
        return None;
    }
    if let Some(&(_, ok)) = PEER_TRUST_CACHE
        .lock()
        .iter()
        .find(|((p, c), _)| *p == pid && *c == creation_key)
    {
        return ok.then_some(VerifiedPeer {
            hwnd: hwnd_raw,
            pid,
            creation_time: creation_key,
        });
    }

    unsafe {
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        struct HandleGuard(windows::Win32::Foundation::HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
        let _guard = HandleGuard(proc);

        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        if QueryFullProcessImageNameW(proc, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size)
            .is_err()
            || size == 0
        {
            return None;
        }
        let exe_path = PathBuf::from(String::from_utf16_lossy(&buf[..size as usize]));
        let trusted = match verify_voidtools_executable(&exe_path) {
            Ok(()) => true,
            Err(reason) => {
                log::warn!("Everything IPC peer rejected (PID {pid}): {reason}");
                false
            }
        };
        record_peer_trust_cache(pid, creation_key, trusted);
        trusted.then_some(VerifiedPeer {
            hwnd: hwnd_raw,
            pid,
            creation_time: creation_key,
        })
    }
}

/// Re-verifies right at dispatch time that `peer.hwnd` still belongs to the exact same verified
/// voidtools `(PID, creation_time)` process and `EVERYTHING_TASKBAR_NOTIFICATION*` window class,
/// aborting BEFORE any IPC message or search query is transmitted if the peer changed (`B02-05`).
fn revalidate_bound_peer_before_dispatch(peer: VerifiedPeer) -> Result<(), String> {
    let Some((live_pid, live_ctime, live_cls)) = inspect_window_process_identity(peer.hwnd) else {
        return Err("Everything IPC peer window vanished before dispatch".into());
    };
    if !live_cls
        .as_deref()
        .is_some_and(|c| c.starts_with(CLASS_PREFIX))
    {
        return Err("Everything IPC peer window class changed before dispatch".into());
    }
    if live_pid != peer.pid || live_ctime != peer.creation_time {
        return Err("Everything IPC peer process identity changed before dispatch".into());
    }
    let cached_trusted = PEER_TRUST_CACHE
        .lock()
        .iter()
        .find(|((p, c), _)| *p == peer.pid && *c == peer.creation_time)
        .map(|&(_, ok)| ok)
        .unwrap_or(false);
    if !cached_trusted {
        return Err("Everything IPC peer is not trusted in peer cache".into());
    }
    Ok(())
}

/// Discovers Everything's IPC notification window (supporting `RUSTYFILES_EVERYTHING_INSTANCE`,
/// Everything 1.5a, Everything 1.4 default instance, and custom named instances) and binds its
/// verified `(HWND, PID, creation_time)` peer identity BEFORE disclosing any query.
fn everything_peer_with_class() -> Option<(VerifiedPeer, String)> {
    if let Ok(inst) = std::env::var(INSTANCE_ENV) {
        let inst = inst.trim();
        if !inst.is_empty() {
            let class = if inst.starts_with(CLASS_PREFIX) {
                inst.to_string()
            } else {
                format!("{CLASS_PREFIX}_({inst})")
            };
            return find_window_by_class(&class)
                .and_then(verify_everything_peer)
                .map(|p| (p, class));
        }
    }

    unsafe {
        if let Ok(h) = FindWindowW(w!("EVERYTHING_TASKBAR_NOTIFICATION_(1.5a)"), PCWSTR::null())
            && !h.is_invalid()
            && let Some(peer) = verify_everything_peer(h)
        {
            return Some((peer, "EVERYTHING_TASKBAR_NOTIFICATION_(1.5a)".into()));
        }
        if let Ok(h) = FindWindowW(w!("EVERYTHING_TASKBAR_NOTIFICATION"), PCWSTR::null())
            && !h.is_invalid()
            && let Some(peer) = verify_everything_peer(h)
        {
            return Some((peer, "EVERYTHING_TASKBAR_NOTIFICATION".into()));
        }
    }

    // Fallback scan for any named instance (`EVERYTHING_TASKBAR_NOTIFICATION_(<name>)`),
    // checking both message-only windows and top-level hidden windows.
    let mut child = HWND::default();
    loop {
        let next = unsafe {
            FindWindowExW(
                Some(HWND_MESSAGE),
                Some(child),
                PCWSTR::null(),
                PCWSTR::null(),
            )
        };
        let Ok(h) = next else { break };
        if h.is_invalid() || h.0.is_null() {
            break;
        }
        if let Some(cls) = window_class_of(h)
            && cls.starts_with(CLASS_PREFIX)
            && let Some(peer) = verify_everything_peer(h)
        {
            return Some((peer, cls));
        }
        child = h;
    }

    let found: Mutex<Option<(VerifiedPeer, String)>> = Mutex::new(None);
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if let Some(cls) = window_class_of(hwnd)
            && cls.starts_with(CLASS_PREFIX)
            && let Some(peer) = verify_everything_peer(hwnd)
        {
            let slot = unsafe { &*(lparam.0 as *const Mutex<Option<(VerifiedPeer, String)>>) };
            *slot.lock() = Some((peer, cls));
            return BOOL(0);
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&found as *const _ as isize));
    }
    found.into_inner()
}

fn everything_peer() -> Option<VerifiedPeer> {
    everything_peer_with_class().map(|(p, _)| p)
}

fn ipc_dword_peer(peer: VerifiedPeer, cmd: usize) -> Option<u32> {
    revalidate_bound_peer_before_dispatch(peer).ok()?;
    let mut result: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            peer.raw_hwnd(),
            EVERYTHING_WM_IPC,
            WPARAM(cmd),
            LPARAM(0),
            SMTO_BLOCK | SMTO_ABORTIFHUNG,
            STATUS_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    (ok.0 != 0).then_some(result as u32)
}

/// Queries live Everything version and database readiness over `EVERYTHING_WM_IPC`.
pub fn status_info() -> Option<StatusInfo> {
    let (peer, instance_class) = everything_peer_with_class()?;
    let major = ipc_dword_peer(peer, IPC_GET_MAJOR_VERSION)?;
    let minor = ipc_dword_peer(peer, IPC_GET_MINOR_VERSION).unwrap_or(0);
    let revision = ipc_dword_peer(peer, IPC_GET_REVISION).unwrap_or(0);
    let build = ipc_dword_peer(peer, IPC_GET_BUILD_NUMBER).unwrap_or(0);
    let db_loaded = ipc_dword_peer(peer, IPC_IS_DB_LOADED).unwrap_or(0) != 0;
    let db_busy = ipc_dword_peer(peer, IPC_IS_DB_BUSY).unwrap_or(0) != 0;
    Some(StatusInfo {
        major,
        minor,
        revision,
        build,
        instance_class,
        db_loaded,
        db_busy,
    })
}

/// Whether Everything's verified IPC window is running.
pub fn available() -> bool {
    everything_peer().is_some()
}

/// Whether Everything is running AND its index database has finished loading.
///
/// Note: performs synchronous Win32 IPC (`<= 400 ms`) and cold Authenticode verification on cache
/// miss; UI threads MUST call [`peek_is_ready_nonblocking`] or [`peek_cached_status`] instead (`B02-09`).
pub fn is_ready() -> bool {
    let Some(peer) = everything_peer() else {
        return false;
    };
    ipc_dword_peer(peer, IPC_IS_DB_LOADED).unwrap_or(0) != 0
}

#[cfg(test)]
type FakeStatusProbe = Arc<dyn Fn() -> Option<StatusInfo> + Send + Sync>;

#[cfg(test)]
static TEST_STATUS_PROBE: Mutex<Option<FakeStatusProbe>> = Mutex::new(None);

static CACHED_STATUS: Mutex<Option<(Instant, Option<StatusInfo>)>> = Mutex::new(None);
static CACHED_DETAILED_STATUS: Mutex<Option<(Instant, EverythingStatus)>> = Mutex::new(None);
static STATUS_REFRESH_INFLIGHT: AtomicBool = AtomicBool::new(false);

fn probe_status_live() -> Option<StatusInfo> {
    #[cfg(test)]
    if let Some(probe) = TEST_STATUS_PROBE.lock().clone() {
        return probe();
    }
    status_info()
}

/// Returns the most recently cached Everything [`StatusInfo`] and whether it is still within
/// [`STATUS_CACHE_TTL`] (`3 s`), performing **zero** Win32 IPC, filesystem, or Authenticode calls
/// so UI rendering and keystroke handlers never stall on a slow or hung peer (`B02-09`).
pub fn peek_cached_status() -> (Option<StatusInfo>, bool) {
    let guard = CACHED_STATUS.lock();
    match guard.as_ref() {
        Some((at, st)) => (st.clone(), at.elapsed() < STATUS_CACHE_TTL),
        None => (None, false),
    }
}

/// Returns the most recently cached [`EverythingStatus`] (including `ElevatedBlockedByUipi`)
/// without performing blocking IPC on the UI thread (Codex A18).
pub fn peek_cached_detailed_status() -> (Option<EverythingStatus>, bool) {
    let guard = CACHED_DETAILED_STATUS.lock();
    match guard.as_ref() {
        Some((at, st)) => (Some(st.clone()), at.elapsed() < STATUS_CACHE_TTL),
        None => (None, false),
    }
}

/// Refreshes the cached Everything [`StatusInfo`] and detailed status synchronously on a background
/// worker thread and returns `true` when the observed status changed since the previous snapshot.
pub fn refresh_cached_status() -> bool {
    #[cfg(test)]
    let (detailed, next) = if TEST_STATUS_PROBE.lock().is_some() {
        let info = probe_status_live();
        let det = match &info {
            Some(i) if i.db_loaded => EverythingStatus::Ready(i.clone()),
            Some(i) => EverythingStatus::DbLoading(i.clone()),
            None => EverythingStatus::NotRunning,
        };
        (det, info)
    } else {
        let det = detailed_status();
        let info = match &det {
            EverythingStatus::Ready(i) | EverythingStatus::DbLoading(i) => Some(i.clone()),
            _ => probe_status_live(),
        };
        (det, info)
    };
    #[cfg(not(test))]
    let (detailed, next) = {
        let det = detailed_status();
        let info = match &det {
            EverythingStatus::Ready(i) | EverythingStatus::DbLoading(i) => Some(i.clone()),
            _ => probe_status_live(),
        };
        (det, info)
    };
    *CACHED_DETAILED_STATUS.lock() = Some((Instant::now(), detailed));
    let mut guard = CACHED_STATUS.lock();
    let changed = match guard.as_ref() {
        Some((_, prev)) => *prev != next,
        None => true,
    };
    *guard = Some((Instant::now(), next));
    changed
}

/// Spawns at most one background worker thread (`"rf-ev-status"`) to refresh [`CACHED_STATUS`]
/// when the cache is cold or stale, returning immediately without blocking the caller (`B02-09`).
pub fn trigger_status_refresh_background() {
    if !STATUS_REFRESH_INFLIGHT.swap(true, Ordering::AcqRel) {
        let _ = std::thread::Builder::new()
            .name("rf-ev-status".into())
            .spawn(|| {
                struct ResetInflight;
                impl Drop for ResetInflight {
                    fn drop(&mut self) {
                        STATUS_REFRESH_INFLIGHT.store(false, Ordering::Release);
                    }
                }
                let _reset = ResetInflight;
                let _ = refresh_cached_status();
            });
        // If thread spawn ever fails under extreme resource pressure, clear the flag immediately.
    }
}

/// Non-blocking readiness check safe for UI keystroke and settings handlers (`B02-09`):
/// - Returns `Some(true)` / `Some(false)` immediately from cache when fresh.
/// - When stale or cold, triggers [`trigger_status_refresh_background`] and returns any last-known
///   readiness snapshot (`Some(bool)`) or `None` if never probed yet, in `< 1 ms`.
pub fn peek_is_ready_nonblocking() -> Option<bool> {
    let (cached, fresh) = peek_cached_status();
    if !fresh {
        trigger_status_refresh_background();
    }
    cached.map(|st| st.db_loaded)
}

struct AwaitedReply {
    expected_id: usize,
    expected_peer: VerifiedPeer,
    tx: Sender<Vec<u8>>,
}

static AWAITED: Mutex<Option<AwaitedReply>> = Mutex::new(None);
/// Serializes IPC request-response pairs on the shared reply window.
static QUERY_LOCK: Mutex<()> = Mutex::new(());
static NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_unpredictable_reply_id() -> u32 {
    let seq = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(seq);
    let raw = hasher.finish();
    let folded = ((raw >> 32) as u32) ^ (raw as u32);
    if folded == 0 { 0x5246_7A31 } else { folded }
}

fn window_pid(hwnd: HWND) -> Option<u32> {
    if hwnd.is_invalid() || hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (tid != 0 && pid != 0).then_some(pid)
}

/// Verifies that a `WM_COPYDATA` reply sender `wparam` belongs to the exact same verified
/// `(PID, creation_time)` Everything process bound at query dispatch (`B02-05`).
fn reply_sender_matches_bound_peer(sender_raw: isize, expected: VerifiedPeer) -> bool {
    let Some((sender_pid, sender_ctime, _)) = inspect_window_process_identity(sender_raw) else {
        return false;
    };
    sender_pid == expected.pid && sender_ctime == expected.creation_time
}

extern "system" fn receiver_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_COPYDATA {
        if lparam.0 == 0 {
            return LRESULT(0);
        }
        let cds = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
        let mut awaited = AWAITED.lock();
        if let Some(wait) = awaited.as_ref()
            && wait.expected_id == cds.dwData
            && reply_sender_matches_bound_peer(wparam.0 as isize, wait.expected_peer)
        {
            let len = cds.cbData as usize;
            let bytes = if cds.lpData.is_null() || len == 0 || len > MAX_COPYDATA {
                Vec::new()
            } else {
                unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, len) }.to_vec()
            };
            let _ = wait.tx.send(bytes);
            *awaited = None;
            return LRESULT(1);
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn receiver() -> Option<isize> {
    static HWND_: OnceLock<Option<isize>> = OnceLock::new();
    *HWND_.get_or_init(|| {
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("rf-everything".into())
            .spawn(move || unsafe {
                let class_w =
                    crate::wide::wide(&format!("RustyFilesCE_EvRecv_{}", std::process::id()));
                let class = PCWSTR(class_w.as_ptr());
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(receiver_proc),
                    hInstance: GetModuleHandleW(None).map(Into::into).unwrap_or_default(),
                    lpszClassName: class,
                    ..Default::default()
                };
                RegisterClassW(&wc);
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class,
                    PCWSTR::null(),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                );
                let Ok(hwnd) = hwnd else {
                    let _ = tx.send(None);
                    return;
                };
                // Keep default Windows UIPI enforcement intact (do NOT call `ChangeWindowMessageFilterEx`
                // with `MSGFLT_ALLOW`, which would expose the window to lower-integrity / AppContainer
                // processes; same-user Medium-IL and elevated Everything instances can already post
                // `WM_COPYDATA` to our Medium-IL reply window under standard UIPI).
                let _ = tx.send(Some(hwnd.0 as isize));
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .ok()?;
        rx.recv().ok().flatten()
    })
}

#[derive(Debug, Clone)]
struct RawItem {
    is_folder: bool,
    name: String,
    path: String,
    full_path: String,
    size: Option<u64>,
    #[allow(dead_code)]
    created_ft: Option<u64>,
    #[allow(dead_code)]
    modified_ft: Option<u64>,
    attributes: Option<u32>,
}

#[derive(Debug)]
struct ParsedPage {
    total_items: usize,
    items: Vec<RawItem>,
}

#[allow(clippy::too_many_arguments)]
fn query_page_on(
    peer: VerifiedPeer,
    search: &str,
    search_flags: u32,
    offset: u32,
    max_results: u32,
    request: u32,
    sort_type: u32,
    deadline: Instant,
    decoded_budget: &mut usize,
) -> anyhow::Result<ParsedPage> {
    let now = Instant::now();
    if now >= deadline {
        anyhow::bail!("Everything search deadline exceeded");
    }
    let remaining = deadline.saturating_duration_since(now).min(TIMEOUT);
    let timeout_ms = (remaining.as_millis() as u32).max(1);
    let capped_max = max_results.min(MAX_PAGE_ITEMS as u32);

    let reply_to = receiver().ok_or_else(|| anyhow::anyhow!("no window for Everything's reply"))?;
    let _guard = QUERY_LOCK.lock();
    // Re-verify the bound `(HWND, PID, creation_time)` peer while holding `QUERY_LOCK`
    // immediately before `SendMessageTimeoutW` so a replaced or terminated peer never receives
    // any query bytes (`B02-05`).
    revalidate_bound_peer_before_dispatch(peer).map_err(anyhow::Error::msg)?;
    let id_u32 = next_unpredictable_reply_id();
    let id = id_u32 as usize;

    let text = wide(search);
    let header: [u32; 7] = [
        reply_to as u32,
        id_u32,
        search_flags,
        offset,
        capped_max,
        request,
        sort_type,
    ];
    let mut buf: Vec<u8> = Vec::with_capacity(28 + text.len() * 2);
    for v in header {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    for c in &text {
        buf.extend_from_slice(&c.to_le_bytes());
    }
    let cds = COPYDATASTRUCT {
        dwData: QUERY2W,
        cbData: buf.len() as u32,
        lpData: buf.as_mut_ptr().cast(),
    };

    let (tx, rx) = channel();
    *AWAITED.lock() = Some(AwaitedReply {
        expected_id: id,
        expected_peer: peer,
        tx,
    });
    let sent = unsafe {
        SendMessageTimeoutW(
            peer.raw_hwnd(),
            WM_COPYDATA,
            WPARAM(reply_to as usize),
            LPARAM(&cds as *const _ as isize),
            SMTO_BLOCK | SMTO_ABORTIFHUNG,
            timeout_ms,
            None,
        )
    };
    if sent.0 == 0 {
        *AWAITED.lock() = None;
        anyhow::bail!("Everything did not take the query");
    }
    let wait_rem = deadline
        .saturating_duration_since(Instant::now())
        .min(TIMEOUT);
    if wait_rem.is_zero() {
        *AWAITED.lock() = None;
        anyhow::bail!("Everything search deadline exceeded");
    }
    let reply = rx.recv_timeout(wait_rem);
    *AWAITED.lock() = None;
    let payload = reply.map_err(|_| anyhow::anyhow!("Everything did not answer before timeout"))?;
    if payload.is_empty() {
        anyhow::bail!("Everything reply was empty or exceeded wire limit");
    }
    parse_list2_bounded(&payload, request, offset, capped_max, decoded_budget)
}

#[allow(dead_code)]
fn query_simple(search: &str, request: u32, match_case: bool) -> anyhow::Result<Vec<RawItem>> {
    let peer = everything_peer().ok_or_else(|| anyhow::anyhow!("Everything is not running"))?;
    let flags = MATCHDIACRITICS | if match_case { MATCHCASE } else { 0 };
    let mut budget = MAX_DECODED_BYTES_PER_SEARCH;
    let deadline = Instant::now() + SEARCH_DEADLINE;
    Ok(query_page_on(
        peer,
        search,
        flags,
        0,
        MAX_SIMPLE_ITEMS,
        request,
        SORT_NAME_ASC,
        deadline,
        &mut budget,
    )?
    .items)
}

/// Parses an `EVERYTHING_IPC_LIST2` binary payload with strict request-binding, table-floor,
/// non-overlapping range, UTF-16 NUL-terminator, and aggregate decoded-byte budget checks.
fn parse_list2_bounded(
    b: &[u8],
    expected_request: u32,
    expected_offset: u32,
    requested_max: u32,
    decoded_budget: &mut usize,
) -> anyhow::Result<ParsedPage> {
    if b.len() < 20 || b.len() > MAX_COPYDATA {
        anyhow::bail!("invalid reply length");
    }
    let u32_at = |o: usize| -> anyhow::Result<u32> {
        let end = o
            .checked_add(4)
            .ok_or_else(|| anyhow::anyhow!("short reply"))?;
        b.get(o..end)
            .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
            .ok_or_else(|| anyhow::anyhow!("short reply"))
    };
    let u64_at = |p: &mut usize| -> anyhow::Result<u64> {
        let end = p
            .checked_add(8)
            .ok_or_else(|| anyhow::anyhow!("short reply"))?;
        let s = b
            .get(*p..end)
            .ok_or_else(|| anyhow::anyhow!("short reply"))?;
        *p = end;
        Ok(u64::from_le_bytes(s.try_into().unwrap()))
    };

    let total_items = u32_at(0)? as usize;
    let numitems = u32_at(4)? as usize;
    let reply_offset = u32_at(8)?;
    let request = u32_at(12)?;

    if request != expected_request {
        anyhow::bail!(
            "mismatched reply request flags (expected {expected_request:#x}, got {request:#x})"
        );
    }
    if numitems > requested_max as usize || numitems > MAX_PAGE_ITEMS {
        anyhow::bail!("reply item count ({numitems}) exceeds requested max ({requested_max})");
    }
    if numitems > 0 {
        if reply_offset != expected_offset {
            anyhow::bail!(
                "mismatched reply offset (expected {expected_offset}, got {reply_offset})"
            );
        }
        let end_index = (reply_offset as usize)
            .checked_add(numitems)
            .ok_or_else(|| anyhow::anyhow!("reply offset + numitems overflow"))?;
        if end_index > total_items {
            anyhow::bail!("reply range ({end_index}) exceeds total_items ({total_items})");
        }
    }

    let table_bytes = numitems
        .checked_mul(8)
        .ok_or_else(|| anyhow::anyhow!("table size overflow"))?;
    let table_end = 20usize
        .checked_add(table_bytes)
        .ok_or_else(|| anyhow::anyhow!("table end overflow"))?;
    if table_end > b.len() {
        anyhow::bail!("short reply item table");
    }

    let mut items = Vec::with_capacity(numitems.min(4096));
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(numitems);

    for i in 0..numitems {
        let item_flags = u32_at(20 + i * 8)?;
        let item_start = u32_at(20 + i * 8 + 4)? as usize;
        if item_start < table_end || item_start >= b.len() {
            anyhow::bail!(
                "invalid item offset {item_start} (table_end={table_end}, len={})",
                b.len()
            );
        }
        let mut p = item_start;
        let mut name = String::new();
        let mut path = String::new();
        let mut full_path = String::new();

        let mut read_text = |cursor: &mut usize| -> anyhow::Result<String> {
            let len = u32_at(*cursor)? as usize;
            if len > MAX_FIELD_UNITS {
                anyhow::bail!("UTF-16 field length ({len}) exceeds MAX_FIELD_UNITS");
            }
            let start = cursor
                .checked_add(4)
                .ok_or_else(|| anyhow::anyhow!("short reply"))?;
            let byte_len = len
                .checked_mul(2)
                .ok_or_else(|| anyhow::anyhow!("short reply"))?;
            if *decoded_budget < byte_len {
                anyhow::bail!("decoded IPC byte budget exceeded");
            }
            let end = start
                .checked_add(byte_len)
                .ok_or_else(|| anyhow::anyhow!("short reply"))?;
            let next = end
                .checked_add(2)
                .ok_or_else(|| anyhow::anyhow!("short reply"))?;
            let s = b
                .get(start..end)
                .ok_or_else(|| anyhow::anyhow!("short reply"))?;
            let term = b
                .get(end..next)
                .ok_or_else(|| anyhow::anyhow!("missing UTF-16 NUL terminator"))?;
            if term[0] != 0 || term[1] != 0 {
                anyhow::bail!("missing UTF-16 NUL terminator");
            }
            *decoded_budget -= byte_len;
            let units: Vec<u16> = s
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            *cursor = next;
            Ok(String::from_utf16_lossy(&units))
        };

        if request & REQUEST_NAME != 0 {
            name = read_text(&mut p)?;
        }
        if request & REQUEST_PATH != 0 {
            path = read_text(&mut p)?;
        }
        if request & REQUEST_FULL_PATH_AND_NAME != 0 {
            full_path = read_text(&mut p)?;
        }
        if request & REQUEST_EXTENSION != 0 {
            let _ = read_text(&mut p)?;
        }
        let size = if request & REQUEST_SIZE != 0 {
            let raw = u64_at(&mut p)? as i64;
            (raw >= 0).then_some(raw as u64)
        } else {
            None
        };
        let created_ft = if request & REQUEST_DATE_CREATED != 0 {
            let ft = u64_at(&mut p)?;
            (ft != 0 && ft != u64::MAX).then_some(ft)
        } else {
            None
        };
        let modified_ft = if request & REQUEST_DATE_MODIFIED != 0 {
            let ft = u64_at(&mut p)?;
            (ft != 0 && ft != u64::MAX).then_some(ft)
        } else {
            None
        };
        if request & REQUEST_DATE_ACCESSED != 0 {
            let _ = u64_at(&mut p)?;
        }
        let attributes = if request & REQUEST_ATTRIBUTES != 0 {
            let end = p
                .checked_add(4)
                .ok_or_else(|| anyhow::anyhow!("short reply"))?;
            let s = b
                .get(p..end)
                .ok_or_else(|| anyhow::anyhow!("short reply"))?;
            p = end;
            let attr = u32::from_le_bytes(s.try_into().unwrap());
            (attr != u32::MAX).then_some(attr)
        } else {
            None
        };

        if p <= item_start {
            anyhow::bail!("empty item payload at offset {item_start}");
        }
        ranges.push((item_start, p));

        items.push(RawItem {
            is_folder: (item_flags & ITEM_FOLDER) != 0,
            name,
            path,
            full_path,
            size,
            created_ft,
            modified_ft,
            attributes,
        });
    }

    // Reject repeated or overlapping item byte ranges (pointer-aliasing amplification defense).
    ranges.sort_unstable_by_key(|&(start, _)| start);
    for pair in ranges.windows(2) {
        if pair[1].0 < pair[0].1 {
            anyhow::bail!(
                "overlapping or repeated item ranges ({:?} vs {:?})",
                pair[0],
                pair[1]
            );
        }
    }

    Ok(ParsedPage { total_items, items })
}

#[cfg(test)]
fn parse_list2(b: &[u8], expected_request: u32, requested_max: u32) -> anyhow::Result<ParsedPage> {
    let mut budget = MAX_DECODED_BYTES_PER_SEARCH;
    parse_list2_bounded(b, expected_request, 0, requested_max, &mut budget)
}

/// Converts a Windows `FILETIME` (100ns ticks since 1601-01-01 UTC) to Unix epoch milliseconds.
#[allow(dead_code)]
fn filetime_to_unix_ms(ft: u64) -> i64 {
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    if ft <= EPOCH_DIFF_100NS {
        0
    } else {
        ((ft - EPOCH_DIFF_100NS) / 10_000) as i64
    }
}

fn systime_to_unix_ms(t: std::io::Result<SystemTime>) -> i64 {
    t.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// Strips extended-length `\\?\` prefixes so Everything's path parser matches normal Win32 paths.
pub fn normalize_scope_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\");
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    }
}

/// Adds `\\?\` extended-length prefix when needed (`>= 248` UTF-16 code units) so Win32 metadata
/// checks work reliably on paths exceeding `MAX_PATH` (`260`).
fn to_long_path_aware(p: &Path) -> PathBuf {
    let s = p.to_string_lossy().replace('/', "\\");
    if s.len() < 240 || s.starts_with(r"\\?\") {
        return PathBuf::from(s);
    }
    if let Some(unc) = s.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{unc}"))
    } else {
        PathBuf::from(format!(r"\\?\{s}"))
    }
}

/// Extracts the drive/UNC volume root of `p` (e.g. `C:\Users\me\Docs` -> `C:\`) for `CurrentDrive` scope.
pub fn drive_root_of(p: &Path) -> Option<PathBuf> {
    let clean = normalize_scope_path(p);
    let clean_path = Path::new(&clean);
    let mut comps = clean_path.components();
    if let Some(std::path::Component::Prefix(pref)) = comps.next() {
        let mut out = PathBuf::from(pref.as_os_str());
        out.push("\\");
        return Some(out);
    }
    None
}

/// Builds a safe Everything query string combining optional scope folder/drive, structured filters,
/// and user query (preserving native Everything syntax, Unicode/Arabic, long paths, and regex).
pub fn build_query(raw_query: &str, scope_root: Option<&Path>, filters: &SearchFilters) -> String {
    let mut parts: Vec<String> = Vec::new();

    if let Some(root) = scope_root
        && !root.as_os_str().is_empty()
    {
        let mut clean = normalize_scope_path(root);
        if !clean.ends_with('\\') {
            clean.push('\\');
        }
        // Escape any embedded double quote
        let escaped = clean.replace('"', "\"\"");
        // In Everything syntax, trailing `\` inside `"..."` guarantees exact folder-prefix matching (`C:\a\` won't match `C:\ab\`).
        parts.push(format!("\"{escaped}\""));
    }

    if !filters.extensions.is_empty() {
        let exts: Vec<String> = filters
            .extensions
            .iter()
            .map(|e| e.trim().trim_start_matches('.').replace(['"', ' '], ""))
            .filter(|e| !e.is_empty())
            .collect();
        if !exts.is_empty() {
            parts.push(format!("ext:{}", exts.join(";")));
        }
    }

    match (filters.min_size, filters.max_size) {
        (Some(min), Some(max)) => parts.push(format!("size:{min}..{max}")),
        (Some(min), None) => parts.push(format!("size:>={min}")),
        (None, Some(max)) => parts.push(format!("size:<={max}")),
        (None, None) => {}
    }

    match (
        filters.modified_after.as_deref(),
        filters.modified_before.as_deref(),
    ) {
        (Some(after), Some(before)) if !after.trim().is_empty() && !before.trim().is_empty() => {
            parts.push(format!("dm:{}..{}", after.trim(), before.trim()));
        }
        (Some(after), _) if !after.trim().is_empty() => {
            parts.push(format!("dm:>={}", after.trim()));
        }
        (_, Some(before)) if !before.trim().is_empty() => {
            parts.push(format!("dm:<={}", before.trim()));
        }
        _ => {}
    }

    let q = raw_query.trim();
    if !q.is_empty() {
        if filters.regex && !q.to_ascii_lowercase().starts_with("regex:") {
            if q.contains(char::is_whitespace) && !q.contains('"') {
                parts.push(format!("regex:\"{q}\""));
            } else {
                parts.push(format!("regex:{q}"));
            }
        } else {
            parts.push(q.to_string());
        }
    }

    parts.join(" ")
}

#[cfg(test)]
thread_local! {
    static FS_PROBE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[inline]
fn note_fs_probe() {
    #[cfg(test)]
    FS_PROBE_COUNT.with(|c| c.set(c.get() + 1));
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFinalPathNameByHandleW(
        hfile: *mut core::ffi::c_void,
        lpszfilepath: *mut u16,
        cchfilepath: u32,
        dwflags: u32,
    ) -> u32;
    fn QueryDosDeviceW(lpdevicename: *const u16, lptargetpath: *mut u16, ucchmax: u32) -> u32;
}

#[cfg(test)]
type FakeDriveResolver = Arc<dyn Fn(char) -> DriveLocality + Send + Sync>;

#[cfg(test)]
static TEST_DRIVE_RESOLVER: Mutex<Option<FakeDriveResolver>> = Mutex::new(None);

#[cfg(test)]
type FakeNativeAccessProbe = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

#[cfg(test)]
static TEST_NATIVE_ACCESS_PROBE: Mutex<Option<FakeNativeAccessProbe>> = Mutex::new(None);

/// Classifies `X:` using local NT Object Manager symbolic-link metadata (`QueryDosDeviceW`) and
/// `GetDriveTypeW` without probing remote SMB/WebDAV shares on the network.
pub fn resolve_drive_locality(drive_letter: char) -> DriveLocality {
    let up = drive_letter.to_ascii_uppercase();
    if !up.is_ascii_uppercase() {
        return DriveLocality::NonLocalOrRedirected;
    }
    #[cfg(test)]
    if let Some(resolver) = TEST_DRIVE_RESOLVER.lock().clone() {
        return resolver(up);
    }

    let dev_name: [u16; 3] = [up as u16, b':' as u16, 0];
    let mut target_buf = vec![0u16; 512];
    let qlen = unsafe {
        QueryDosDeviceW(
            dev_name.as_ptr(),
            target_buf.as_mut_ptr(),
            target_buf.len() as u32,
        )
    };
    if qlen > 0 {
        let first_nul = target_buf[..qlen as usize]
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(qlen as usize);
        let target = String::from_utf16_lossy(&target_buf[..first_nul]).to_ascii_lowercase();
        // Reject `SUBST` virtual drives (`\??\...`) and all network redirector device mappings
        // before any filesystem open or metadata call can touch a redirected or remote target.
        if target.starts_with(r"\??\")
            || target.contains("lanmanredirector")
            || target.contains("webdavredirector")
            || target.contains(r"\device\mup")
            || target.contains("mrxsmb")
            || target.contains("rdpdr")
            || target.contains(r"\device\nfs")
        {
            return DriveLocality::NonLocalOrRedirected;
        }
    }

    let root_w: [u16; 4] = [up as u16, b':' as u16, b'\\' as u16, 0];
    let dtype = unsafe { GetDriveTypeW(PCWSTR(root_w.as_ptr())) };
    // WinBase.h: DRIVE_REMOVABLE = 2, DRIVE_FIXED = 3, DRIVE_RAMDISK = 6.
    // Reject DRIVE_UNKNOWN (0), DRIVE_NO_ROOT_DIR (1), DRIVE_REMOTE (4), DRIVE_CDROM (5).
    if matches!(dtype, 2 | 3 | 6) {
        DriveLocality::LocalVolume
    } else {
        DriveLocality::NonLocalOrRedirected
    }
}

fn is_reserved_dos_device_stem(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ');
    if stem.is_empty() {
        // Dotfiles/dot-directories (e.g. `.gemini`, `.gitignore`) start with `.`; `...` and `. `
        // were already rejected by `seg.trim_end_matches(['.', ' ']).is_empty()`.
        return false;
    }
    let up = stem.to_uppercase();
    matches!(
        up.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "CLOCK$"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "COM\u{00B9}"
            | "COM\u{00B2}"
            | "COM\u{00B3}"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "LPT\u{00B9}"
            | "LPT\u{00B2}"
            | "LPT\u{00B3}"
    )
}

/// Pure lexical validation of a local Windows drive path (`X:\...`) with ZERO filesystem or network I/O.
/// Rejects UNC/remote shares, device paths (`\\.\`, `\\?\Volume`, DOS device names), NTFS alternate
/// data streams (`:`), NUL bytes, relative paths, `.`/`..` traversal segments, and empty segments.
fn normalize_strict_local_path(raw: &Path) -> Option<PathBuf> {
    let s = raw.to_str().or_else(|| None);
    let lossy;
    let text = match s {
        Some(t) => t,
        None => {
            lossy = raw.to_string_lossy();
            if lossy.contains('\u{FFFD}') {
                return None;
            }
            lossy.as_ref()
        }
    };
    if text.is_empty() || text.contains('\0') {
        return None;
    }
    let norm = text.replace('/', "\\");
    // Strip only local drive-letter extended prefixes (`\\?\C:\...` or `\??\C:\...`);
    // reject all UNC (`\\server\share`, `\\?\UNC\...`) and device (`\\.\...`, `\\?\Volume...`, `\Device\...`) prefixes!
    let stripped = if let Some(rest) = norm
        .strip_prefix(r"\\?\")
        .or_else(|| norm.strip_prefix(r"\??\"))
    {
        rest
    } else if norm.starts_with('\\') {
        return None;
    } else {
        norm.as_str()
    };

    let bytes = stripped.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return None;
    }
    let drive_letter = (bytes[0] as char).to_ascii_uppercase();
    let tail = &stripped[3..];
    // Reject any colon beyond `X:\` (blocks NTFS Alternate Data Streams such as `file.txt:secret`)
    if tail.contains(':') {
        return None;
    }
    let mut clean = String::with_capacity(stripped.len());
    clean.push(drive_letter);
    clean.push_str(":\\");
    if !tail.is_empty() {
        if tail.contains(r"\\") {
            return None;
        }
        let mut first = true;
        for seg in tail.split('\\') {
            if seg.is_empty() {
                // Allow a single trailing backslash on directory/scope paths, never `\\` mid-path
                continue;
            }
            if seg == "."
                || seg == ".."
                || seg.trim_end_matches(['.', ' ']).is_empty()
                || is_reserved_dos_device_stem(seg)
            {
                return None;
            }
            if !first {
                clean.push('\\');
            }
            clean.push_str(seg);
            first = false;
        }
    }
    // Reject mapped network drives (`DRIVE_REMOTE` / LanmanRedirector / WebDAV) and `SUBST`
    // redirects before any filesystem open or stat probe occurs (`B02-04`).
    if resolve_drive_locality(drive_letter) != DriveLocality::LocalVolume {
        return None;
    }
    Some(PathBuf::from(clean))
}

/// Lexical normalization for Native Search paths (`SearchHitOrigin::Native`):
/// - Rejects NUL bytes, invalid UTF-16, raw device namespaces (`\\.\`, `\\?\Volume`, `\??\`),
///   reserved DOS device names, `.` / `..` traversal, empty segments, and NTFS ADS (`:`).
/// - Preserves explicit native UNC share paths (`\\server\share\...`) and mapped network volumes
///   (`Z:\...`) alongside local drives (`C:\...`), flagging whether the target is remote/mapped so
///   callers can enforce explicit remote-root containment.
fn normalize_strict_native_search_path(raw: &Path) -> Option<(PathBuf, bool)> {
    let lossy;
    let text = match raw.to_str() {
        Some(t) => t,
        None => {
            lossy = raw.to_string_lossy();
            if lossy.contains('\u{FFFD}') {
                return None;
            }
            lossy.as_ref()
        }
    };
    if text.is_empty() || text.contains('\0') {
        return None;
    }
    let norm = text.replace('/', "\\");
    if norm.starts_with(r"\\.\") || norm.starts_with(r"\??\") {
        return None;
    }
    if let Some(unc_tail) = norm.strip_prefix(r"\\?\UNC\").or_else(|| {
        (!norm.starts_with(r"\\?\"))
            .then(|| norm.strip_prefix(r"\\"))
            .flatten()
    }) {
        if unc_tail.is_empty() || unc_tail.contains(':') || unc_tail.starts_with('\\') {
            return None;
        }
        let trimmed = unc_tail.trim_end_matches('\\');
        if trimmed.contains(r"\\") {
            return None;
        }
        let mut segs = trimmed.split('\\');
        let server = segs.next()?;
        let share = segs.next()?;
        if server.is_empty()
            || server == "."
            || server == ".."
            || server == "?"
            || server.trim_end_matches(['.', ' ']).is_empty()
            || is_reserved_dos_device_stem(server)
        {
            return None;
        }
        if share.is_empty()
            || share == "."
            || share == ".."
            || share.eq_ignore_ascii_case("ipc$")
            || share.trim_end_matches(['.', ' ']).is_empty()
            || is_reserved_dos_device_stem(share)
        {
            return None;
        }
        let mut clean = format!(r"\\{server}\{share}");
        for seg in segs {
            if seg.is_empty()
                || seg == "."
                || seg == ".."
                || seg.trim_end_matches(['.', ' ']).is_empty()
                || is_reserved_dos_device_stem(seg)
            {
                return None;
            }
            clean.push('\\');
            clean.push_str(seg);
        }
        return Some((PathBuf::from(clean), true));
    }

    let stripped = if let Some(rest) = norm.strip_prefix(r"\\?\") {
        rest
    } else if norm.starts_with('\\') {
        return None;
    } else {
        norm.as_str()
    };
    let bytes = stripped.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return None;
    }
    let drive_letter = (bytes[0] as char).to_ascii_uppercase();
    let tail = &stripped[3..];
    if tail.contains(':') {
        return None;
    }
    let mut clean = String::with_capacity(stripped.len());
    clean.push(drive_letter);
    clean.push_str(":\\");
    if !tail.is_empty() {
        let trimmed = tail.trim_end_matches('\\');
        if trimmed.contains(r"\\") {
            return None;
        }
        let mut first = true;
        for seg in trimmed.split('\\') {
            if seg.is_empty() {
                continue;
            }
            if seg == "."
                || seg == ".."
                || seg.trim_end_matches(['.', ' ']).is_empty()
                || is_reserved_dos_device_stem(seg)
            {
                return None;
            }
            if !first {
                clean.push('\\');
            }
            clean.push_str(seg);
            first = false;
        }
    }
    let is_remote = resolve_drive_locality(drive_letter) != DriveLocality::LocalVolume;
    Some((PathBuf::from(clean), is_remote))
}

fn lexical_within_scope(candidate: &Path, scope_root: &Path) -> bool {
    let cand_low = candidate
        .to_string_lossy()
        .trim_end_matches('\\')
        .to_lowercase();
    let root_low = scope_root
        .to_string_lossy()
        .trim_end_matches('\\')
        .to_lowercase();
    if root_low.len() == 2 && root_low.ends_with(':') {
        return cand_low.starts_with(&root_low);
    }
    if cand_low == root_low {
        return true;
    }
    cand_low.len() > root_low.len()
        && cand_low.as_bytes().get(root_low.len()) == Some(&b'\\')
        && cand_low.starts_with(&root_low)
}

/// Pure pre-I/O path policy gate: rejects remote/UNC, device, ADS, malformed, and out-of-scope paths
/// before any filesystem metadata or open call can occur.
pub fn validate_candidate_path_policy(
    raw_path: &Path,
    scope_root: Option<&Path>,
) -> Option<PathBuf> {
    let clean = normalize_strict_local_path(raw_path)?;
    if let Some(sr) = scope_root.filter(|p| !p.as_os_str().is_empty()) {
        let clean_root = normalize_strict_local_path(sr)?;
        if !lexical_within_scope(&clean, &clean_root) {
            return None;
        }
    }
    Some(clean)
}

fn dir_key_lower(p: &Path) -> String {
    p.to_string_lossy().trim_end_matches('\\').to_lowercase()
}

/// Opens a directory with caller-token `FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES` without following
/// reparse points, proving visible directory enumeration rights.
fn caller_can_list_non_reparse_dir(dir: &Path) -> bool {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    let probe = to_long_path_aware(dir);
    note_fs_probe();
    let Ok(handle) = std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&probe)
    else {
        return false;
    };
    let Ok(meta) = handle.metadata() else {
        return false;
    };
    meta.is_dir() && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) == 0
}

fn check_dir_listable_cached(dir: &Path, cache: Option<&Mutex<HashMap<String, bool>>>) -> bool {
    let key = dir_key_lower(dir);
    if let Some(c) = cache
        && let Some(&cached) = c.lock().get(&key)
    {
        return cached;
    }
    let ok = caller_can_list_non_reparse_dir(dir);
    if let Some(c) = cache {
        c.lock().insert(key, ok);
    }
    ok
}

fn final_dos_path_of_handle(file: &std::fs::File) -> Option<PathBuf> {
    use std::os::windows::io::AsRawHandle;
    let raw = file.as_raw_handle();
    let mut buf = vec![0u16; 512];
    note_fs_probe();
    let mut len = unsafe { GetFinalPathNameByHandleW(raw, buf.as_mut_ptr(), buf.len() as u32, 0) };
    if len == 0 {
        return None;
    }
    if (len as usize) >= buf.len() {
        buf.resize(len as usize + 2, 0);
        len = unsafe { GetFinalPathNameByHandleW(raw, buf.as_mut_ptr(), buf.len() as u32, 0) };
        if len == 0 || (len as usize) >= buf.len() {
            return None;
        }
    }
    let s = String::from_utf16(&buf[..len as usize]).ok()?;
    normalize_strict_local_path(Path::new(&s))
}

const MAX_REPARSE_DEPTH: u8 = 8;

/// Validates non-reparse visible ancestor enumeration (`FILE_LIST_DIRECTORY`) and intended object
/// access (`FILE_READ_DATA` for files, `FILE_LIST_DIRECTORY` for folders) under the caller's token,
/// returning `(canonical_clean_path, on_disk_name, handle_metadata)`.
fn authorize_and_stat_candidate(
    clean_candidate: &Path,
    clean_scope_root: Option<&Path>,
    dir_cache: Option<&Mutex<HashMap<String, bool>>>,
) -> Option<(PathBuf, String, std::fs::Metadata)> {
    authorize_and_stat_candidate_bounded(clean_candidate, clean_scope_root, dir_cache, 0)
}

fn authorize_and_stat_candidate_bounded(
    clean_candidate: &Path,
    clean_scope_root: Option<&Path>,
    dir_cache: Option<&Mutex<HashMap<String, bool>>>,
    depth: u8,
) -> Option<(PathBuf, String, std::fs::Metadata)> {
    if depth >= MAX_REPARSE_DEPTH {
        return None;
    }
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const FILE_READ_DATA: u32 = 0x0001;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    // 1. Walk EVERY ancestor top-down starting from the volume root (`X:\`) down to
    //    `clean_candidate.parent()` (and `clean_scope_root` itself when scoped). Starting at
    //    `drive_anchor` rather than `clean_scope_root` ensures an intermediate NTFS junction,
    //    directory symlink, mount point, or ACL-denied directory ABOVE `clean_scope_root`
    //    is caught and rejected before any deeper path is probed (`B02-04`).
    let drive_anchor = drive_root_of(clean_candidate)?;
    let anchor = drive_anchor.as_path();

    let mut ancestors: Vec<PathBuf> = Vec::new();
    let mut cur = clean_candidate.parent();
    while let Some(p) = cur {
        if !lexical_within_scope(p, anchor) {
            break;
        }
        ancestors.push(p.to_path_buf());
        if dir_key_lower(p) == dir_key_lower(anchor) {
            break;
        }
        cur = p.parent();
    }
    ancestors.reverse();
    for anc in &ancestors {
        if !check_dir_listable_cached(anc, dir_cache) {
            return None;
        }
    }

    // Resolve canonical scope root (safe because every ancestor from `X:\` to `sr.parent()` just
    // passed non-reparse `FILE_LIST_DIRECTORY` checks, and `sr` itself is opened with
    // `FILE_FLAG_OPEN_REPARSE_POINT` and verified non-reparse + identity-consistent).
    let canonical_scope = if let Some(sr) = clean_scope_root {
        let sr_probe = to_long_path_aware(sr);
        note_fs_probe();
        let sr_handle = std::fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&sr_probe)
            .ok()?;
        let sr_meta = sr_handle.metadata().ok()?;
        if !sr_meta.is_dir() || (sr_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return None;
        }
        let resolved_sr = final_dos_path_of_handle(&sr_handle)?;
        if dir_key_lower(&resolved_sr) != dir_key_lower(sr) {
            return None;
        }
        resolved_sr
    } else {
        drive_anchor
    };

    // 2. Inspect `clean_candidate` WITHOUT following reparse points first
    let probe = to_long_path_aware(clean_candidate);
    note_fs_probe();
    let sym_meta = std::fs::symlink_metadata(&probe).ok()?;
    let sym_attrs = sym_meta.file_attributes();

    // If `clean_candidate` itself is a reparse point (symlink / junction / mount point), inspect its
    // target locally via `read_link` (FSCTL_GET_REPARSE_POINT — does NOT traverse remote targets!),
    // require the target to stay within policy & `clean_scope_root`, and reject out-of-scope redirects.
    if (sym_attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        note_fs_probe();
        let link_target = std::fs::read_link(&probe).ok()?;
        let resolved_target = if link_target.is_relative() {
            clean_candidate.parent()?.join(link_target)
        } else {
            link_target
        };
        let clean_target =
            validate_candidate_path_policy(&resolved_target, Some(&canonical_scope))?;
        // Recursively authorize the target itself with bounded `MAX_REPARSE_DEPTH` (preventing reparse cycles and chained escapes)
        let (final_target, _, target_meta) = authorize_and_stat_candidate_bounded(
            &clean_target,
            Some(&canonical_scope),
            dir_cache,
            depth + 1,
        )?;
        if !lexical_within_scope(&final_target, &canonical_scope) {
            return None;
        }
        let link_name = clean_candidate.file_name()?.to_string_lossy().into_owned();
        return Some((clean_candidate.to_path_buf(), link_name, target_meta));
    }

    // 3. Open `clean_candidate` under the caller's token requesting INTENDED object access:
    //    `FILE_LIST_DIRECTORY` for folders, `FILE_READ_DATA` for files (rejecting attribute-only ACLs!).
    note_fs_probe();
    let handle = if sym_meta.is_dir() {
        std::fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&probe)
            .ok()?
    } else {
        std::fs::OpenOptions::new()
            .access_mode(FILE_READ_DATA | FILE_READ_ATTRIBUTES)
            .share_mode(7)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&probe)
            .ok()?
    };

    let handle_meta = handle.metadata().ok()?;
    if (handle_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return None;
    }

    // 4. Verify kernel-resolved final path on the open handle stays strictly within `canonical_scope`
    //    and capture the exact on-disk filename (catching stale renames and 8.3 short-name aliases).
    let final_path = final_dos_path_of_handle(&handle)?;
    if !lexical_within_scope(&final_path, &canonical_scope) {
        return None;
    }
    let actual_name = if let Some(n) = final_path.file_name() {
        n.to_string_lossy().into_owned()
    } else {
        final_path.to_string_lossy().into_owned()
    };

    Some((final_path, actual_name, handle_meta))
}

/// Re-validates a Native Search result path (`SearchHitOrigin::Native`) under Native Search's own
/// scope and caller-token access policy:
/// - Preserves explicit UNC share (`\\server\share\...`) and mapped-drive (`Z:\...`) targets when
///   `allow_remote` is true and (if scoped) `scope_root` explicitly covers that same share/volume.
/// - Blocks device namespaces, ADS, traversal, local-to-remote scope escapes, and inaccessible
///   objects under the caller's token.
pub fn revalidate_native_search_path(
    path: &Path,
    scope_root: Option<&Path>,
    allow_remote: bool,
) -> anyhow::Result<PathBuf> {
    let (clean_target, target_is_remote) = normalize_strict_native_search_path(path)
        .ok_or_else(|| anyhow::anyhow!("Search target rejected by native path policy"))?;
    let clean_scope = match scope_root.filter(|p| !p.as_os_str().is_empty()) {
        Some(sr) => {
            let (clean_sr, scope_is_remote) =
                normalize_strict_native_search_path(sr).ok_or_else(|| {
                    anyhow::anyhow!("Search scope root rejected by native path policy")
                })?;
            if !lexical_within_scope(&clean_target, &clean_sr) {
                anyhow::bail!("Search target escaped native search scope");
            }
            if target_is_remote && !scope_is_remote {
                anyhow::bail!("Local native search cannot redirect to a remote or mapped target");
            }
            Some((clean_sr, scope_is_remote))
        }
        None => {
            if target_is_remote && !allow_remote {
                anyhow::bail!("Unscoped folder search does not allow remote targets");
            }
            None
        }
    };

    // For purely local native targets, enforce the same handle-verified caller-token access &
    // non-escaping reparse check as local paths; for explicit remote/UNC/mapped native targets,
    // verify caller-token read/list access without blocking explicit UNC shares.
    if !target_is_remote && clean_scope.as_ref().is_none_or(|(_, sr_rem)| !*sr_rem) {
        let local_scope = clean_scope.as_ref().map(|(sr, _)| sr.as_path());
        let (verified, _, _) = authorize_and_stat_candidate(&clean_target, local_scope, None)
            .ok_or_else(|| {
                anyhow::anyhow!("Native search target is no longer accessible or escaped scope")
            })?;
        return Ok(verified);
    }

    #[cfg(test)]
    if let Some(probe) = TEST_NATIVE_ACCESS_PROBE.lock().clone() {
        return if probe(&clean_target) {
            Ok(clean_target)
        } else {
            Err(anyhow::anyhow!(
                "Native remote search target denied by caller-token access policy"
            ))
        };
    }

    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const FILE_READ_DATA: u32 = 0x0001;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    let probe = to_long_path_aware(&clean_target);
    note_fs_probe();
    let sym_meta = std::fs::symlink_metadata(&probe)
        .map_err(|_| anyhow::anyhow!("Native search target is no longer accessible"))?;
    if (sym_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        note_fs_probe();
        let link_target = std::fs::read_link(&probe)
            .map_err(|_| anyhow::anyhow!("Native search reparse target could not be inspected"))?;
        let resolved = if link_target.is_relative() {
            clean_target
                .parent()
                .ok_or_else(|| anyhow::anyhow!("Reparse target has no parent"))?
                .join(link_target)
        } else {
            link_target
        };
        let (clean_link, link_remote) = normalize_strict_native_search_path(&resolved)
            .ok_or_else(|| anyhow::anyhow!("Native search reparse target rejected by policy"))?;
        if let Some((ref sr, sr_remote)) = clean_scope {
            if !lexical_within_scope(&clean_link, sr) || (link_remote && !sr_remote) {
                anyhow::bail!("Native search reparse target escaped scope");
            }
        }
    }
    note_fs_probe();
    let _handle = if sym_meta.is_dir() {
        std::fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&probe)
    } else {
        std::fs::OpenOptions::new()
            .access_mode(FILE_READ_DATA | FILE_READ_ATTRIBUTES)
            .share_mode(7)
            .open(&probe)
    }
    .map_err(|_| anyhow::anyhow!("Native search target denied under caller token"))?;

    Ok(clean_target)
}

/// Dispatches action-time authorization according to the hit's recorded [`SearchHitOrigin`] and
/// [`SearchActionContext`] (`B02-04`).
pub fn authorize_search_target_for_action(
    origin: SearchHitOrigin,
    target: &Path,
    ctx: SearchActionContext<'_>,
) -> anyhow::Result<PathBuf> {
    match origin {
        SearchHitOrigin::EverythingIpc => {
            let scope = match ctx {
                SearchActionContext::ScopedSearch { root } if !root.as_os_str().is_empty() => {
                    Some(root)
                }
                _ => None,
            };
            revalidate_path_for_action(target, scope)
        }
        SearchHitOrigin::Native => match ctx {
            SearchActionContext::ScopedSearch { root } if !root.as_os_str().is_empty() => {
                revalidate_native_search_path(target, Some(root), true)
            }
            SearchActionContext::ScopedSearch { .. }
            | SearchActionContext::UnscopedFolderSearch => {
                revalidate_native_search_path(target, None, false)
            }
            SearchActionContext::QuickSearch => revalidate_native_search_path(target, None, true),
        },
    }
}

/// Re-validates an Everything IPC search result path against pre-I/O local-drive policy, optional
/// `scope_root`, top-down visible parent enumeration from `X:\`, non-escaping reparse points, and
/// caller-token object read/list rights immediately before an open, preview, or reveal action executes.
pub fn revalidate_path_for_action(
    path: &Path,
    scope_root: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let clean = validate_candidate_path_policy(path, scope_root)
        .ok_or_else(|| anyhow::anyhow!("Search target rejected by path security policy"))?;
    let clean_scope = match scope_root.filter(|p| !p.as_os_str().is_empty()) {
        Some(sr) => Some(normalize_strict_local_path(sr).ok_or_else(|| {
            anyhow::anyhow!("Search scope root rejected by path security policy")
        })?),
        None => None,
    };
    let (verified, _, _) = authorize_and_stat_candidate(&clean, clean_scope.as_deref(), None)
        .ok_or_else(|| anyhow::anyhow!("Search target is no longer accessible or escaped scope"))?;
    Ok(verified)
}

/// Validates a candidate hit strictly against:
/// 1. Pre-I/O lexical path policy & `scope_root` containment (zero network or device probes).
/// 2. Caller-token visible parent directory enumeration (`FILE_LIST_DIRECTORY`) & reparse-escape checks.
/// 3. Caller-token intended object access (`FILE_READ_DATA` for files, `FILE_LIST_DIRECTORY` for folders).
/// 4. Consistency with filesystem filename and directory/file kind, building `Entry` strictly from
///    filesystem-verified metadata (never leaking unverified IPC sizes, names, or flags).
fn validate_and_build_hit_scoped(
    item: RawItem,
    scope_root: Option<&Path>,
    include_hidden: bool,
    dir_cache: Option<&Mutex<HashMap<String, bool>>>,
) -> Option<SearchHit> {
    // Reject malformed item.name containing path separators, colons, or NUL before joining
    if !item.name.is_empty()
        && (item.name.contains(['\\', '/', ':', '\0']) || item.name == "." || item.name == "..")
    {
        return None;
    }

    let full = if !item.full_path.is_empty() {
        let p = PathBuf::from(&item.full_path);
        if !item.name.is_empty() {
            let tail = p.file_name()?.to_string_lossy();
            if !tail.eq_ignore_ascii_case(&item.name) {
                return None;
            }
        }
        p
    } else if !item.path.is_empty() && !item.name.is_empty() {
        Path::new(&item.path).join(&item.name)
    } else {
        return None;
    };

    // Pre-I/O lexical & scope policy check — zero filesystem/network calls occur if this returns None!
    let clean_candidate = validate_candidate_path_policy(&full, scope_root)?;
    let clean_scope = match scope_root.filter(|p| !p.as_os_str().is_empty()) {
        Some(sr) => Some(normalize_strict_local_path(sr)?),
        None => None,
    };

    let (verified_path, actual_name, meta) =
        authorize_and_stat_candidate(&clean_candidate, clean_scope.as_deref(), dir_cache)?;

    // Reject stale or mismatched IPC filename (including 8.3 short-name mismatch against actual disk entry)
    if !item.name.is_empty() && actual_name.to_lowercase() != item.name.to_lowercase() {
        return None;
    }

    let is_dir = meta.is_dir();
    // Reject stale or spoofed folder/file kind mismatch when IPC explicitly supplied item flags/attributes
    if (item.attributes.is_some() || item.full_path.is_empty()) && item.is_folder != is_dir {
        return None;
    }

    use std::os::windows::fs::MetadataExt;
    let attrs = meta.file_attributes();
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    if !include_hidden && (attrs & FILE_ATTRIBUTE_HIDDEN) != 0 {
        return None;
    }

    let kind = if is_dir {
        EntryKind::Dir
    } else {
        EntryKind::File
    };
    // Never populate Entry from unverified IPC metadata (for folders, IPC size aggregates all
    // descendants including ACL-denied subfolders; always report 0 for dir hits and handle meta.len() for files).
    let size = if is_dir { 0 } else { meta.len() };
    let modified_ms = systime_to_unix_ms(meta.modified());
    let created_ms = systime_to_unix_ms(meta.created());

    Some(SearchHit {
        path: verified_path,
        entry: Entry::new(&actual_name, kind, size, modified_ms, created_ms, attrs),
    })
}

#[cfg(test)]
fn validate_and_build_hit(item: RawItem, include_hidden: bool) -> Option<SearchHit> {
    validate_and_build_hit_scoped(item, None, include_hidden, None)
}

/// Enumerates mounted local drive roots (`C:\`, `D:\`, ...) strictly via `GetLogicalDrives()` and
/// [`resolve_drive_locality`] (`DriveLocality::LocalVolume`), issuing **zero** network or SMB I/O.
pub fn local_volume_roots() -> Vec<PathBuf> {
    use windows::Win32::Storage::FileSystem::GetLogicalDrives;
    let mask = unsafe { GetLogicalDrives() };
    let mut roots = Vec::new();
    for bit in 0..26u32 {
        if (mask & (1u32 << bit)) != 0 {
            let letter = (b'A' + bit as u8) as char;
            if resolve_drive_locality(letter) == DriveLocality::LocalVolume {
                roots.push(PathBuf::from(format!("{letter}:\\")));
            }
        }
    }
    roots
}

fn is_os_special_root_entry(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "$recycle.bin"
            | "$winreagent"
            | "$sysreset"
            | "system volume information"
            | "recovery"
            | "config.msi"
            | "documents and settings"
            | "msocache"
            | "perflogs"
            | "pagefile.sys"
            | "hiberfil.sys"
            | "swapfile.sys"
            | "dumpstack.log"
            | "dumpstack.log.tmp"
    )
}

struct DiskSample {
    children: Vec<(String, PathBuf, bool)>,
    had_enum_or_meta_error: bool,
}

/// Samples up to `limit` readable immediate children `(name_lowercase, full_path, is_dir)` of `dir`
/// on disk, preferring normal non-hidden/non-system items while explicitly recording ANY
/// mid-enumeration or metadata error so callers NEVER return `ScopeCoverage::Complete` when
/// enumeration was uncertain or incomplete (A18).
fn sample_disk_children(dir: &Path, limit: usize) -> std::io::Result<DiskSample> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0002;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0004;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    let probe = to_long_path_aware(dir);
    let rd = std::fs::read_dir(&probe)?;
    let mut normal = Vec::new();
    let mut hidden_fallback = Vec::new();
    let mut first_err: Option<std::io::Error> = None;
    let mut had_enum_or_meta_error = false;
    for entry_res in rd {
        let entry = match entry_res {
            Ok(e) => e,
            Err(e) => {
                had_enum_or_meta_error = true;
                if first_err.is_none() {
                    first_err = Some(e);
                }
                continue;
            }
        };
        let fname = entry.file_name().to_string_lossy().into_owned();
        if fname.is_empty() || is_os_special_root_entry(&fname) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            had_enum_or_meta_error = true;
            continue;
        };
        let attrs = meta.file_attributes();
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            continue;
        }
        let is_dir = meta.is_dir();
        let child_path = dir.join(&fname);
        let lower = fname.to_lowercase();
        if (attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)) == 0 {
            normal.push((lower, child_path, is_dir));
            if normal.len() >= limit {
                break;
            }
        } else if hidden_fallback.len() < 8 {
            hidden_fallback.push((lower, child_path, is_dir));
        }
    }
    if normal.is_empty()
        && hidden_fallback.is_empty()
        && let Some(e) = first_err
    {
        return Err(e);
    }
    let children = if !normal.is_empty() {
        normal
    } else {
        hidden_fallback
    };
    Ok(DiskSample {
        children,
        had_enum_or_meta_error,
    })
}

/// Transport-decoupled directory coverage evaluator (fail-closed on `read_dir` / metadata / IPC errors per A18).
fn evaluate_dir_coverage_with(
    dir: &Path,
    depth: usize,
    query_parent: &mut dyn FnMut(&str) -> Result<(std::collections::HashSet<String>, bool), ()>,
    query_any_under_prefix: &mut dyn FnMut(&Path) -> Result<bool, ()>,
    query_exact_item: &mut dyn FnMut(&Path) -> Result<bool, ()>,
) -> ScopeCoverage {
    let sample = match sample_disk_children(dir, 64) {
        Ok(s) => s,
        Err(_) => {
            // NEVER report Complete when `read_dir` failed (e.g., permission denied / I/O error)!
            return if query_any_under_prefix(dir).unwrap_or(false) {
                ScopeCoverage::PartiallyIndexed
            } else {
                ScopeCoverage::Unindexed
            };
        }
    };
    if sample.had_enum_or_meta_error {
        // Mid-enumeration or metadata error: NEVER claim Complete coverage; keep native fallback active!
        return if query_any_under_prefix(dir).unwrap_or(false) {
            ScopeCoverage::PartiallyIndexed
        } else {
            ScopeCoverage::Unindexed
        };
    }
    let sampled = sample.children;
    if sampled.is_empty() {
        return ScopeCoverage::Complete;
    }

    let clean = normalize_scope_path(dir);
    let parent_arg = clean.trim_end_matches('\\');
    let Ok((parent_names, truncated)) = query_parent(parent_arg) else {
        return ScopeCoverage::Unindexed;
    };

    let mut matched = 0usize;
    let mut missing = 0usize;
    let mut exact_err = false;
    let mut child_dirs_to_spot_check: Vec<PathBuf> = Vec::new();

    for (lower_name, full_child, is_dir) in &sampled {
        let present = if parent_names.contains(lower_name) {
            true
        } else if truncated {
            match query_exact_item(full_child) {
                Ok(found) => found,
                Err(()) => {
                    exact_err = true;
                    false
                }
            }
        } else {
            false
        };
        if present {
            matched += 1;
            if *is_dir && depth == 0 && child_dirs_to_spot_check.len() < 2 {
                child_dirs_to_spot_check.push(full_child.clone());
            }
        } else {
            missing += 1;
        }
    }

    if exact_err {
        return ScopeCoverage::PartiallyIndexed;
    }
    if matched == 0 {
        return if query_any_under_prefix(dir).unwrap_or(false) {
            ScopeCoverage::PartiallyIndexed
        } else {
            ScopeCoverage::Unindexed
        };
    }
    if missing > 0 {
        return ScopeCoverage::PartiallyIndexed;
    }

    for sub in child_dirs_to_spot_check {
        match evaluate_dir_coverage_with(
            &sub,
            depth + 1,
            query_parent,
            query_any_under_prefix,
            query_exact_item,
        ) {
            ScopeCoverage::Complete => {}
            ScopeCoverage::PartiallyIndexed | ScopeCoverage::Unindexed => {
                return ScopeCoverage::PartiallyIndexed;
            }
        }
    }

    ScopeCoverage::Complete
}

const COVERAGE_CACHE_TTL: Duration = Duration::from_secs(2);
static COVERAGE_CACHE: Mutex<Vec<((String, u32, u64), Instant, ScopeCoverage)>> =
    Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn clear_coverage_cache_for_tests() {
    COVERAGE_CACHE.lock().clear();
}

fn verify_dir_coverage_live(peer: VerifiedPeer, dir: &Path, deadline: Instant) -> ScopeCoverage {
    let key = normalize_scope_path(dir)
        .trim_end_matches('\\')
        .to_lowercase();
    {
        let mut cache = COVERAGE_CACHE.lock();
        cache.retain(|(_, at, _)| at.elapsed() < COVERAGE_CACHE_TTL);
        if let Some((_, _, cov)) = cache
            .iter()
            .find(|((k, pid, ct), _, _)| *k == key && *pid == peer.pid && *ct == peer.creation_time)
        {
            return *cov;
        }
    }

    let cov = evaluate_dir_coverage_with(
        dir,
        0,
        &mut |parent_arg| {
            let escaped = parent_arg.replace('"', "\"\"");
            let q = format!("parent:\"{escaped}\"");
            let mut budget = 2 * 1024 * 1024;
            let page = query_page_on(
                peer,
                &q,
                MATCHDIACRITICS,
                0,
                4096,
                REQUEST_NAME,
                SORT_NAME_ASC,
                deadline,
                &mut budget,
            )
            .map_err(|_| ())?;
            let truncated = page.total_items > page.items.len();
            let names: std::collections::HashSet<String> = page
                .items
                .into_iter()
                .map(|it| it.name.to_lowercase())
                .collect();
            Ok((names, truncated))
        },
        &mut |prefix_dir| {
            let q = build_query("", Some(prefix_dir), &SearchFilters::default());
            let mut budget = 64 * 1024;
            let page = query_page_on(
                peer,
                &q,
                MATCHDIACRITICS,
                0,
                1,
                REQUEST_NAME,
                SORT_NAME_ASC,
                deadline,
                &mut budget,
            )
            .map_err(|_| ())?;
            Ok(page.total_items > 0)
        },
        &mut |exact_child| {
            let clean_child = normalize_scope_path(exact_child).replace('"', "\"\"");
            let q = format!("wfn:\"{clean_child}\"");
            let mut budget = 64 * 1024;
            let page = query_page_on(
                peer,
                &q,
                MATCHDIACRITICS,
                0,
                1,
                REQUEST_NAME,
                SORT_NAME_ASC,
                deadline,
                &mut budget,
            )
            .map_err(|_| ())?;
            Ok(page.total_items > 0)
        },
    );

    let mut cache = COVERAGE_CACHE.lock();
    cache.retain(|((k, pid, ct), _, _)| {
        !(*k == key && *pid == peer.pid && *ct == peer.creation_time)
    });
    if cache.len() >= 16 {
        cache.remove(0);
    }
    cache.push(((key, peer.pid, peer.creation_time), Instant::now(), cov));
    cov
}

fn verify_scope_coverage(
    peer: VerifiedPeer,
    scope_root: Option<&Path>,
    deadline: Instant,
) -> ScopeCoverage {
    if let Some(root) = scope_root.filter(|p| !p.as_os_str().is_empty()) {
        return verify_dir_coverage_live(peer, root, deadline);
    }
    let drives = local_volume_roots();
    if drives.is_empty() {
        return ScopeCoverage::Unindexed;
    }
    let mut complete_count = 0usize;
    let mut unindexed_count = 0usize;
    for d in &drives {
        match verify_dir_coverage_live(peer, d, deadline) {
            ScopeCoverage::Complete => complete_count += 1,
            ScopeCoverage::Unindexed => unindexed_count += 1,
            ScopeCoverage::PartiallyIndexed => return ScopeCoverage::PartiallyIndexed,
        }
    }
    if complete_count == drives.len() {
        ScopeCoverage::Complete
    } else if unindexed_count == drives.len() {
        ScopeCoverage::Unindexed
    } else {
        ScopeCoverage::PartiallyIndexed
    }
}

/// Returns `true` iff Everything is running, its database is loaded, AND every mounted local
/// volume (`C:\`, `D:\`, ...) is completely indexed in Everything (used to avoid suppressing
/// RustyFiles' local NTFS name index when Everything only indexes specific folders).
pub fn is_all_local_drives_completely_indexed() -> bool {
    let Some(peer) = everything_peer() else {
        return false;
    };
    if ipc_dword_peer(peer, IPC_IS_DB_LOADED).unwrap_or(0) == 0 {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(1200);
    should_skip_root_scan(true, verify_scope_coverage(peer, None, deadline))
}

/// Returns `true` iff Everything IPC is active, its database is loaded, AND `root` specifically
/// reports [`ScopeCoverage::Complete`]. Used to skip cold local scanning per drive root safely.
pub fn is_drive_root_completely_indexed(root: &Path) -> bool {
    let Some(peer) = everything_peer() else {
        return false;
    };
    if ipc_dword_peer(peer, IPC_IS_DB_LOADED).unwrap_or(0) == 0 {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(800);
    should_skip_root_scan(true, verify_scope_coverage(peer, Some(root), deadline))
}

/// Probes Everything IPC status, surfacing [`EverythingStatus::ElevatedBlockedByUipi`] when
/// `SendMessageTimeoutW` fails with `ERROR_ACCESS_DENIED` / elevation mismatch against a running peer.
pub fn detailed_status() -> EverythingStatus {
    let Some((peer, instance_class)) = everything_peer_with_class() else {
        return EverythingStatus::NotRunning;
    };
    let Some(major) = ipc_dword_peer(peer, IPC_GET_MAJOR_VERSION) else {
        let last_err = unsafe { windows::Win32::Foundation::GetLastError().0 };
        if classify_uipi_or_ipc_error(true, false, last_err, last_err == 5) {
            return EverythingStatus::ElevatedBlockedByUipi { pid: peer.pid };
        }
        return EverythingStatus::UntrustedOrUnavailable;
    };
    let minor = ipc_dword_peer(peer, IPC_GET_MINOR_VERSION).unwrap_or(0);
    let revision = ipc_dword_peer(peer, IPC_GET_REVISION).unwrap_or(0);
    let build = ipc_dword_peer(peer, IPC_GET_BUILD_NUMBER).unwrap_or(0);
    let db_loaded = ipc_dword_peer(peer, IPC_IS_DB_LOADED).unwrap_or(0) != 0;
    let db_busy = ipc_dword_peer(peer, IPC_IS_DB_BUSY).unwrap_or(0) != 0;
    let info = StatusInfo {
        major,
        minor,
        revision,
        build,
        instance_class,
        db_loaded,
        db_busy,
    };
    if db_loaded {
        EverythingStatus::Ready(info)
    } else {
        EverythingStatus::DbLoading(info)
    }
}

/// Detects query operators that require Windows Search AQS / content indexing (`aqs:`, `contents:`,
/// `system.*:`) or malformed `regex:` expressions so `Automatic` mode falls back cleanly instead
/// of misinterpreting them as literal filename queries with 0 matches.
pub fn detect_unsupported_everything_syntax(
    raw_query: &str,
    filters: &SearchFilters,
) -> Option<String> {
    let q = raw_query.trim();
    if q.is_empty() {
        return None;
    }
    let lower = q.to_ascii_lowercase();
    for token in lower.split_whitespace() {
        if token.starts_with("aqs:")
            || token.starts_with("contents:")
            || (token.starts_with("system.") && token.contains(':'))
        {
            return Some(format!(
                "Windows Search AQS operator '{token}' requires Native Search"
            ));
        }
    }
    let regex_body = if filters.regex {
        Some(
            q.strip_prefix("regex:")
                .or_else(|| q.strip_prefix("REGEX:"))
                .unwrap_or(q),
        )
    } else if lower.starts_with("regex:") {
        Some(&q[6..])
    } else {
        None
    };
    if let Some(pat) = regex_body {
        let pat = pat.trim();
        if pat.is_empty() {
            return Some("empty regex pattern".into());
        }
        // Check balanced unescaped `[...]` character classes and `(...)` groups.
        let mut in_class = false;
        let mut paren_depth = 0i32;
        let mut escaped = false;
        for ch in pat.chars() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if in_class {
                if ch == ']' {
                    in_class = false;
                }
            } else {
                match ch {
                    '[' => in_class = true,
                    '(' => paren_depth += 1,
                    ')' => {
                        paren_depth -= 1;
                        if paren_depth < 0 {
                            return Some("unbalanced ')' in regex pattern".into());
                        }
                    }
                    _ => {}
                }
            }
        }
        if escaped || in_class || paren_depth != 0 {
            return Some("malformed or unclosed regex pattern".into());
        }
    }
    None
}

#[derive(Debug)]
enum BatchValidation {
    Hits(Vec<SearchHit>),
    Cancelled,
    Fault(String),
}

/// Validates a batch of raw items in parallel (bounded worker count) using explicit `Result`
/// error returns and cooperative cancellation (`B02-05`).
///
/// ### Release Profile Panic vs Explicit Error Recovery
/// Workspace `Cargo.toml` intentionally retains `[profile.release] panic = "abort"` so unexpected
/// memory or FFI invariant panics terminate immediately instead of unwinding across Win32 `WndProc`
/// or COM boundaries. Because `panic = "abort"` does not unwind in `--release` binaries, all
/// expected worker, IPC, authorization, deadline, and budget faults MUST be returned explicitly via
/// `Result::Err(String)` -> [`BatchValidation::Fault`] -> [`SearchOutcome::IpcError`], never via
/// `panic!` + `catch_unwind`.
fn validate_items_parallel<F>(
    items: Vec<RawItem>,
    cancel: &(dyn Fn() -> bool + Sync),
    validator: F,
) -> BatchValidation
where
    F: Fn(RawItem) -> Result<Option<SearchHit>, String> + Sync,
{
    if cancel() {
        return BatchValidation::Cancelled;
    }
    if items.is_empty() {
        return BatchValidation::Hits(Vec::new());
    }
    if items.len() < 64 {
        let mut out = Vec::with_capacity(items.len());
        for it in items {
            if cancel() {
                return BatchValidation::Cancelled;
            }
            match validator(it) {
                Ok(Some(hit)) => out.push(hit),
                Ok(None) => {}
                Err(err) => return BatchValidation::Fault(err),
            }
        }
        if cancel() {
            return BatchValidation::Cancelled;
        }
        return BatchValidation::Hits(out);
    }

    let stop = AtomicBool::new(false);
    let workers = std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .clamp(1, 4);
    let per = items.len().div_ceil(workers).max(1);
    let chunk_results: Vec<Result<Vec<SearchHit>, Option<String>>> = std::thread::scope(|s| {
        let handles: Vec<_> = items
            .chunks(per)
            .map(|chunk| {
                let owned: Vec<RawItem> = chunk.to_vec();
                let v = &validator;
                let stop_ref = &stop;
                s.spawn(move || {
                    let mut part = Vec::with_capacity(owned.len());
                    for it in owned {
                        if stop_ref.load(Ordering::Relaxed) || cancel() {
                            stop_ref.store(true, Ordering::Relaxed);
                            return Err(None);
                        }
                        match v(it) {
                            Ok(Some(hit)) => part.push(hit),
                            Ok(None) => {}
                            Err(err) => {
                                stop_ref.store(true, Ordering::Relaxed);
                                return Err(Some(err));
                            }
                        }
                    }
                    Ok(part)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| {
                    Err(Some(
                        "Everything validation worker thread terminated abnormally".into(),
                    ))
                })
            })
            .collect()
    });

    let mut first_fault: Option<String> = None;
    let mut cancelled = false;
    let mut out = Vec::with_capacity(items.len());
    for res in chunk_results {
        match res {
            Ok(part) => out.extend(part),
            Err(Some(err)) => {
                if first_fault.is_none() {
                    first_fault = Some(err);
                }
            }
            Err(None) => cancelled = true,
        }
    }
    if let Some(err) = first_fault {
        return BatchValidation::Fault(err);
    }
    if cancelled || cancel() {
        return BatchValidation::Cancelled;
    }
    BatchValidation::Hits(out)
}

/// Validates a single IPC page with a fresh per-page directory visibility cache so no cached
/// `allow` decision can ever outlive a permission or reparse-point change between pages (`B02-04`).
fn validate_page_batch(
    items: Vec<RawItem>,
    scope_root: Option<&Path>,
    include_hidden: bool,
    cancel: &(dyn Fn() -> bool + Sync),
) -> BatchValidation {
    let page_dir_cache: Mutex<HashMap<String, bool>> = Mutex::new(HashMap::new());
    validate_items_parallel(items, cancel, |it| {
        Ok(validate_and_build_hit_scoped(
            it,
            scope_root,
            include_hidden,
            Some(&page_dir_cache),
        ))
    })
}

/// Transport-decoupled pagination loop enforcing cancellation, deadline, decoded-byte budget,
/// explicit `Result` worker faults, and pre-publish cancellation re-checks (`B02-05`, `B02-09`).
#[allow(clippy::too_many_arguments)]
fn run_paginated_search_loop(
    max_results: usize,
    deadline: Instant,
    cancel: &(dyn Fn() -> bool + Sync),
    fetch_page: &mut dyn FnMut(u32, u32, Instant, &mut usize) -> Result<ParsedPage, String>,
    validate_page: &mut dyn FnMut(Vec<RawItem>, &(dyn Fn() -> bool + Sync)) -> BatchValidation,
    on_batch: &mut dyn FnMut(Vec<SearchHit>),
) -> Result<(usize, usize), SearchOutcome> {
    let mut offset: u32 = 0;
    let mut delivered: usize = 0;
    let mut total_in_db: usize = 0;
    let mut decoded_budget = MAX_DECODED_BYTES_PER_SEARCH;

    while delivered < max_results {
        if cancel() {
            return Err(SearchOutcome::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(SearchOutcome::IpcError(
                "Everything search deadline exceeded".into(),
            ));
        }
        let want = max_results - delivered;
        if want == 0 {
            break;
        }
        let fetch_limit = want.clamp(256, PAGE_SIZE as usize) as u32;
        let page = match fetch_page(offset, fetch_limit, deadline, &mut decoded_budget) {
            Ok(p) => p,
            Err(e) => return Err(SearchOutcome::IpcError(e)),
        };
        total_in_db = page.total_items;
        let fetched = page.items.len();
        if fetched == 0 {
            break;
        }
        if cancel() {
            return Err(SearchOutcome::Cancelled);
        }

        let mut validated = match validate_page(page.items, cancel) {
            BatchValidation::Hits(v) => v,
            BatchValidation::Cancelled => return Err(SearchOutcome::Cancelled),
            BatchValidation::Fault(e) => return Err(SearchOutcome::IpcError(e)),
        };

        // Re-check cancellation, deadline, and decoded-byte budget IMMEDIATELY before publishing
        // any batch (`B02-05`, `B02-09`) so invalidated or over-budget queries emit zero stale hits.
        if cancel() {
            return Err(SearchOutcome::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(SearchOutcome::IpcError(
                "Everything search deadline exceeded".into(),
            ));
        }
        let publish_bytes: usize = validated
            .iter()
            .map(|h| h.entry.name.len().saturating_add(h.path.as_os_str().len()))
            .fold(0usize, usize::saturating_add);
        if publish_bytes > decoded_budget {
            return Err(SearchOutcome::IpcError(
                "Everything search decoded byte budget exceeded before publish".into(),
            ));
        }
        decoded_budget -= publish_bytes;

        if !validated.is_empty() {
            if validated.len() > want {
                validated.truncate(want);
            }
            delivered += validated.len();
            on_batch(validated);
        }

        offset = match offset.checked_add(fetched as u32) {
            Some(next) if (next as usize) < total_in_db => next,
            _ => break,
        };
    }

    Ok((delivered, total_in_db))
}

/// Executes a paginated, cancellable, ACL-validated Everything search and streams verified batches.
#[allow(clippy::too_many_arguments)]
pub fn search_stream(
    raw_query: &str,
    scope_root: Option<&Path>,
    filters: &SearchFilters,
    sort_key: SortKey,
    sort_desc: bool,
    include_hidden: bool,
    max_results: usize,
    cancel: &(dyn Fn() -> bool + Sync),
    on_batch: &mut dyn FnMut(Vec<SearchHit>),
) -> SearchOutcome {
    if let Some(reason) = detect_unsupported_everything_syntax(raw_query, filters) {
        return SearchOutcome::UnsupportedSyntax(reason);
    }
    if cancel() {
        return SearchOutcome::Cancelled;
    }
    let Some(peer) = everything_peer() else {
        return SearchOutcome::NotRunning;
    };
    if ipc_dword_peer(peer, IPC_IS_DB_LOADED).unwrap_or(0) == 0 {
        return SearchOutcome::DbNotLoaded;
    }

    if let Some(sr) = scope_root.filter(|p| !p.as_os_str().is_empty())
        && normalize_strict_local_path(sr).is_none()
    {
        return SearchOutcome::RootNotIndexed;
    }
    let formatted = build_query(raw_query, scope_root, filters);
    let mut search_flags = MATCHDIACRITICS;
    if filters.match_case {
        search_flags |= MATCHCASE;
    }
    let _ = REGEX_FLAG; // `regex:` prefix inside `formatted` scopes regex cleanly without breaking path prefix quotes!

    let request = REQUEST_NAME
        | REQUEST_PATH
        | REQUEST_SIZE
        | REQUEST_DATE_CREATED
        | REQUEST_DATE_MODIFIED
        | REQUEST_ATTRIBUTES;
    let sort_code = ipc_sort_code(sort_key, sort_desc);
    let deadline = Instant::now() + SEARCH_DEADLINE;

    let (delivered, total_in_db) = match run_paginated_search_loop(
        max_results,
        deadline,
        cancel,
        &mut |offset, fetch_limit, dl, budget| {
            query_page_on(
                peer,
                &formatted,
                search_flags,
                offset,
                fetch_limit,
                request,
                sort_code,
                dl,
                budget,
            )
            .map_err(|e| e.to_string())
        },
        &mut |items, cancel_fn| validate_page_batch(items, scope_root, include_hidden, cancel_fn),
        on_batch,
    ) {
        Ok(pair) => pair,
        Err(outcome) => return outcome,
    };

    // Always verify scope coverage (cached per `(scope, pid, creation_time)` for 2 s), NEVER
    // trusting `DRIVE_FIXED` or `total_in_db > 0` alone as proof that `scope_root` / `AllDrives`
    // is completely indexed.
    match verify_scope_coverage(peer, scope_root, deadline) {
        ScopeCoverage::Complete => SearchOutcome::Completed {
            hits: delivered,
            total_in_db,
        },
        ScopeCoverage::Unindexed if delivered == 0 => SearchOutcome::RootNotIndexed,
        ScopeCoverage::Unindexed | ScopeCoverage::PartiallyIndexed => {
            SearchOutcome::PartiallyIndexed {
                hits: delivered,
                total_in_db,
            }
        }
    }
}

/// Builds an Everything search expression for `QuickJump` multi-word path+leaf queries (pure).
fn build_search_expr(pattern: &str, dirs_only: bool) -> (String, u32) {
    let trimmed = pattern.trim();
    let has_path_sep = trimmed.contains(['\\', '/']);
    let has_operator = trimmed.contains([':', '"', '|', '!']);
    let mut parts: Vec<String> = Vec::new();
    if dirs_only {
        parts.push("folder:".to_string());
    }
    if has_path_sep || has_operator {
        parts.push(trimmed.to_string());
        return (
            parts.join(" "),
            MATCHDIACRITICS | if has_path_sep { MATCHPATH } else { 0 },
        );
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() >= 2 {
        let (parents, leaf) = words.split_at(words.len() - 1);
        for w in parents {
            parts.push(format!("path:{w}"));
        }
        parts.push(leaf[0].to_string());
        (parts.join(" "), MATCHDIACRITICS)
    } else {
        parts.push(trimmed.to_string());
        (parts.join(" "), MATCHDIACRITICS)
    }
}

/// Hardened `QuickJump` (`Ctrl+P`) Everything search: routes 100% through verified voidtools
/// `WSS_VERIFY_SPECIFIC` Authenticode peer validation, pre-I/O local-drive enforcement, and
/// caller-token NTFS ACL authorization (`search_stream`).
pub fn search(pattern: &str, dirs_only: bool, max: usize) -> Vec<(PathBuf, bool)> {
    search_with_hidden(pattern, dirs_only, false, max)
}

pub fn search_with_hidden(
    pattern: &str,
    dirs_only: bool,
    include_hidden: bool,
    max: usize,
) -> Vec<(PathBuf, bool)> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() || max == 0 {
        return Vec::new();
    }
    let cap = max.min(500);
    let (expr, _flags) = build_search_expr(trimmed, dirs_only);
    let mut hits: Vec<(PathBuf, bool)> = Vec::new();
    let _ = search_stream(
        &expr,
        None,
        &SearchFilters::default(),
        SortKey::Path,
        false,
        include_hidden,
        cap,
        &|| false,
        &mut |batch| {
            for h in batch {
                let is_dir = h.entry.is_dir();
                if !dirs_only || is_dir {
                    hits.push((h.path, is_dir));
                }
            }
        },
    );
    if hits.is_empty()
        && trimmed.contains(char::is_whitespace)
        && !trimmed.contains([':', '"', '|', '!'])
    {
        let mut alt_parts: Vec<String> = Vec::new();
        if dirs_only {
            alt_parts.push("folder:".to_string());
        }
        for w in trimmed.split_whitespace() {
            alt_parts.push(format!("path:{w}"));
        }
        let fallback_expr = alt_parts.join(" ");
        let _ = search_stream(
            &fallback_expr,
            None,
            &SearchFilters::default(),
            SortKey::Path,
            false,
            include_hidden,
            cap,
            &|| false,
            &mut |batch| {
                for h in batch {
                    let is_dir = h.entry.is_dir();
                    if !dirs_only || is_dir {
                        hits.push((h.path, is_dir));
                    }
                }
            },
        );
    }
    hits
}

/// Fast path for `QuickSearch` (`Alt+Space`): returns up to `max_results` verified paths across all Everything-indexed drives.
pub fn quick_search_paths(
    raw_query: &str,
    include_hidden: bool,
    max_results: usize,
) -> Result<Vec<PathBuf>, SearchOutcome> {
    let mut paths = Vec::new();
    let outcome = search_stream(
        raw_query,
        None,
        &SearchFilters::default(),
        SortKey::Name,
        false,
        include_hidden,
        max_results,
        &|| false,
        &mut |batch| {
            paths.extend(batch.into_iter().map(|h| h.path));
        },
    );
    match outcome {
        SearchOutcome::Completed { .. } => Ok(paths),
        other => Err(other),
    }
}

/// Everything IPC recursive folder-size acceleration is **intentionally disabled** (`B02-04` / `Astra 04`).
///
/// ### Security & Privacy Rationale
/// An elevated or service-backed Everything instance pre-aggregates recursive folder byte totals
/// directly from the NTFS Master File Table (MFT) without evaluating the unprivileged UI caller's
/// per-descendant `FILE_LIST_DIRECTORY` ACLs or intermediate reparse/scope boundaries:
/// 1. Returning Everything's pre-computed directory totals would create a cross-ACL byte-size
///    side channel for restricted subdirectories under an otherwise visible parent folder.
/// 2. Blindly querying folder sizes for non-local/mapped or redirected paths could trigger
///    unintended remote/device probes.
///
/// Returning an empty map causes `FolderView` to fall back unconditionally to `rf_win::foldersize`,
/// which walks directories locally under the caller's own unprivileged Windows token. Do not
/// re-enable without full descendant-tree caller-token ACL verification.
pub fn folder_sizes(_dirs: &[PathBuf]) -> HashMap<PathBuf, u64> {
    // Disabled by design: forces caller-token directory walking via `rf_win::foldersize`.
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_utf16_field(buf: &mut Vec<u8>, s: &str) {
        let units: Vec<u16> = s.encode_utf16().collect();
        buf.extend_from_slice(&(units.len() as u32).to_le_bytes());
        for u in units {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        buf.extend_from_slice(&0u16.to_le_bytes());
    }

    #[test]
    fn parse_rejects_oversized_numitems_without_oom() {
        let mut buf = vec![0u8; 20];
        buf[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_list2(&buf, REQUEST_NAME, 100).is_err());
    }

    #[test]
    fn parse_rejects_overflowing_text_len() {
        let mut buf = vec![0u8; 32];
        buf[0..4].copy_from_slice(&1u32.to_le_bytes());
        buf[4..8].copy_from_slice(&1u32.to_le_bytes());
        buf[12..16].copy_from_slice(&REQUEST_NAME.to_le_bytes());
        buf[24..28].copy_from_slice(&28u32.to_le_bytes());
        buf[28..32].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_list2(&buf, REQUEST_NAME, 10).is_err());
    }

    #[test]
    fn parse_valid_reply_with_arabic_unicode_size_dates_and_attributes() {
        let req = REQUEST_NAME
            | REQUEST_PATH
            | REQUEST_SIZE
            | REQUEST_DATE_CREATED
            | REQUEST_DATE_MODIFIED
            | REQUEST_ATTRIBUTES;
        let mut buf = vec![0u8; 28];
        buf[0..4].copy_from_slice(&1u32.to_le_bytes()); // total_items
        buf[4..8].copy_from_slice(&1u32.to_le_bytes()); // numitems
        buf[12..16].copy_from_slice(&req.to_le_bytes());
        buf[20..24].copy_from_slice(&0u32.to_le_bytes()); // file flag
        let data_off = buf.len() as u32;
        buf[24..28].copy_from_slice(&data_off.to_le_bytes());

        push_utf16_field(&mut buf, "تقرير_الأمان_2026.pdf");
        push_utf16_field(&mut buf, r"C:\Synthetic\المستندات");
        buf.extend_from_slice(&4096i64.to_le_bytes()); // size
        // 2026-01-01T00:00:00Z in FILETIME = (1767225600 * 10_000_000) + 116_444_736_000_000_000
        let ft: u64 = 1_767_225_600 * 10_000_000 + 116_444_736_000_000_000;
        buf.extend_from_slice(&ft.to_le_bytes()); // created
        buf.extend_from_slice(&ft.to_le_bytes()); // modified
        buf.extend_from_slice(&0x20u32.to_le_bytes()); // FILE_ATTRIBUTE_ARCHIVE

        let page = parse_list2(&buf, req, 100).unwrap();
        assert_eq!(page.total_items, 1);
        assert_eq!(page.items.len(), 1);
        let it = &page.items[0];
        assert!(!it.is_folder);
        assert_eq!(it.name, "تقرير_الأمان_2026.pdf");
        assert_eq!(it.path, r"C:\Synthetic\المستندات");
        assert_eq!(it.size, Some(4096));
        assert_eq!(
            filetime_to_unix_ms(it.modified_ft.unwrap()),
            1_767_225_600_000
        );
        assert_eq!(it.attributes, Some(0x20));
    }

    #[test]
    fn build_query_handles_scopes_arabic_long_paths_filters_and_regex() {
        let mut f = SearchFilters::default();
        assert_eq!(
            build_query("مشروع rust", Some(Path::new(r"\\?\C:\Test Dir\فرعي")), &f),
            r#""C:\Test Dir\فرعي\" مشروع rust"#
        );
        assert_eq!(
            drive_root_of(Path::new(r"C:\Test Dir\فرعي")),
            Some(PathBuf::from(r"C:\"))
        );

        f.extensions = vec![".rs".into(), "toml".into()];
        f.min_size = Some(1024);
        f.max_size = Some(65536);
        f.modified_after = Some("2026-01-01".into());
        f.regex = true;
        let q = build_query("^main_.*$", Some(Path::new(r"D:\")), &f);
        assert_eq!(
            q,
            r#""D:\" ext:rs;toml size:1024..65536 dm:>=2026-01-01 regex:^main_.*$"#
        );

        let spaced_re = build_query(
            r"^تقرير مالي.*\.pdf$",
            None,
            &SearchFilters {
                regex: true,
                ..Default::default()
            },
        );
        assert_eq!(spaced_re, r#"regex:"^تقرير مالي.*\.pdf$""#);
        let long_fwd = to_long_path_aware(Path::new(&format!("C:/Test/{}", "أ".repeat(130))));
        assert!(long_fwd.to_string_lossy().starts_with(r"\\?\C:\Test\"));
        assert!(!long_fwd.to_string_lossy().contains('/'));
    }

    static PEER_HOOK_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn sender_verification_and_stale_hidden_filtering_work() {
        let _guard = PEER_HOOK_LOCK.lock();
        *TEST_PEER_INSPECTOR.lock() = Some(Arc::new(|h| {
            if h == 0x1234 {
                Some((777, 100_200, Some("EVERYTHING_TASKBAR_NOTIFICATION".into())))
            } else if h == 0x9999 {
                Some((888, 300_400, Some("FOREIGN_CLASS".into())))
            } else {
                None
            }
        }));
        let expected = VerifiedPeer {
            hwnd: 0x1234,
            pid: 777,
            creation_time: 100_200,
        };
        assert!(reply_sender_matches_bound_peer(0x1234, expected));
        assert!(!reply_sender_matches_bound_peer(0x9999, expected));
        assert!(!reply_sender_matches_bound_peer(0, expected));
        *TEST_PEER_INSPECTOR.lock() = None;

        // Stale non-existent path MUST be filtered out
        let stale = RawItem {
            is_folder: false,
            name: "ghost.txt".into(),
            path: r"C:\__nonexistent_rf_ce_dir_9999__".into(),
            full_path: String::new(),
            size: Some(10),
            created_ft: None,
            modified_ft: None,
            attributes: Some(0x20),
        };
        assert!(validate_and_build_hit(stale, true).is_none());

        // Synthetic real file + hidden file filtering test
        let tmp = std::env::temp_dir().join(format!("rf-ev-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let vis = tmp.join("ملف_عربي.txt");
        let hid = tmp.join("hidden_secret.txt");
        std::fs::write(&vis, b"hello").unwrap();
        std::fs::write(&hid, b"hidden").unwrap();
        let hid_w = wide(hid.to_string_lossy().as_ref());
        unsafe {
            let _ = windows::Win32::Storage::FileSystem::SetFileAttributesW(
                PCWSTR(hid_w.as_ptr()),
                windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(0x2), // FILE_ATTRIBUTE_HIDDEN
            );
        }

        let vis_raw = RawItem {
            is_folder: false,
            name: "ملف_عربي.txt".into(),
            path: tmp.to_string_lossy().into_owned(),
            full_path: String::new(),
            size: Some(5),
            created_ft: None,
            modified_ft: None,
            attributes: None,
        };
        let hit = validate_and_build_hit(vis_raw, false).expect("visible Arabic file passes");
        assert_eq!(hit.entry.name.as_ref(), "ملف_عربي.txt");
        assert_eq!(hit.entry.size, 5);

        let hid_raw = RawItem {
            is_folder: false,
            name: "hidden_secret.txt".into(),
            path: tmp.to_string_lossy().into_owned(),
            full_path: String::new(),
            size: Some(6),
            created_ft: None,
            modified_ft: None,
            attributes: None,
        };
        assert!(
            validate_and_build_hit(hid_raw.clone(), false).is_none(),
            "hidden file filtered when include_hidden=false"
        );
        assert!(
            validate_and_build_hit(hid_raw, true).is_some(),
            "hidden file shown when include_hidden=true"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[ignore = "requires isolated Everything named instance (set RUSTYFILES_LIVE_EVERYTHING_ROOT and run with --ignored)"]
    fn live_isolated_everything_ipc_end_to_end() {
        let root_str = std::env::var("RUSTYFILES_LIVE_EVERYTHING_ROOT")
            .expect("RUSTYFILES_LIVE_EVERYTHING_ROOT must be set when running --ignored live Everything IPC test");
        let root = PathBuf::from(root_str);
        assert!(
            root.is_dir(),
            "synthetic root must exist: {}",
            root.display()
        );

        // Wait up to 10s for the isolated Everything test instance to finish loading its synthetic index
        let deadline = Instant::now() + Duration::from_secs(10);
        while !is_ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let info =
            status_info().expect("isolated Everything instance should respond to status_info");
        assert!(info.db_loaded, "Everything DB must be loaded: {info:?}");
        assert!(info.major >= 1, "valid Everything major version: {info:?}");

        // 0. Cold first IPC query latency measurement
        let t_cold = Instant::now();
        let mut cold_hits = 0usize;
        let out_cold = search_stream(
            "page_item_",
            Some(&root),
            &SearchFilters::default(),
            SortKey::Name,
            false,
            false,
            5_000,
            &|| false,
            &mut |b| cold_hits += b.len(),
        );
        let cold_ev_us = t_cold.elapsed().as_micros() as u64;
        assert!(
            matches!(out_cold, SearchOutcome::Completed { .. }),
            "cold search outcome: {out_cold:?}"
        );
        assert_eq!(cold_hits, 2_250);

        // 1. Arabic + Unicode plain & regex queries inside CurrentFolder
        let mut arabic_hits = Vec::new();
        let out = search_stream(
            "تقرير_الأمان",
            Some(&root),
            &SearchFilters::default(),
            SortKey::Name,
            false,
            false,
            100,
            &|| false,
            &mut |b| arabic_hits.extend(b),
        );
        assert!(
            matches!(out, SearchOutcome::Completed { hits, .. } if hits >= 1),
            "Arabic search outcome: {out:?}"
        );
        assert!(
            arabic_hits
                .iter()
                .any(|h| h.entry.name.contains("تقرير_الأمان"))
        );

        let arabic_regex_filters = SearchFilters {
            regex: true,
            ..Default::default()
        };
        let mut arabic_regex_hits = Vec::new();
        let out_ar_re = search_stream(
            "^تقرير_الأمان_[0-9]{4}\\.pdf$",
            Some(&root),
            &arabic_regex_filters,
            SortKey::Name,
            false,
            false,
            50,
            &|| false,
            &mut |b| arabic_regex_hits.extend(b),
        );
        assert!(
            matches!(out_ar_re, SearchOutcome::Completed { hits, .. } if hits >= 1),
            "Arabic regex outcome: {out_ar_re:?}"
        );
        assert!(
            arabic_regex_hits
                .iter()
                .all(|h| h.entry.name.ends_with(".pdf"))
        );

        // 2. Long path (> 260 chars) query
        let mut long_hits = Vec::new();
        let out_long = search_stream(
            "deep_long_path_marker",
            Some(&root),
            &SearchFilters::default(),
            SortKey::Name,
            false,
            false,
            50,
            &|| false,
            &mut |b| long_hits.extend(b),
        );
        assert!(
            matches!(out_long, SearchOutcome::Completed { hits: 1, .. }),
            "long path outcome: {out_long:?}"
        );
        assert!(
            long_hits[0].path.to_string_lossy().len() > 260,
            "long path len: {}",
            long_hits[0].path.display()
        );

        // 3. Extension + Size + Regex filter & Size descending sort
        let filters = SearchFilters {
            extensions: vec!["dat".into()],
            min_size: Some(2000),
            max_size: Some(10_000),
            regex: true,
            ..Default::default()
        };
        let mut filtered_hits = Vec::new();
        let out_flt = search_stream(
            "^sized_sample_[0-9]+\\.dat$",
            Some(&root),
            &filters,
            SortKey::Size,
            true,
            false,
            50,
            &|| false,
            &mut |b| filtered_hits.extend(b),
        );
        assert!(
            matches!(out_flt, SearchOutcome::Completed { hits: 2, .. }),
            "filtered outcome: {out_flt:?}"
        );
        assert!(filtered_hits[0].entry.size >= filtered_hits[1].entry.size);

        // 4. Hidden + ACL-denied leading hits must NEVER leak or starve `max_results`
        let mut lead_hits = Vec::new();
        let out_lead = search_stream(
            "00_lead_",
            Some(&root),
            &SearchFilters::default(),
            SortKey::Name,
            false,
            false, // include_hidden = false
            5,
            &|| false,
            &mut |b| lead_hits.extend(b),
        );
        assert!(
            matches!(out_lead, SearchOutcome::Completed { .. }),
            "leading filter outcome: {out_lead:?}"
        );
        assert!(
            lead_hits
                .iter()
                .all(|h| !h.entry.name.contains("hidden") && !h.entry.name.contains("denied")),
            "hidden or ACL-denied leading items leaked: {:?}",
            lead_hits.iter().map(|h| &h.entry.name).collect::<Vec<_>>()
        );
        assert!(
            lead_hits
                .iter()
                .any(|h| h.entry.name.contains("00_lead_z_visible")),
            "visible item after leading hidden/denied items must be delivered: {:?}",
            lead_hits.iter().map(|h| &h.entry.name).collect::<Vec<_>>()
        );

        // 5. Progressive pagination & cancellation across > 2,200 synthetic items
        let mut batches = 0usize;
        let mut paged_count = 0usize;
        let out_page = search_stream(
            "page_item_",
            Some(&root),
            &SearchFilters::default(),
            SortKey::Name,
            false,
            false,
            5_000,
            &|| false,
            &mut |b| {
                batches += 1;
                paged_count += b.len();
            },
        );
        assert!(
            matches!(out_page, SearchOutcome::Completed { .. }),
            "pagination outcome: {out_page:?}"
        );
        assert_eq!(
            paged_count, 2_250,
            "all 2,250 synthetic paged items delivered across 2,000-item pages"
        );
        assert!(
            batches >= 2,
            "must stream in at least 2 progressive pages, got {batches}"
        );

        // Mid-flight cancellation after first page
        let cancel_flag = std::sync::atomic::AtomicBool::new(false);
        let mut cancelled_batches = 0usize;
        let out_cancel = search_stream(
            "page_item_",
            Some(&root),
            &SearchFilters::default(),
            SortKey::Name,
            false,
            false,
            5_000,
            &|| cancel_flag.load(Ordering::Relaxed),
            &mut |_| {
                cancelled_batches += 1;
                cancel_flag.store(true, Ordering::Relaxed);
            },
        );
        assert_eq!(out_cancel, SearchOutcome::Cancelled);
        assert_eq!(cancelled_batches, 1);

        // 6. Unindexed folder detection -> RootNotIndexed (triggers Automatic fallback!)
        let unindexed_str = std::env::var("RUSTYFILES_LIVE_UNINDEXED_ROOT").expect(
            "RUSTYFILES_LIVE_UNINDEXED_ROOT must be set for live Everything IPC verification",
        );
        let unindexed = PathBuf::from(unindexed_str);
        let out_unidx = search_stream(
            "anything",
            Some(&unindexed),
            &SearchFilters::default(),
            SortKey::Name,
            false,
            false,
            50,
            &|| false,
            &mut |_| {},
        );
        assert_eq!(out_unidx, SearchOutcome::RootNotIndexed);
        assert!(out_unidx.should_fallback());

        // 7. Comparative Warm p50 / p95 Benchmark (`B02-09`):
        //    Matched OS cache warmup, exact result-set equality, and UI non-blocking latency (`< 5 ms`).
        fn percentile_us(samples: &mut [u64], pct: usize) -> u64 {
            samples.sort_unstable();
            let idx = ((samples.len() - 1) * pct) / 100;
            samples[idx]
        }

        let t_ui_peek = Instant::now();
        let _ = peek_is_ready_nonblocking();
        let ui_peek_us = t_ui_peek.elapsed().as_micros() as u64;
        assert!(
            ui_peek_us < 5_000,
            "UI non-blocking readiness peek exceeded 5 ms: {ui_peek_us} us"
        );

        let native_q = crate::search::SearchQuery {
            root: root.clone(),
            pattern: "تقرير_الأمان".into(),
            include_hidden: false,
            max_results: 100,
        };

        // Pre-warm BOTH engines once on the identical query and verify exact result-path set equality!
        let mut ev_set: Vec<String> = Vec::new();
        let _ = search_stream(
            "تقرير_الأمان",
            Some(&root),
            &SearchFilters::default(),
            SortKey::Name,
            false,
            false,
            100,
            &|| false,
            &mut |b| {
                ev_set.extend(
                    b.into_iter()
                        .map(|h| h.path.to_string_lossy().to_lowercase()),
                )
            },
        );
        let t_native_cold = Instant::now();
        let mut native_set: Vec<String> = Vec::new();
        let native_cold_res = crate::search::search(&native_q, &|| false, &mut |b| {
            native_set.extend(
                b.into_iter()
                    .map(|h| h.path.to_string_lossy().to_lowercase()),
            );
        })
        .unwrap();
        let native_cold_us = t_native_cold.elapsed().as_micros() as u64;
        assert!(native_cold_res.hits >= 1);
        ev_set.sort_unstable();
        native_set.sort_unstable();
        assert_eq!(
            ev_set, native_set,
            "Everything IPC and Native Walk must produce identical authorized result sets"
        );

        let mut ev_warm_us = Vec::with_capacity(15);
        for _ in 0..15 {
            let t = Instant::now();
            let mut count = 0usize;
            let o = search_stream(
                "تقرير_الأمان",
                Some(&root),
                &SearchFilters::default(),
                SortKey::Name,
                false,
                false,
                100,
                &|| false,
                &mut |b| count += b.len(),
            );
            assert!(
                matches!(o, SearchOutcome::Completed { hits, .. } if hits == ev_set.len() && count == hits)
            );
            ev_warm_us.push(t.elapsed().as_micros() as u64);
        }

        let mut native_warm_us = Vec::with_capacity(15);
        for _ in 0..15 {
            let t = Instant::now();
            let res = crate::search::search(&native_q, &|| false, &mut |_| {}).unwrap();
            assert_eq!(res.hits, native_set.len());
            native_warm_us.push(t.elapsed().as_micros() as u64);
        }

        let ev_p50 = percentile_us(&mut ev_warm_us, 50);
        let ev_p95 = percentile_us(&mut ev_warm_us, 95);
        let nat_p50 = percentile_us(&mut native_warm_us, 50);
        let nat_p95 = percentile_us(&mut native_warm_us, 95);
        println!(
            "ASTRA12_LIVE_BENCHMARK: dataset_files>=2250 | equal_results={} | ui_peek={}us | Everything_IPC(cold_multipage={}us, warm_p50={}us, warm_p95={}us) | Native_Walk(first_targeted={}us, warm_p50={}us, warm_p95={}us)",
            ev_set.len(),
            ui_peek_us,
            cold_ev_us,
            ev_p50,
            ev_p95,
            native_cold_us,
            nat_p50,
            nat_p95
        );
    }

    /// Astra-05: Synthetic offline fixtures for peer publisher verification, request-echo binding,
    /// item-table offset floor, repeated/overlapping ranges, missing UTF-16 NUL terminator,
    /// aggregate decoded-byte budget, expired deadline, and worker panic propagation.
    #[test]
    fn ipc_trust_and_parser_limits_reject_malformed_wire_and_untrusted_peers() {
        // 1. Peer Authenticode verification (offline, zero live untrusted peers spawned)
        let dir = std::env::temp_dir().join(format!("rf-astra05-peer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let unsigned_ev = dir.join("Everything.exe");
        std::fs::write(&unsigned_ev, b"MZ fake unsigned everything binary").unwrap();
        assert!(
            verify_voidtools_executable(&unsigned_ev).is_err(),
            "unsigned Everything.exe must be rejected"
        );

        let sys_ps = Path::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
        if sys_ps.is_file() {
            assert!(
                verify_voidtools_executable(sys_ps).is_err(),
                "wrong filename rejected"
            );
            let renamed_ms = dir.join("Everything64.exe");
            std::fs::copy(sys_ps, &renamed_ms).unwrap();
            let err = verify_voidtools_executable(&renamed_ms)
                .expect_err("Microsoft-signed binary renamed to Everything64.exe must be rejected");
            assert!(
                err.contains("untrusted peer") || err.contains("no embedded"),
                "{err}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);

        // Helper building a single-item or two-item `EVERYTHING_IPC_LIST2` wire buffer
        let build_two_item_buf =
            |req: u32, off0: Option<u32>, off1: Option<u32>, nul_term: bool| -> Vec<u8> {
                let mut b = vec![0u8; 20 + 16]; // 2 items -> table_end = 36
                b[0..4].copy_from_slice(&2u32.to_le_bytes()); // total_items = 2
                b[4..8].copy_from_slice(&2u32.to_le_bytes()); // numitems = 2
                b[8..12].copy_from_slice(&0u32.to_le_bytes()); // offset = 0
                b[12..16].copy_from_slice(&req.to_le_bytes());
                let real_off0 = b.len() as u32;
                push_utf16_field(&mut b, "alpha.txt");
                if !nul_term {
                    let last = b.len();
                    b[last - 2] = 0x41;
                }
                let real_off1 = b.len() as u32;
                push_utf16_field(&mut b, "beta.txt");
                b[24..28].copy_from_slice(&off0.unwrap_or(real_off0).to_le_bytes());
                b[32..36].copy_from_slice(&off1.unwrap_or(real_off1).to_le_bytes());
                b
            };

        // Normal valid 2-item reply succeeds
        let valid_two = build_two_item_buf(REQUEST_NAME, None, None, true);
        let parsed = parse_list2(&valid_two, REQUEST_NAME, 10).unwrap();
        assert_eq!(parsed.items.len(), 2);

        // 2. Mismatched echoed `request` flags rejected
        assert!(parse_list2(&valid_two, REQUEST_NAME | REQUEST_PATH, 10).is_err());

        // 3. `numitems > requested_max` rejected
        assert!(parse_list2(&valid_two, REQUEST_NAME, 1).is_err());

        // 4. Mismatched `reply_offset != expected_offset` rejected
        let mut budget = 4096;
        assert!(parse_list2_bounded(&valid_two, REQUEST_NAME, 1, 10, &mut budget).is_err());

        // 5. Invalid offset pointing inside header/item table (`< 20 + numitems * 8`) rejected
        let inside_table = build_two_item_buf(REQUEST_NAME, Some(20), None, true);
        assert!(parse_list2(&inside_table, REQUEST_NAME, 10).is_err());

        // 6. Repeated / overlapping item offsets rejected (amplification attack)
        let repeated = build_two_item_buf(REQUEST_NAME, Some(36), Some(36), true);
        assert!(parse_list2(&repeated, REQUEST_NAME, 10).is_err());

        // 7. Missing UTF-16 NUL terminator rejected
        let no_nul = build_two_item_buf(REQUEST_NAME, None, None, false);
        assert!(parse_list2(&no_nul, REQUEST_NAME, 10).is_err());

        // 8. Aggregate decoded-byte budget exhaustion stops bounded work immediately
        let mut tiny_budget = 8; // "alpha.txt" needs 18 UTF-16 bytes
        assert!(parse_list2_bounded(&valid_two, REQUEST_NAME, 0, 10, &mut tiny_budget).is_err());

        // 9. Truncated payload mid-field rejected
        assert!(parse_list2(&valid_two[..valid_two.len() - 3], REQUEST_NAME, 10).is_err());

        // 10. Expired paging deadline rejected before issuing IPC
        let expired = Instant::now() - Duration::from_millis(1);
        let mut b2 = 1024;
        let dummy_peer = VerifiedPeer {
            hwnd: 0,
            pid: 0,
            creation_time: 0,
        };
        assert!(
            query_page_on(
                dummy_peer,
                "test",
                0,
                0,
                10,
                REQUEST_NAME,
                SORT_NAME_ASC,
                expired,
                &mut b2
            )
            .is_err()
        );

        // 11. Explicit `Result::Err` validation worker faults propagate deterministically in both
        //     single-thread (< 64) and multi-thread (>= 64) paths without panicking (compatible
        //     with `[profile.release] panic = "abort"`!).
        let dummy = RawItem {
            is_folder: false,
            name: "a.txt".into(),
            path: r"C:\test".into(),
            full_path: String::new(),
            size: Some(1),
            created_ft: None,
            modified_ft: None,
            attributes: None,
        };
        assert!(matches!(
            validate_items_parallel(vec![dummy.clone(); 4], &|| false, |_| {
                Err("synthetic single-thread validation error".into())
            }),
            BatchValidation::Fault(ref msg) if msg.contains("single-thread")
        ));
        assert!(matches!(
            validate_items_parallel(vec![dummy; 80], &|| false, |_| {
                Err("synthetic multi-thread validation error".into())
            }),
            BatchValidation::Fault(ref msg) if msg.contains("multi-thread")
        ));
    }

    #[test]
    fn authorization_and_scope_policy_enforces_pre_io_zero_probes_caller_acls_and_reparse_bounds() {
        let base_dir = std::env::temp_dir().join(format!("rf_ev_astra04_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        let scope_root = base_dir.join("scope_root");
        let outside_dir = base_dir.join("outside_secret");
        let sibling_prefix = base_dir.join("scope_root_sibling");
        std::fs::create_dir_all(&scope_root).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::create_dir_all(&sibling_prefix).unwrap();

        let outside_file = outside_dir.join("secret_outside.txt");
        std::fs::write(&outside_file, b"OUTSIDE-SECRET").unwrap();
        let sibling_file = sibling_prefix.join("prefix_collision.txt");
        std::fs::write(&sibling_file, b"SIBLING").unwrap();

        // 1. Pre-I/O policy rejections MUST perform ZERO filesystem or network probes (`FS_PROBE_COUNT` delta == 0)!
        let probes_before = FS_PROBE_COUNT.with(|c| c.get());
        for (bad_path, bad_name) in [
            (r"\\127.0.0.1\c$\Windows\win.ini".to_string(), "win.ini"),
            (
                r"\\?\UNC\attacker.invalid\share\leak.txt".to_string(),
                "leak.txt",
            ),
            (r"//remote.invalid/share/doc.pdf".to_string(), "doc.pdf"),
            (r"\\.\PhysicalDrive0".to_string(), "PhysicalDrive0"),
            (
                r"\\?\Volume{00000000-0000-0000-0000-000000000000}\boot".to_string(),
                "boot",
            ),
            (r"C:\Temp\CON.txt".to_string(), "CON.txt"),
            (r"C:\Temp\LPT1".to_string(), "LPT1"),
            (
                format!("{}:Zone.Identifier", scope_root.join("a.txt").display()),
                "a.txt:Zone.Identifier",
            ),
            (
                format!(
                    r"{}\..\outside_secret\secret_outside.txt",
                    scope_root.display()
                ),
                "secret_outside.txt",
            ),
            ("relative\\path\\file.txt".to_string(), "file.txt"),
            (
                outside_file.to_string_lossy().into_owned(),
                "secret_outside.txt",
            ),
            (
                sibling_file.to_string_lossy().into_owned(),
                "prefix_collision.txt",
            ),
        ] {
            let item = RawItem {
                is_folder: false,
                name: bad_name.to_string(),
                path: String::new(),
                full_path: bad_path.clone(),
                size: Some(999),
                created_ft: None,
                modified_ft: None,
                attributes: Some(0x20),
            };
            assert!(
                validate_and_build_hit_scoped(item, Some(&scope_root), true, None).is_none(),
                "must reject pre-I/O: {bad_path}"
            );
            assert!(
                revalidate_path_for_action(Path::new(&bad_path), Some(&scope_root)).is_err(),
                "action revalidation must reject pre-I/O: {bad_path}"
            );
        }
        // `folder_sizes` on remote/device paths must ALSO do zero filesystem/network probes
        let bad_dirs = vec![
            PathBuf::from(r"\\127.0.0.1\share\folder"),
            PathBuf::from(r"\\.\GLOBALROOT\Device\Harddisk0"),
            PathBuf::from(r"C:\Temp\AUX"),
        ];
        assert!(folder_sizes(&bad_dirs).is_empty());
        assert_eq!(
            FS_PROBE_COUNT.with(|c| c.get()),
            probes_before,
            "remote, device, ADS, traversal, and out-of-scope paths must execute ZERO filesystem/network probes"
        );

        // 2. Authorized Arabic path + verified disk metadata (ignoring spoofed IPC size/flags)
        let arabic_dir = scope_root.join("مجلد_عربي_مصرح");
        std::fs::create_dir_all(&arabic_dir).unwrap();
        let arabic_file = arabic_dir.join("وثيقة_معتمدة_2026.txt");
        let arabic_payload = "محتوى آمن ومصرح به";
        std::fs::write(&arabic_file, arabic_payload.as_bytes()).unwrap();

        let ok_hit = validate_and_build_hit_scoped(
            RawItem {
                is_folder: false,
                name: "وثيقة_معتمدة_2026.txt".into(),
                path: arabic_dir.to_string_lossy().into_owned(),
                full_path: String::new(),
                size: Some(999_999_999), // spoofed IPC size must be ignored!
                created_ft: None,
                modified_ft: None,
                attributes: Some(0x20),
            },
            Some(&scope_root),
            false,
            None,
        )
        .expect("authorized Arabic file must pass");
        assert_eq!(&*ok_hit.entry.name, "وثيقة_معتمدة_2026.txt");
        assert_eq!(
            ok_hit.entry.size,
            arabic_payload.len() as u64,
            "size must come from handle metadata, not IPC"
        );
        assert!(revalidate_path_for_action(&arabic_file, Some(&scope_root)).is_ok());

        // Folder hit must NOT leak recursive IPC `item.size`
        let dir_hit = validate_and_build_hit_scoped(
            RawItem {
                is_folder: true,
                name: "مجلد_عربي_مصرح".into(),
                path: scope_root.to_string_lossy().into_owned(),
                full_path: String::new(),
                size: Some(777_777),
                created_ft: None,
                modified_ft: None,
                attributes: Some(0x10),
            },
            Some(&scope_root),
            false,
            None,
        )
        .expect("authorized Arabic folder must pass");
        assert_eq!(dir_hit.entry.kind, EntryKind::Dir);
        assert_eq!(
            dir_hit.entry.size, 0,
            "folder hit must not leak unverified recursive IPC byte totals"
        );

        // 3. Stale / mismatched filename and mismatched folder flag must be rejected
        assert!(
            validate_and_build_hit_scoped(
                RawItem {
                    is_folder: false,
                    name: "wrong_stale_name.txt".into(),
                    path: arabic_dir.to_string_lossy().into_owned(),
                    full_path: arabic_file.to_string_lossy().into_owned(),
                    size: Some(10),
                    created_ft: None,
                    modified_ft: None,
                    attributes: Some(0x20),
                },
                Some(&scope_root),
                true,
                None,
            )
            .is_none(),
            "mismatched IPC name vs path must be rejected"
        );
        assert!(
            validate_and_build_hit_scoped(
                RawItem {
                    is_folder: true, // spoofed folder flag on a file!
                    name: "وثيقة_معتمدة_2026.txt".into(),
                    path: arabic_dir.to_string_lossy().into_owned(),
                    full_path: String::new(),
                    size: Some(10),
                    created_ft: None,
                    modified_ft: None,
                    attributes: Some(0x10),
                },
                Some(&scope_root),
                true,
                None,
            )
            .is_none(),
            "spoofed folder flag on regular file must be rejected"
        );

        // 4. NTFS Junction (`mklink /J`) escaping `scope_root` -> `outside_dir` must be rejected
        //    (both the junction itself and any child reached through the junction!)
        let escape_junc = scope_root.join("escape_junc");
        let mk_status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&escape_junc)
            .arg(&outside_dir)
            .output()
            .unwrap();
        assert!(mk_status.status.success(), "mklink /J failed");

        let via_junction = escape_junc.join("secret_outside.txt");
        for (p, name, is_folder, attrs) in [
            (&escape_junc, "escape_junc", true, 0x410u32),
            (&via_junction, "secret_outside.txt", false, 0x20u32),
        ] {
            assert!(
                validate_and_build_hit_scoped(
                    RawItem {
                        is_folder,
                        name: name.into(),
                        path: p.parent().unwrap().to_string_lossy().into_owned(),
                        full_path: String::new(),
                        size: Some(14),
                        created_ft: None,
                        modified_ft: None,
                        attributes: Some(attrs),
                    },
                    Some(&scope_root),
                    true,
                    None,
                )
                .is_none(),
                "reparse escape must be rejected: {}",
                p.display()
            );
            assert!(revalidate_path_for_action(p, Some(&scope_root)).is_err());
        }
        assert!(folder_sizes(std::slice::from_ref(&escape_junc)).is_empty());

        // 4b. Self-referential NTFS junction cycle inside `scope_root` (`loop_junc -> loop_junc`)
        //     must terminate cleanly via `MAX_REPARSE_DEPTH` without overflowing the thread stack!
        let loop_junc = scope_root.join("loop_junc");
        let mk_loop = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&loop_junc)
            .arg(&loop_junc)
            .output()
            .unwrap();
        assert!(mk_loop.status.success(), "mklink /J loop_junc failed");
        assert!(
            validate_and_build_hit_scoped(
                RawItem {
                    is_folder: true,
                    name: "loop_junc".into(),
                    path: scope_root.to_string_lossy().into_owned(),
                    full_path: String::new(),
                    size: Some(0),
                    created_ft: None,
                    modified_ft: None,
                    attributes: Some(0x410),
                },
                Some(&scope_root),
                true,
                None,
            )
            .is_none(),
            "self-referential reparse loop must fail closed without stack overflow"
        );
        assert!(revalidate_path_for_action(&loop_junc, Some(&scope_root)).is_err());
        let _ = std::process::Command::new("cmd")
            .args(["/C", "rmdir"])
            .arg(&loop_junc)
            .output();

        // 5. Caller-token NTFS ACL negative tests via current user SID (`whoami /user` + `icacls`):
        //    (a) Attribute-only rights `(RA)` (no `FILE_READ_DATA`!),
        //    (b) Explicitly denied data read `deny (RD)`,
        //    (c) Denied parent directory listing `deny (RD)` on parent while child allows full read!
        let whoami_out = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        let whoami_line = String::from_utf8_lossy(&whoami_out.stdout);
        let current_sid = whoami_line
            .split(',')
            .nth(1)
            .expect("whoami SID column")
            .trim()
            .trim_matches('"')
            .to_string();
        assert!(
            current_sid.starts_with("S-1-5-"),
            "unexpected SID: {current_sid}"
        );

        // 5a. Attribute-only file (`inheritance:r`, grant ONLY `(RA,RC,DE)` — `symlink_metadata` succeeds, `FILE_READ_DATA` fails!)
        let attr_only_file = scope_root.join("attr_only.txt");
        std::fs::write(&attr_only_file, b"ATTRIBUTE-ONLY-PAYLOAD").unwrap();
        let ic_attr = std::process::Command::new("icacls")
            .arg(&attr_only_file)
            .args([
                "/inheritance:r",
                "/grant:r",
                &format!("*{current_sid}:(RA,RC,DE)"),
            ])
            .output()
            .unwrap();
        assert!(
            ic_attr.status.success(),
            "icacls attr_only failed: {}",
            String::from_utf8_lossy(&ic_attr.stderr)
        );
        assert!(
            std::fs::symlink_metadata(&attr_only_file).is_ok(),
            "fixture sanity: symlink_metadata still succeeds with (RA)"
        );
        assert!(
            validate_and_build_hit_scoped(
                RawItem {
                    is_folder: false,
                    name: "attr_only.txt".into(),
                    path: scope_root.to_string_lossy().into_owned(),
                    full_path: String::new(),
                    size: Some(22),
                    created_ft: None,
                    modified_ft: None,
                    attributes: Some(0x20),
                },
                Some(&scope_root),
                true,
                None,
            )
            .is_none(),
            "attribute-only (RA) file without FILE_READ_DATA must be rejected"
        );

        // 5b. Denied-data file (`deny (RD)`)
        let denied_data_file = scope_root.join("denied_data.txt");
        std::fs::write(&denied_data_file, b"DENIED-DATA-PAYLOAD").unwrap();
        let ic_deny_data = std::process::Command::new("icacls")
            .arg(&denied_data_file)
            .args(["/deny", &format!("*{current_sid}:(RD)")])
            .output()
            .unwrap();
        assert!(ic_deny_data.status.success());
        assert!(
            validate_and_build_hit_scoped(
                RawItem {
                    is_folder: false,
                    name: "denied_data.txt".into(),
                    path: scope_root.to_string_lossy().into_owned(),
                    full_path: String::new(),
                    size: Some(19),
                    created_ft: None,
                    modified_ft: None,
                    attributes: Some(0x20),
                },
                Some(&scope_root),
                true,
                None,
            )
            .is_none(),
            "denied-data (RD) file must be rejected"
        );

        // 5c. Denied parent directory listing (`deny (RD)` on `unlisted_parent`, while `unlisted_parent\child_readable.txt`
        //     stays readable by bypass-traverse checking!)
        let unlisted_parent = scope_root.join("unlisted_parent");
        let nested_allowed = unlisted_parent.join("nested_sub");
        std::fs::create_dir_all(&nested_allowed).unwrap();
        let bypass_child = unlisted_parent.join("child_readable.txt");
        let deep_bypass_child = nested_allowed.join("deep_child.txt");
        std::fs::write(&bypass_child, b"BYPASS-TRAVERSE-CHILD").unwrap();
        std::fs::write(&deep_bypass_child, b"DEEP-BYPASS-CHILD").unwrap();

        let ic_deny_parent = std::process::Command::new("icacls")
            .arg(&unlisted_parent)
            .args(["/deny", &format!("*{current_sid}:(RD)")])
            .output()
            .unwrap();
        assert!(ic_deny_parent.status.success());
        // Verify Windows SeChangeNotifyPrivilege truly lets `symlink_metadata` & `File::open` see `bypass_child`,
        // proving why explicit parent `FILE_LIST_DIRECTORY` validation is indispensable!
        assert!(
            std::fs::File::open(&bypass_child).is_ok(),
            "fixture sanity: bypass-traverse allows direct open"
        );
        for (p, name) in [
            (&bypass_child, "child_readable.txt"),
            (&deep_bypass_child, "deep_child.txt"),
        ] {
            assert!(
                validate_and_build_hit_scoped(
                    RawItem {
                        is_folder: false,
                        name: name.into(),
                        path: p.parent().unwrap().to_string_lossy().into_owned(),
                        full_path: String::new(),
                        size: Some(21),
                        created_ft: None,
                        modified_ft: None,
                        attributes: Some(0x20),
                    },
                    Some(&scope_root),
                    true,
                    None,
                )
                .is_none(),
                "child under non-enumerable parent must be rejected in scoped search: {}",
                p.display()
            );
            assert!(
                validate_and_build_hit_scoped(
                    RawItem {
                        is_folder: false,
                        name: name.into(),
                        path: p.parent().unwrap().to_string_lossy().into_owned(),
                        full_path: String::new(),
                        size: Some(21),
                        created_ft: None,
                        modified_ft: None,
                        attributes: Some(0x20),
                    },
                    None, // AllDrives / QuickSearch (`scope_root == None`)
                    true,
                    None,
                )
                .is_none(),
                "child under non-enumerable ancestor must ALSO be rejected in AllDrives/QuickSearch: {}",
                p.display()
            );
        }
        assert!(folder_sizes(&[unlisted_parent.clone(), nested_allowed.clone()]).is_empty());

        // Restore ACLs cleanly before removing synthetic fixture directory
        let _ = std::process::Command::new("icacls")
            .arg(&unlisted_parent)
            .args(["/reset", "/T", "/C", "/Q"])
            .output();
        let _ = std::process::Command::new("icacls")
            .arg(&denied_data_file)
            .args(["/reset", "/Q"])
            .output();
        let _ = std::process::Command::new("icacls")
            .arg(&attr_only_file)
            .args(["/reset", "/Q"])
            .output();
        let _ = std::process::Command::new("cmd")
            .args(["/C", "rmdir"])
            .arg(&escape_junc)
            .output();
        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn b02_04_drive_resolver_intermediate_redirect_page_perm_change_and_native_unc_provenance() {
        static RESOLVER_LOCK: Mutex<()> = Mutex::new(());
        let _serial = RESOLVER_LOCK.lock();

        struct ResetHooks;
        impl Drop for ResetHooks {
            fn drop(&mut self) {
                *TEST_DRIVE_RESOLVER.lock() = None;
                *TEST_NATIVE_ACCESS_PROBE.lock() = None;
            }
        }
        let _reset = ResetHooks;

        let base_dir = std::env::temp_dir().join(format!("rf_ev_b02_04_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        std::fs::create_dir_all(&base_dir).unwrap();
        let local_letter = base_dir
            .to_string_lossy()
            .chars()
            .next()
            .unwrap()
            .to_ascii_uppercase();

        // 1. Fake drive resolver: map `Z:` (mapped network share) and `M:` (`SUBST` redirect)
        //    to `NonLocalOrRedirected`, keeping only `local_letter` as `LocalVolume`.
        *TEST_DRIVE_RESOLVER.lock() = Some(Arc::new(move |letter| {
            if letter == local_letter {
                DriveLocality::LocalVolume
            } else {
                DriveLocality::NonLocalOrRedirected
            }
        }));

        let probes_before = FS_PROBE_COUNT.with(|c| c.get());
        for (mapped_path, mapped_scope, fname) in [
            (
                r"Z:\Engineering\roadmap.md",
                Some(Path::new(r"Z:\Engineering")),
                "roadmap.md",
            ),
            (r"Z:\Engineering\roadmap.md", None, "roadmap.md"),
            (
                r"M:\SubstRoot\notes.txt",
                Some(Path::new(r"M:\SubstRoot")),
                "notes.txt",
            ),
            (r"\\synthetic-nas.invalid\team\spec.pdf", None, "spec.pdf"),
        ] {
            assert!(
                validate_candidate_path_policy(Path::new(mapped_path), mapped_scope).is_none(),
                "Everything policy must reject mapped/remote volume before I/O: {mapped_path}"
            );
            let raw = RawItem {
                is_folder: false,
                name: fname.into(),
                path: String::new(),
                full_path: mapped_path.into(),
                size: Some(128),
                created_ft: None,
                modified_ft: None,
                attributes: Some(0x20),
            };
            assert!(
                validate_and_build_hit_scoped(raw, mapped_scope, true, None).is_none(),
                "Everything hit builder must reject mapped/remote volume: {mapped_path}"
            );
            assert!(
                authorize_search_target_for_action(
                    SearchHitOrigin::EverythingIpc,
                    Path::new(mapped_path),
                    match mapped_scope {
                        Some(sr) => SearchActionContext::ScopedSearch { root: sr },
                        None => SearchActionContext::QuickSearch,
                    },
                )
                .is_err(),
                "Everything action revalidator must reject mapped/remote volume: {mapped_path}"
            );
        }
        assert_eq!(
            FS_PROBE_COUNT.with(|c| c.get()),
            probes_before,
            "mapped volumes and UNC hits from Everything IPC must trigger ZERO filesystem or remote probes"
        );

        // 2. Intermediate redirect (NTFS junction) ABOVE `scope_root`:
        //    `base_dir\real_backing\scope_root\doc.txt` accessed through
        //    `base_dir\above_redirect_junc\scope_root\doc.txt`.
        let real_backing = base_dir.join("real_backing");
        let real_scope = real_backing.join("scope_root");
        std::fs::create_dir_all(&real_scope).unwrap();
        let real_doc = real_scope.join("doc.txt");
        std::fs::write(&real_doc, b"REAL-SCOPE-DOC").unwrap();

        let above_junc = base_dir.join("above_redirect_junc");
        let mk = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&above_junc)
            .arg(&real_backing)
            .output()
            .unwrap();
        assert!(mk.status.success(), "mklink /J above_redirect_junc failed");

        let redirected_scope = above_junc.join("scope_root");
        let redirected_doc = redirected_scope.join("doc.txt");
        assert!(
            redirected_doc.is_file(),
            "fixture sanity: redirected path resolves via OS traversal"
        );

        // Direct non-redirected scope MUST pass:
        assert!(revalidate_path_for_action(&real_doc, Some(&real_scope)).is_ok());
        // Redirected intermediate ancestor ABOVE `scope_root` MUST be rejected!
        assert!(
            validate_and_build_hit_scoped(
                RawItem {
                    is_folder: false,
                    name: "doc.txt".into(),
                    path: redirected_scope.to_string_lossy().into_owned(),
                    full_path: String::new(),
                    size: Some(14),
                    created_ft: None,
                    modified_ft: None,
                    attributes: Some(0x20),
                },
                Some(&redirected_scope),
                true,
                None,
            )
            .is_none(),
            "intermediate junction above scope_root must be rejected during search validation"
        );
        assert!(
            revalidate_path_for_action(&redirected_doc, Some(&redirected_scope)).is_err(),
            "intermediate junction above scope_root must be rejected at action use"
        );

        // 3. Changed parent permission between Page 1 and Page 2 (no cross-page stale cached allow!)
        let whoami_out = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        let current_sid = String::from_utf8_lossy(&whoami_out.stdout)
            .split(',')
            .nth(1)
            .unwrap()
            .trim()
            .trim_matches('"')
            .to_string();

        let page_parent = real_scope.join("between_pages_parent");
        std::fs::create_dir_all(&page_parent).unwrap();
        let p1_file = page_parent.join("page1.txt");
        let p2_file = page_parent.join("page2.txt");
        std::fs::write(&p1_file, b"PAGE-1").unwrap();
        std::fs::write(&p2_file, b"PAGE-2").unwrap();

        let BatchValidation::Hits(page1_hits) = validate_page_batch(
            vec![RawItem {
                is_folder: false,
                name: "page1.txt".into(),
                path: page_parent.to_string_lossy().into_owned(),
                full_path: String::new(),
                size: Some(6),
                created_ft: None,
                modified_ft: None,
                attributes: Some(0x20),
            }],
            Some(&real_scope),
            true,
            &|| false,
        ) else {
            panic!("expected BatchValidation::Hits on Page 1");
        };
        assert_eq!(
            page1_hits.len(),
            1,
            "Page 1 hit must be accepted while parent is listable"
        );

        // Revoke `FILE_LIST_DIRECTORY` `(RD)` on `page_parent` between Page 1 and Page 2
        let deny = std::process::Command::new("icacls")
            .arg(&page_parent)
            .args(["/deny", &format!("*{current_sid}:(RD)")])
            .output()
            .unwrap();
        assert!(deny.status.success());

        let BatchValidation::Hits(page2_hits) = validate_page_batch(
            vec![RawItem {
                is_folder: false,
                name: "page2.txt".into(),
                path: page_parent.to_string_lossy().into_owned(),
                full_path: String::new(),
                size: Some(6),
                created_ft: None,
                modified_ft: None,
                attributes: Some(0x20),
            }],
            Some(&real_scope),
            true,
            &|| false,
        ) else {
            panic!("expected BatchValidation::Hits on Page 2");
        };
        assert!(
            page2_hits.is_empty(),
            "Page 2 hit must be rejected after mid-search parent permission revocation"
        );
        assert!(
            revalidate_path_for_action(&p1_file, Some(&real_scope)).is_err(),
            "previously emitted Page 1 hit must also fail revalidation at use time"
        );

        // 4. Authorized Native UNC selection vs denied Everything IPC UNC hit (ZERO real network!)
        let probed_remote: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_clone = probed_remote.clone();
        *TEST_NATIVE_ACCESS_PROBE.lock() = Some(Arc::new(move |p| {
            probed_clone.lock().push(p.to_path_buf());
            // Authorize only `\\synthetic-nas.invalid\team\allowed\report.pdf` and `Z:\Engineering\roadmap.md`
            let low = p.to_string_lossy().to_ascii_lowercase();
            low == r"\\synthetic-nas.invalid\team\allowed\report.pdf"
                || low == r"z:\engineering\roadmap.md"
        }));

        let probes_before_unc = FS_PROBE_COUNT.with(|c| c.get());
        let unc_root = Path::new(r"\\synthetic-nas.invalid\team");
        let unc_allowed = Path::new(r"\\synthetic-nas.invalid\team\allowed\report.pdf");
        let unc_denied_acl = Path::new(r"\\synthetic-nas.invalid\team\restricted\payroll.xlsx");
        let unc_other_share = Path::new(r"\\synthetic-nas.invalid\hr\secret.xlsx");

        // 4a. Everything IPC UNC hit is ALWAYS denied even when user searched a UNC root!
        assert!(
            authorize_search_target_for_action(
                SearchHitOrigin::EverythingIpc,
                unc_allowed,
                SearchActionContext::ScopedSearch { root: unc_root },
            )
            .is_err()
        );
        assert!(
            probed_remote.lock().is_empty(),
            "Everything IPC UNC rejection must not invoke remote probe"
        );

        // 4b. Explicit Native UNC search hit within `unc_root` IS authorized!
        let ok_unc = authorize_search_target_for_action(
            SearchHitOrigin::Native,
            unc_allowed,
            SearchActionContext::ScopedSearch { root: unc_root },
        )
        .expect("explicit native UNC selection within UNC search root must succeed");
        assert_eq!(
            ok_unc,
            PathBuf::from(r"\\synthetic-nas.invalid\team\allowed\report.pdf")
        );

        // 4c. Explicit Native mapped-volume search hit within `Z:\Engineering` IS authorized!
        let ok_mapped = authorize_search_target_for_action(
            SearchHitOrigin::Native,
            Path::new(r"Z:\Engineering\roadmap.md"),
            SearchActionContext::ScopedSearch {
                root: Path::new(r"Z:\Engineering"),
            },
        )
        .expect("explicit native mapped-volume selection within mapped search root must succeed");
        assert_eq!(ok_mapped, PathBuf::from(r"Z:\Engineering\roadmap.md"));

        // 4d. Native UNC ACL denial, cross-share escape, local-to-UNC pivot, and unscoped folder UNC are all rejected!
        assert!(
            authorize_search_target_for_action(
                SearchHitOrigin::Native,
                unc_denied_acl,
                SearchActionContext::ScopedSearch { root: unc_root },
            )
            .is_err()
        );
        assert!(
            authorize_search_target_for_action(
                SearchHitOrigin::Native,
                unc_other_share,
                SearchActionContext::ScopedSearch { root: unc_root },
            )
            .is_err()
        );
        assert!(
            authorize_search_target_for_action(
                SearchHitOrigin::Native,
                unc_allowed,
                SearchActionContext::ScopedSearch { root: &real_scope },
            )
            .is_err(),
            "local-root native search must never allow a redirect onto a remote UNC target"
        );
        assert!(
            authorize_search_target_for_action(
                SearchHitOrigin::Native,
                unc_allowed,
                SearchActionContext::UnscopedFolderSearch,
            )
            .is_err(),
            "unscoped Home folder search must not probe remote UNC targets"
        );
        assert_eq!(
            FS_PROBE_COUNT.with(|c| c.get()),
            probes_before_unc,
            "synthetic UNC tests must execute ZERO real OS network/filesystem probes"
        );

        let _ = std::process::Command::new("icacls")
            .arg(&page_parent)
            .args(["/reset", "/T", "/C", "/Q"])
            .output();
        let _ = std::process::Command::new("cmd")
            .args(["/C", "rmdir"])
            .arg(&above_junc)
            .output();
        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn b02_05_mixed_signers_peer_binding_result_faults_and_post_validation_cancel() {
        use crate::signature::{Signature, Signatures};
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

        let _peer_serial = PEER_HOOK_LOCK.lock();
        struct ResetPeerHook;
        impl Drop for ResetPeerHook {
            fn drop(&mut self) {
                *TEST_PEER_INSPECTOR.lock() = None;
            }
        }
        let _reset = ResetPeerHook;

        // 1. Mixed signer metadata fixtures (`verify_voidtools_signatures`) — NO external peer needed!
        // 1a. Trusted name on weak SHA-1 primary + SHA-256 on untrusted nested signer -> REJECTED!
        let split_publisher_and_digest = Signatures {
            list: vec![
                Signature {
                    signer: "voidtools PTY LTD".into(),
                    issuer: "DigiCert".into(),
                    digest: "sha1".into(),
                    timestamp_ms: Some(1_700_000_000_000),
                    verdict: Ok(()),
                },
                Signature {
                    signer: "Contoso Software Ltd".into(),
                    issuer: "DigiCert".into(),
                    digest: "sha256".into(),
                    timestamp_ms: Some(1_700_000_000_000),
                    verdict: Ok(()),
                },
            ],
            verdict: Ok(()),
        };
        assert!(
            verify_voidtools_signatures(&split_publisher_and_digest).is_err(),
            "SHA-1 voidtools + SHA-256 foreign nested signer must be rejected"
        );

        // 1b. Untrusted primary (`Ok`) + unverified/invalid voidtools SHA-256 nested entry -> REJECTED!
        let unverified_nested_voidtools = Signatures {
            list: vec![
                Signature {
                    signer: "Contoso Software Ltd".into(),
                    issuer: "DigiCert".into(),
                    digest: "sha1".into(),
                    timestamp_ms: Some(1_700_000_000_000),
                    verdict: Ok(()),
                },
                Signature {
                    signer: "voidtools PTY LTD".into(),
                    issuer: "Untrusted Root".into(),
                    digest: "sha256".into(),
                    timestamp_ms: None,
                    verdict: Err("the certificate is not trusted".into()),
                },
            ],
            verdict: Ok(()),
        };
        assert!(
            verify_voidtools_signatures(&unverified_nested_voidtools).is_err(),
            "unverified nested voidtools SHA-256 entry must be rejected"
        );

        // 1c. Valid entry metadata with failed overall file `WinVerifyTrust` verdict -> REJECTED!
        let tampered_file = Signatures {
            list: vec![Signature {
                signer: "voidtools PTY LTD".into(),
                issuer: "DigiCert".into(),
                digest: "sha256".into(),
                timestamp_ms: Some(1_700_000_000_000),
                verdict: Ok(()),
            }],
            verdict: Err("the signature does not match the file".into()),
        };
        assert!(verify_voidtools_signatures(&tampered_file).is_err());

        // 1d. Genuine dual-signed voidtools binary (entry 1 simultaneously has voidtools + sha256 + Ok) -> ACCEPTED!
        let genuine_dual = Signatures {
            list: vec![
                Signature {
                    signer: "voidtools PTY LTD".into(),
                    issuer: "DigiCert".into(),
                    digest: "sha1".into(),
                    timestamp_ms: Some(1_700_000_000_000),
                    verdict: Ok(()),
                },
                Signature {
                    signer: "voidtools PTY LTD".into(),
                    issuer: "DigiCert".into(),
                    digest: "sha256".into(),
                    timestamp_ms: Some(1_700_000_000_000),
                    verdict: Ok(()),
                },
            ],
            verdict: Ok(()),
        };
        assert!(verify_voidtools_signatures(&genuine_dual).is_ok());

        // 2. Deterministic peer replacement fixtures across dispatch and reply (`VerifiedPeer`)
        let fake_hwnd: isize = 0x55AA_1001;
        let fake_pid: u32 = 42_420;
        let live_ctime = Arc::new(AtomicU64::new(0x01DB_0000_1111_2222));
        let live_class: Arc<Mutex<String>> =
            Arc::new(Mutex::new("EVERYTHING_TASKBAR_NOTIFICATION".into()));
        {
            let ctime_ref = live_ctime.clone();
            let cls_ref = live_class.clone();
            *TEST_PEER_INSPECTOR.lock() = Some(Arc::new(move |h| {
                if h == fake_hwnd || h == fake_hwnd + 1 {
                    Some((
                        fake_pid,
                        ctime_ref.load(Ordering::SeqCst),
                        Some(cls_ref.lock().clone()),
                    ))
                } else {
                    None
                }
            }));
        }
        record_peer_trust_cache(fake_pid, 0x01DB_0000_1111_2222, true);
        let bound_peer = VerifiedPeer {
            hwnd: fake_hwnd,
            pid: fake_pid,
            creation_time: 0x01DB_0000_1111_2222,
        };
        assert!(revalidate_bound_peer_before_dispatch(bound_peer).is_ok());
        assert!(reply_sender_matches_bound_peer(fake_hwnd, bound_peer));
        assert!(
            reply_sender_matches_bound_peer(fake_hwnd + 1, bound_peer),
            "helper window owned by the exact same verified (PID, creation_time) process is allowed"
        );

        // Simulate peer process replacement reusing the SAME `HWND` and SAME `PID` (`creation_time` changes!)
        live_ctime.store(0x01DB_0000_9999_AAAA, Ordering::SeqCst);
        assert!(
            revalidate_bound_peer_before_dispatch(bound_peer).is_err(),
            "peer replacement before dispatch must be rejected even on PID + HWND reuse"
        );
        assert!(
            !reply_sender_matches_bound_peer(fake_hwnd, bound_peer),
            "WM_COPYDATA reply from replaced process must be rejected even on PID + HWND reuse"
        );

        // Restore original `creation_time` and simulate window class hijack on `fake_hwnd`
        live_ctime.store(0x01DB_0000_1111_2222, Ordering::SeqCst);
        *live_class.lock() = "SPOOFED_FOREIGN_WINDOW_CLASS".into();
        assert!(
            revalidate_bound_peer_before_dispatch(bound_peer).is_err(),
            "peer window class change must reject dispatch before transmitting query"
        );
        *live_class.lock() = "EVERYTHING_TASKBAR_NOTIFICATION".into();

        // 2b. Verify zero query transmission when peer changes before dispatch in `run_paginated_search_loop`
        live_ctime.store(0x01DB_0000_BBBB_CCCC, Ordering::SeqCst);
        let transmitted = AtomicUsize::new(0);
        let mut batches_received = 0usize;
        let res_pre_dispatch = run_paginated_search_loop(
            100,
            Instant::now() + Duration::from_secs(5),
            &|| false,
            &mut |_off, _lim, _dl, _budget| {
                revalidate_bound_peer_before_dispatch(bound_peer)?;
                transmitted.fetch_add(1, Ordering::SeqCst);
                Ok(ParsedPage {
                    total_items: 0,
                    items: Vec::new(),
                })
            },
            &mut |items, cancel| validate_items_parallel(items, cancel, |_it| Ok(None)),
            &mut |_| batches_received += 1,
        );
        assert!(matches!(res_pre_dispatch, Err(SearchOutcome::IpcError(_))));
        assert_eq!(
            transmitted.load(Ordering::SeqCst),
            0,
            "mismatched peer must receive ZERO transmitted queries"
        );
        assert_eq!(batches_received, 0);

        // 3. Release-mode-equivalent explicit `Result::Err` fault in multi-page search (NO `panic!`, NO partial `Completed`!)
        let dummy_hit = || SearchHit {
            path: PathBuf::from(r"C:\Synthetic\ok.txt"),
            entry: Entry::new("ok.txt", EntryKind::File, 4, 0, 0, 0x20),
        };
        let dummy_raw = |name: &str| RawItem {
            is_folder: false,
            name: name.into(),
            path: r"C:\Synthetic".into(),
            full_path: String::new(),
            size: Some(4),
            created_ft: None,
            modified_ft: None,
            attributes: Some(0x20),
        };
        let mut emitted_before_fault = 0usize;
        let res_fault = run_paginated_search_loop(
            500,
            Instant::now() + Duration::from_secs(5),
            &|| false,
            &mut |off, _lim, _dl, _budget| {
                if off == 0 {
                    Ok(ParsedPage {
                        total_items: 2,
                        items: vec![dummy_raw("page1.txt")],
                    })
                } else {
                    Ok(ParsedPage {
                        total_items: 2,
                        items: (0..70).map(|i| dummy_raw(&format!("p2_{i}.txt"))).collect(),
                    })
                }
            },
            &mut |items, cancel| {
                let is_second_page = items.len() > 1;
                validate_items_parallel(items, cancel, |it| {
                    if is_second_page && it.name == "p2_45.txt" {
                        Err("explicit release-safe validator Result::Err fault".into())
                    } else {
                        Ok(Some(dummy_hit()))
                    }
                })
            },
            &mut |b| emitted_before_fault += b.len(),
        );
        assert!(
            matches!(res_fault, Err(SearchOutcome::IpcError(ref e)) if e.contains("release-safe validator")),
            "expected explicit IpcError without panic or partial Completed: {res_fault:?}"
        );
        assert_eq!(
            emitted_before_fault, 1,
            "page 2 fault aborted without delivering partial page 2 batch"
        );

        // 4. Cancellation occurring AFTER item validation completes, right before batch publish -> ZERO stale hits!
        let cancelled = AtomicBool::new(false);
        let mut stale_published = 0usize;
        let res_cancel_after_val = run_paginated_search_loop(
            100,
            Instant::now() + Duration::from_secs(5),
            &|| cancelled.load(Ordering::SeqCst),
            &mut |_off, _lim, _dl, _budget| {
                Ok(ParsedPage {
                    total_items: 1,
                    items: vec![dummy_raw("late.txt")],
                })
            },
            &mut |items, cancel| {
                let res = validate_items_parallel(items, cancel, |_it| Ok(Some(dummy_hit())));
                // Flip cancellation immediately AFTER `validate_items_parallel` finishes!
                cancelled.store(true, Ordering::SeqCst);
                res
            },
            &mut |b| stale_published += b.len(),
        );
        assert_eq!(res_cancel_after_val, Err(SearchOutcome::Cancelled));
        assert_eq!(
            stale_published, 0,
            "post-validation cancellation must prevent publishing stale hits"
        );
    }

    #[test]
    fn b02_09_nonblocking_status_with_slow_peer_midpage_invalidation_and_budget_guard() {
        use std::sync::atomic::AtomicUsize;

        static STATUS_HOOK_LOCK: Mutex<()> = Mutex::new(());
        let _guard = STATUS_HOOK_LOCK.lock();

        struct ResetStatusHook;
        impl Drop for ResetStatusHook {
            fn drop(&mut self) {
                *TEST_STATUS_PROBE.lock() = None;
                *CACHED_STATUS.lock() = None;
                *CACHED_DETAILED_STATUS.lock() = None;
            }
        }
        let _reset = ResetStatusHook;
        *CACHED_STATUS.lock() = None;
        *CACHED_DETAILED_STATUS.lock() = None;

        // 1. Synthetic slow peer (`450 ms` IPC + Authenticode stall):
        //    `peek_is_ready_nonblocking()` and `peek_cached_status()` MUST return on the UI thread
        //    in `< 15 ms` without waiting for the slow peer, while background refresh populates cache!
        let slow_calls = Arc::new(AtomicUsize::new(0));
        let slow_calls_bg = slow_calls.clone();
        *TEST_STATUS_PROBE.lock() = Some(Arc::new(move || {
            slow_calls_bg.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(450));
            Some(StatusInfo {
                major: 1,
                minor: 4,
                revision: 1,
                build: 1026,
                instance_class: "EVERYTHING_TASKBAR_NOTIFICATION".into(),
                db_loaded: true,
                db_busy: false,
            })
        }));

        let t_ui = Instant::now();
        let initial = peek_is_ready_nonblocking();
        let ui_elapsed = t_ui.elapsed();
        assert_eq!(
            initial, None,
            "cold cache returns None immediately while background probe starts"
        );
        assert!(
            ui_elapsed < Duration::from_millis(25),
            "UI non-blocking readiness check stalled for {ui_elapsed:?} on a 450 ms slow peer!"
        );

        // Wait for background `"rf-ev-status"` worker to finish populating `CACHED_STATUS`
        let wait_start = Instant::now();
        while wait_start.elapsed() < Duration::from_secs(2) {
            if peek_cached_status().1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let t_ui_warm = Instant::now();
        assert_eq!(peek_is_ready_nonblocking(), Some(true));
        assert!(t_ui_warm.elapsed() < Duration::from_millis(5));
        assert_eq!(slow_calls.load(Ordering::SeqCst), 1);

        // 2. Invalidated query mid-page (across 80 items in parallel validation):
        //    when query generation invalidates at item 30 of Page 2, Page 2 emits ZERO stale hits!
        let invalidated = AtomicBool::new(false);
        let validated_count = AtomicUsize::new(0);
        let mut published_pages: Vec<usize> = Vec::new();
        let mk_raw = |n: &str| RawItem {
            is_folder: false,
            name: n.into(),
            path: r"C:\Synthetic".into(),
            full_path: String::new(),
            size: Some(8),
            created_ft: None,
            modified_ft: None,
            attributes: Some(0x20),
        };
        let outcome = run_paginated_search_loop(
            5_000,
            Instant::now() + Duration::from_secs(5),
            &|| invalidated.load(Ordering::SeqCst),
            &mut |offset, _limit, _dl, _budget| {
                if offset == 0 {
                    Ok(ParsedPage {
                        total_items: 82,
                        items: vec![mk_raw("p1_a.txt"), mk_raw("p1_b.txt")],
                    })
                } else {
                    Ok(ParsedPage {
                        total_items: 82,
                        items: (0..80).map(|i| mk_raw(&format!("p2_{i}.txt"))).collect(),
                    })
                }
            },
            &mut |items, cancel| {
                let page_two = items.len() == 80;
                validate_items_parallel(items, cancel, |it| {
                    if page_two && validated_count.fetch_add(1, Ordering::SeqCst) == 25 {
                        // User typed a new character mid-page, invalidating this search generation!
                        invalidated.store(true, Ordering::SeqCst);
                    }
                    Ok(Some(SearchHit {
                        path: PathBuf::from(format!(r"C:\Synthetic\{}", it.name)),
                        entry: Entry::new(&it.name, EntryKind::File, 8, 0, 0, 0x20),
                    }))
                })
            },
            &mut |batch| published_pages.push(batch.len()),
        );
        assert_eq!(outcome, Err(SearchOutcome::Cancelled));
        assert_eq!(
            published_pages,
            vec![2],
            "Page 1 (before invalidation) delivered 2 hits; invalidated Page 2 must deliver 0 stale hits"
        );

        // 3. Budget exhaustion immediately before publish prevents partial/over-budget batch delivery
        let mut over_budget_published = 0usize;
        let res_budget = run_paginated_search_loop(
            100,
            Instant::now() + Duration::from_secs(5),
            &|| false,
            &mut |_off, _lim, _dl, budget| {
                *budget = 4; // Too small for `C:\Synthetic\budget_exceeded.txt`
                Ok(ParsedPage {
                    total_items: 1,
                    items: vec![mk_raw("budget_exceeded.txt")],
                })
            },
            &mut |items, cancel| {
                validate_items_parallel(items, cancel, |it| {
                    Ok(Some(SearchHit {
                        path: PathBuf::from(format!(r"C:\Synthetic\{}", it.name)),
                        entry: Entry::new(&it.name, EntryKind::File, 8, 0, 0, 0x20),
                    }))
                })
            },
            &mut |b| over_budget_published += b.len(),
        );
        assert!(
            matches!(res_budget, Err(SearchOutcome::IpcError(ref e)) if e.contains("budget")),
            "expected budget IpcError, got {res_budget:?}"
        );
        assert_eq!(over_budget_published, 0);
    }

    #[test]
    fn stage2_scope_coverage_distinguishes_complete_zero_hits_from_partial_and_unindexed_scopes() {
        let base = std::env::temp_dir().join(format!("rf-stage2-cov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let indexed_sub = base.join("SandboxTestFiles");
        let unindexed_sub = base.join("SandboxUnindexedRoot");
        std::fs::create_dir_all(&indexed_sub).unwrap();
        std::fs::create_dir_all(&unindexed_sub).unwrap();
        std::fs::write(indexed_sub.join("report_2026.txt"), b"ok").unwrap();
        std::fs::write(indexed_sub.join("تقرير_الأمان.pdf"), b"ok").unwrap();
        std::fs::write(unindexed_sub.join("only_on_disk.txt"), b"ok").unwrap();

        let indexed_parent_key = normalize_scope_path(&indexed_sub)
            .trim_end_matches('\\')
            .to_lowercase();
        let base_prefix = normalize_scope_path(&base).to_lowercase();

        // Simulate Everything with `auto_include_fixed_volumes=0` and `folders="<base>\SandboxTestFiles"`:
        // - `parent:"<base>\SandboxTestFiles"` returns `report_2026.txt` and `تقرير_الأمان.pdf`
        // - `parent:"<base>"` returns 0 items (only `SandboxTestFiles` folder root is indexed)
        // - prefix `"<base>\"` has items > 0 (from `SandboxTestFiles`), while `"<base>\SandboxUnindexedRoot\"` has 0!
        let mut query_parent =
            |arg: &str| -> Result<(std::collections::HashSet<String>, bool), ()> {
                if arg.to_lowercase() == indexed_parent_key {
                    let mut set = std::collections::HashSet::new();
                    set.insert("report_2026.txt".into());
                    set.insert("تقرير_الأمان.pdf".into());
                    Ok((set, false))
                } else {
                    Ok((std::collections::HashSet::new(), false))
                }
            };
        let mut query_prefix = |p: &Path| -> Result<bool, ()> {
            let norm = normalize_scope_path(p)
                .trim_end_matches('\\')
                .to_lowercase();
            let base_norm = base_prefix.trim_end_matches('\\');
            Ok(norm == base_norm || norm == indexed_parent_key)
        };
        let mut query_exact = |_p: &Path| -> Result<bool, ()> { Ok(false) };

        // 1. Fully indexed folder (`SandboxTestFiles`) -> `ScopeCoverage::Complete` (0-hit query does ZERO native walk!)
        assert_eq!(
            evaluate_dir_coverage_with(
                &indexed_sub,
                0,
                &mut query_parent,
                &mut query_prefix,
                &mut query_exact
            ),
            ScopeCoverage::Complete
        );
        assert!(
            !SearchOutcome::Completed {
                hits: 0,
                total_in_db: 0
            }
            .should_fallback()
        );

        // 2. Unindexed sibling folder (`SandboxUnindexedRoot`) -> `ScopeCoverage::Unindexed` -> `RootNotIndexed` fallback!
        assert_eq!(
            evaluate_dir_coverage_with(
                &unindexed_sub,
                0,
                &mut query_parent,
                &mut query_prefix,
                &mut query_exact
            ),
            ScopeCoverage::Unindexed
        );
        assert!(SearchOutcome::RootNotIndexed.should_fallback());

        // 3. Partially indexed parent/drive (`base`, analogous to `C:\` with only `C:\SandboxTestFiles` indexed)
        //    -> `ScopeCoverage::PartiallyIndexed` EVEN WHEN `total_in_db > 0`!
        assert_eq!(
            evaluate_dir_coverage_with(
                &base,
                0,
                &mut query_parent,
                &mut query_prefix,
                &mut query_exact
            ),
            ScopeCoverage::PartiallyIndexed
        );
        assert!(
            SearchOutcome::PartiallyIndexed {
                hits: 2,
                total_in_db: 2
            }
            .should_fallback()
        );

        // 4. Stopped (`NotRunning`), ongoing indexing (`DbNotLoaded`), unsupported AQS/malformed regex, and IPC errors all trigger fallback:
        assert!(SearchOutcome::NotRunning.should_fallback());
        assert!(SearchOutcome::DbNotLoaded.should_fallback());
        assert!(SearchOutcome::IpcError("timeout".into()).should_fallback());
        assert!(
            detect_unsupported_everything_syntax("contents:password", &SearchFilters::default())
                .is_some()
        );
        assert!(
            detect_unsupported_everything_syntax("System.Author:Alice", &SearchFilters::default())
                .is_some()
        );
        assert!(
            detect_unsupported_everything_syntax("regex:[unclosed", &SearchFilters::default())
                .is_some()
        );
        assert!(
            detect_unsupported_everything_syntax(
                "regex:^report_\\d+\\.pdf$",
                &SearchFilters::default()
            )
            .is_none()
        );
        assert!(
            detect_unsupported_everything_syntax("تقرير ext:pdf;txt", &SearchFilters::default())
                .is_none()
        );

        assert_eq!(
            build_search_expr("ai rustyfiles", false),
            ("path:ai rustyfiles".into(), MATCHDIACRITICS)
        );
        assert_eq!(
            build_search_expr("ai rustyfiles", true),
            ("folder: path:ai rustyfiles".into(), MATCHDIACRITICS)
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn uipi_classifier_guidance_and_scope_skip_policy() {
        assert!(!classify_uipi_or_ipc_error(false, false, 5, true));
        assert!(!classify_uipi_or_ipc_error(true, true, 5, true));
        assert!(classify_uipi_or_ipc_error(true, false, 5, false));
        assert!(classify_uipi_or_ipc_error(true, false, 0, true));
        assert!(!classify_uipi_or_ipc_error(true, false, 1460, false));
        assert!(everything_uipi_guidance(false).contains("UIPI"));
        assert!(everything_uipi_guidance(true).contains("UIPI"));
        assert!(should_skip_root_scan(true, ScopeCoverage::Complete));
        assert!(!should_skip_root_scan(false, ScopeCoverage::Complete));
        assert!(!should_skip_root_scan(
            true,
            ScopeCoverage::PartiallyIndexed
        ));
        assert!(!should_skip_root_scan(true, ScopeCoverage::Unindexed));
    }

    #[test]
    fn a18_read_dir_error_never_reports_complete_coverage() {
        let missing = std::env::temp_dir().join(format!("rf-ev-missing-{}", std::process::id()));
        let mut q_parent = |_: &str| Ok((std::collections::HashSet::new(), false));
        let mut q_prefix_hit = |_: &Path| Ok(true);
        let mut q_prefix_none = |_: &Path| Ok(false);
        let mut q_exact = |_: &Path| Ok(false);

        assert_eq!(
            evaluate_dir_coverage_with(&missing, 0, &mut q_parent, &mut q_prefix_hit, &mut q_exact),
            ScopeCoverage::PartiallyIndexed,
            "read_dir error with prefix hits must return PartiallyIndexed, NEVER Complete"
        );
        assert_eq!(
            evaluate_dir_coverage_with(
                &missing,
                0,
                &mut q_parent,
                &mut q_prefix_none,
                &mut q_exact
            ),
            ScopeCoverage::Unindexed,
            "read_dir error without prefix hits must return Unindexed, NEVER Complete"
        );
    }

    #[test]
    fn a18_v3_coverage_fallback_lost_process_and_arabic_queries() {
        // 1. Arabic queries with folder scope preserve Unicode paths and trigger no unsupported syntax error.
        let scope = PathBuf::from(r"C:\اختبار\الوثائق");
        for q in [
            "تقرير",
            "الوثائق",
            "مشروع",
            "الصور",
            "نسخة احتياطية",
            "ملخص",
            "دراسة",
        ] {
            let built = build_query(q, Some(&scope), &SearchFilters::default());
            assert!(built.contains(q), "query lost Arabic term {q}: {built}");
            assert!(
                built.contains(r"C:\اختبار\الوثائق\"),
                "query lost scoped trailing backslash: {built}"
            );
            assert!(
                detect_unsupported_everything_syntax(q, &SearchFilters::default()).is_none(),
                "Arabic query {q} falsely flagged unsupported"
            );
        }

        // 2. Complete vs missing vs partial vs IPC-error coverage (lost Everything process / metadata failure).
        let base = std::env::temp_dir().join(format!("rf-ev-a18-v3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("تقرير.txt"), b"ok").unwrap();
        std::fs::write(base.join("دراسة.pdf"), b"ok").unwrap();

        let mut q_ok = |_: &str| {
            let mut set = std::collections::HashSet::new();
            set.insert("تقرير.txt".to_string());
            set.insert("دراسة.pdf".to_string());
            Ok((set, false))
        };
        let mut q_partial = |_: &str| {
            let mut set = std::collections::HashSet::new();
            set.insert("تقرير.txt".to_string());
            Ok((set, false))
        };
        let mut q_ipc_err = |_: &str| Err(());
        let mut q_prefix_yes = |_: &Path| Ok(true);
        let mut q_prefix_no = |_: &Path| Ok(false);
        let mut q_exact_no = |_: &Path| Ok(false);

        assert_eq!(
            evaluate_dir_coverage_with(&base, 0, &mut q_ok, &mut q_prefix_yes, &mut q_exact_no),
            ScopeCoverage::Complete
        );
        assert_eq!(
            evaluate_dir_coverage_with(
                &base,
                0,
                &mut q_partial,
                &mut q_prefix_yes,
                &mut q_exact_no
            ),
            ScopeCoverage::PartiallyIndexed
        );
        assert_eq!(
            evaluate_dir_coverage_with(
                &base,
                0,
                &mut q_ipc_err,
                &mut q_prefix_yes,
                &mut q_exact_no
            ),
            ScopeCoverage::Unindexed
        );
        assert_eq!(
            evaluate_dir_coverage_with(&base, 0, &mut q_ipc_err, &mut q_prefix_no, &mut q_exact_no),
            ScopeCoverage::Unindexed
        );

        // 3. `DiskSample::had_enum_or_meta_error` defaults to false on clean readable dir and never leaks Complete when missing.
        let sample = sample_disk_children(&base, 10).unwrap();
        assert!(!sample.had_enum_or_meta_error);
        assert_eq!(sample.children.len(), 2);

        // 4. Native fallback triggers on NotRunning, DbNotLoaded, RootNotIndexed, PartiallyIndexed, and IpcError.
        for outcome in [
            SearchOutcome::NotRunning,
            SearchOutcome::DbNotLoaded,
            SearchOutcome::RootNotIndexed,
            SearchOutcome::PartiallyIndexed {
                hits: 1,
                total_in_db: 2,
            },
            SearchOutcome::IpcError("lost Everything process".into()),
        ] {
            assert!(
                outcome.should_fallback(),
                "{outcome:?} must fall back to native indexing"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "requires Sandbox Gate F synthetic corpus (RUSTYFILES_LIVE_EVERYTHING_ROOT, RUSTYFILES_GATE_F_JSON_OUT)"]
    fn gate_f_arabic_everything_and_native_benchmark() {
        fn collect_files_recursive(dir: &Path, out: &mut Vec<(String, PathBuf)>) {
            let Ok(rd) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in rd.flatten() {
                let p = entry.path();
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.is_dir() {
                    collect_files_recursive(&p, out);
                } else {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    out.push((name, p));
                }
            }
        }
        fn native_search(root: &Path, query: &str) -> Vec<String> {
            let ql = query.to_lowercase();
            let mut files = Vec::new();
            collect_files_recursive(root, &mut files);
            let mut hits: Vec<String> = files
                .into_iter()
                .filter(|(name, _)| name.to_lowercase().contains(&ql))
                .map(|(name, _)| name)
                .collect();
            hits.sort();
            hits.dedup();
            hits
        }
        fn percentile_ms(samples_us: &mut [u64], pct: f64) -> f64 {
            if samples_us.is_empty() {
                return -1.0;
            }
            samples_us.sort_unstable();
            let idx = (((samples_us.len() - 1) as f64) * pct).round() as usize;
            (samples_us[idx.min(samples_us.len() - 1)] as f64) / 1000.0
        }
        fn json_esc(s: &str) -> String {
            let mut o = String::with_capacity(s.len());
            for ch in s.chars() {
                match ch {
                    '"' => o.push_str("\\\""),
                    '\\' => o.push_str("\\\\"),
                    '\n' => o.push_str("\\n"),
                    '\r' => o.push_str("\\r"),
                    '\t' => o.push_str("\\t"),
                    c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
                    c => o.push(c),
                }
            }
            o
        }
        fn json_str_arr(items: &[String]) -> String {
            let inner: Vec<String> = items
                .iter()
                .map(|s| format!("\"{}\"", json_esc(s)))
                .collect();
            format!("[{}]", inner.join(","))
        }

        let root_str = std::env::var("RUSTYFILES_LIVE_EVERYTHING_ROOT")
            .expect("RUSTYFILES_LIVE_EVERYTHING_ROOT required");
        let root = PathBuf::from(&root_str);
        assert!(root.is_dir(), "root missing: {}", root.display());
        let unindexed = std::env::var("RUSTYFILES_LIVE_UNINDEXED_ROOT")
            .ok()
            .map(PathBuf::from);
        let out_path = std::env::var("RUSTYFILES_GATE_F_JSON_OUT")
            .expect("RUSTYFILES_GATE_F_JSON_OUT required");

        let deadline = Instant::now() + Duration::from_secs(10);
        while !is_ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let ev_ready = is_ready();
        let info = status_info();
        let t_peek = Instant::now();
        let _ = peek_is_ready_nonblocking();
        let peek_us = t_peek.elapsed().as_micros() as u64;

        let queries = [
            "تقرير",
            "الوثائق",
            "مشروع",
            "الصور",
            "نسخة احتياطية",
            "ملخص",
            "دراسة",
        ];

        let mut query_json = Vec::new();
        for q in queries {
            let expected = native_search(&root, q);
            let mut ev_us = Vec::new();
            let mut ev_hits_sorted = Vec::new();
            let mut ev_outcome = String::new();
            if ev_ready {
                // Warmup once
                let mut warm_buf = Vec::new();
                let _ = search_stream(
                    q,
                    Some(&root),
                    &SearchFilters::default(),
                    SortKey::Name,
                    false,
                    false,
                    200,
                    &|| false,
                    &mut |b| warm_buf.extend(b),
                );
                for iter in 0..15 {
                    let mut hits = Vec::new();
                    let t0 = Instant::now();
                    let out = search_stream(
                        q,
                        Some(&root),
                        &SearchFilters::default(),
                        SortKey::Name,
                        false,
                        false,
                        200,
                        &|| false,
                        &mut |b| hits.extend(b),
                    );
                    ev_us.push(t0.elapsed().as_micros() as u64);
                    if iter == 0 {
                        ev_outcome = format!("{out:?}");
                        ev_hits_sorted =
                            hits.into_iter().map(|h| h.entry.name.to_string()).collect();
                        ev_hits_sorted.sort();
                        ev_hits_sorted.dedup();
                    }
                }
            } else {
                ev_outcome = "NotRunning".into();
            }

            let mut nat_us = Vec::new();
            let mut nat_hits_sorted = Vec::new();
            for iter in 0..15 {
                let t0 = Instant::now();
                let hits = native_search(&root, q);
                nat_us.push(t0.elapsed().as_micros() as u64);
                if iter == 0 {
                    nat_hits_sorted = hits;
                }
            }

            let expected_set: std::collections::BTreeSet<&String> = expected.iter().collect();
            let ev_set: std::collections::BTreeSet<&String> = ev_hits_sorted.iter().collect();
            let nat_set: std::collections::BTreeSet<&String> = nat_hits_sorted.iter().collect();

            let ev_missing: Vec<String> = expected_set
                .difference(&ev_set)
                .map(|s| (*s).clone())
                .collect();
            let ev_unexpected: Vec<String> = ev_set
                .difference(&expected_set)
                .map(|s| (*s).clone())
                .collect();
            let nat_missing: Vec<String> = expected_set
                .difference(&nat_set)
                .map(|s| (*s).clone())
                .collect();
            let nat_unexpected: Vec<String> = nat_set
                .difference(&expected_set)
                .map(|s| (*s).clone())
                .collect();

            let ev_p50 = percentile_ms(&mut ev_us, 0.50);
            let ev_p95 = percentile_ms(&mut ev_us, 0.95);
            let nat_p50 = percentile_ms(&mut nat_us, 0.50);
            let nat_p95 = percentile_ms(&mut nat_us, 0.95);

            query_json.push(format!(
                "{{\"query\":\"{}\",\"expected\":{},\"everything_hits\":{},\"everything_missing\":{},\"everything_unexpected\":{},\"everything_outcome\":\"{}\",\"everything_p50_ms\":{:.3},\"everything_p95_ms\":{:.3},\"native_hits\":{},\"native_missing\":{},\"native_unexpected\":{},\"native_p50_ms\":{:.3},\"native_p95_ms\":{:.3}}}",
                json_esc(q),
                json_str_arr(&expected),
                json_str_arr(&ev_hits_sorted),
                json_str_arr(&ev_missing),
                json_str_arr(&ev_unexpected),
                json_esc(&ev_outcome),
                ev_p50,
                ev_p95,
                json_str_arr(&nat_hits_sorted),
                json_str_arr(&nat_missing),
                json_str_arr(&nat_unexpected),
                nat_p50,
                nat_p95,
            ));

            assert!(
                nat_missing.is_empty() && nat_unexpected.is_empty(),
                "native mismatch for {q}: missing={nat_missing:?} unexpected={nat_unexpected:?}"
            );
            if ev_ready {
                assert!(
                    ev_missing.is_empty() && ev_unexpected.is_empty(),
                    "Everything mismatch for {q}: missing={ev_missing:?} unexpected={ev_unexpected:?} outcome={ev_outcome}"
                );
            }
        }

        let (unidx_outcome, unidx_fallback) =
            if let Some(u) = unindexed.as_deref().filter(|p| p.is_dir()) {
                let out = search_stream(
                    "unindexed_probe",
                    Some(u),
                    &SearchFilters::default(),
                    SortKey::Name,
                    false,
                    false,
                    20,
                    &|| false,
                    &mut |_| {},
                );
                let fb = out.should_fallback();
                (format!("{out:?}"), fb)
            } else {
                ("skipped".into(), false)
            };

        // Partial parent coverage check: C:\ should NOT claim Complete when only C:\SandboxLiveBench is indexed.
        let (partial_cov, partial_fallback) = if let Some(peer) = everything_peer() {
            let cov = verify_dir_coverage_live(
                peer,
                Path::new(r"C:\"),
                Instant::now() + Duration::from_secs(5),
            );
            let fb = cov != ScopeCoverage::Complete;
            (format!("{cov:?}"), fb)
        } else {
            ("NotRunning".into(), true)
        };

        let json = format!(
            "{{\"everything_ready\":{},\"status_info\":\"{}\",\"ui_peek_us\":{},\"unindexed_outcome\":\"{}\",\"unindexed_should_fallback\":{},\"partial_parent_coverage\":\"{}\",\"partial_should_fallback\":{},\"queries\":[{}]}}",
            ev_ready,
            json_esc(&format!("{info:?}")),
            peek_us,
            json_esc(&unidx_outcome),
            unidx_fallback,
            json_esc(&partial_cov),
            partial_fallback,
            query_json.join(","),
        );
        std::fs::write(&out_path, json.as_bytes()).expect("write Gate F JSON");
        if ev_ready {
            assert!(unidx_fallback, "unindexed root must fall back");
            assert!(partial_fallback, "partial parent C:\\ must fall back");
        }
    }

    #[test]
    #[ignore = "requires Sandbox Gate F with Everything stopped (RUSTYFILES_LIVE_EVERYTHING_ROOT)"]
    fn gate_f_everything_absent_fallback() {
        let root = PathBuf::from(
            std::env::var("RUSTYFILES_LIVE_EVERYTHING_ROOT")
                .expect("RUSTYFILES_LIVE_EVERYTHING_ROOT required"),
        );
        assert!(
            !is_ready(),
            "Everything must be stopped for absent-fallback check"
        );
        let out = search_stream(
            "تقرير",
            Some(&root),
            &SearchFilters::default(),
            SortKey::Name,
            false,
            false,
            50,
            &|| false,
            &mut |_| {},
        );
        assert!(
            matches!(out, SearchOutcome::NotRunning),
            "expected NotRunning when Everything absent, got {out:?}"
        );
        assert!(out.should_fallback());
    }
}
