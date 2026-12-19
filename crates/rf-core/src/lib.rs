//! rf-core: platform-independent model for rustyfiles (entries, sorting, filtering, navigation).

pub mod addrcmd;
pub mod dcjpeg;
pub mod entry;
pub mod filediff;
pub mod format;
pub mod freedesktop_trash;
pub mod history;
pub mod hotkey;
pub mod ical;
pub mod media_duration;
pub mod namefilter;
pub mod navtree;
pub mod openrules;
pub mod organize;
pub mod panecompare;
pub mod previewpane;
pub mod propcols;
pub mod recycle_bin;
pub mod rename;
pub mod shelf;
pub mod sort;
pub mod sortkeys;
pub mod tags;
pub mod thumbcache;
pub mod touched;
pub mod tr;
pub mod transfer;
pub mod treemap;

pub use entry::{Entry, EntryKind, attrs};
pub use history::{History, Location};
pub use sort::{SortDir, SortKey, SortSpec, SortThen};

/// Renames an unreadable settings/data file to `<name>.bozuk-<ms>-<pid>-<seq>` without overwriting
/// any existing backup. Fails closed (`Err`) if the rename fails so callers can abort overwriting
/// the corrupt file on disk (Codex A11).
pub fn backup_corrupt_checked(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let base_name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = base_name.clone();
    name.push(format!(".bozuk-{ms}-{}-{seq}", std::process::id()));
    let mut dest = path.with_file_name(name);
    let mut n = 1u32;
    while dest.exists() {
        let mut alt = base_name.clone();
        alt.push(format!(".bozuk-{ms}-{}-{seq}-{n}", std::process::id()));
        dest = path.with_file_name(alt);
        n += 1;
    }
    std::fs::rename(path, &dest)?;
    Ok(dest)
}

/// Best-effort wrapper around [`backup_corrupt_checked`] for read paths that do not overwrite `path`.
pub fn backup_corrupt(path: &std::path::Path) {
    let _ = backup_corrupt_checked(path);
}

/// Reads a small config file, retrying briefly on transient errors (antivirus / sync tools
/// holding it open) so a passing lock is not mistaken for a broken file.
pub fn read_config(path: &std::path::Path) -> std::io::Result<String> {
    let mut last = None;
    for attempt in 0..3 {
        match std::fs::read_to_string(path) {
            Ok(t) => return Ok(t),
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.kind() == std::io::ErrorKind::InvalidData =>
            {
                return Err(e);
            }
            Err(e) => {
                last = Some(e);
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(80));
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("read failed")))
}
pub mod desktop;
pub mod textload;
pub mod wintags;
