//! 5-slot rolling local snapshot backup ring for user configuration files.
//!
//! Snapshots `settings.toml`, `bookmarks.json`, and `tags.json` under `<app_dir>\backups\`,
//! retaining at most [`MAX_SLOTS`] newest snapshots. Never touches or deletes `Recovery\`.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_SLOTS: usize = 5;
const TRACKED_FILES: &[&str] = &["settings.toml", "bookmarks.json", "tags.json"];

/// Creates a new rolling snapshot inside `backups_dir` copying any existing tracked files from
/// `data_dir`, then prunes older snapshots so at most `max_slots` remain.
/// Returns the created snapshot directory path, or `Ok(None)` if no tracked files existed yet.
pub fn snapshot_into(
    data_dir: &Path,
    backups_dir: &Path,
    label: &str,
    max_slots: usize,
) -> std::io::Result<Option<PathBuf>> {
    let existing: Vec<&str> = TRACKED_FILES
        .iter()
        .copied()
        .filter(|name| data_dir.join(name).is_file())
        .collect();
    if existing.is_empty() {
        return Ok(None);
    }
    std::fs::create_dir_all(backups_dir)?;
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let safe_label: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    let suffix = if safe_label.is_empty() {
        "auto"
    } else {
        &safe_label
    };
    let mut slot = backups_dir.join(format!("snap-{ms}-{suffix}"));
    let mut n = 1u32;
    while slot.exists() {
        slot = backups_dir.join(format!("snap-{ms}-{suffix}-{n}"));
        n += 1;
    }
    std::fs::create_dir_all(&slot)?;
    for name in existing {
        let src = data_dir.join(name);
        let dst = slot.join(name);
        let tmp = slot.join(format!("{name}.tmp"));
        std::fs::copy(&src, &tmp)?;
        std::fs::rename(&tmp, &dst)?;
    }
    prune_snapshots(backups_dir, max_slots.max(1));
    Ok(Some(slot))
}

/// Convenience wrapper targeting the active app/backups directories.
pub fn snapshot_now(label: &str) -> std::io::Result<Option<PathBuf>> {
    let (Some(data_dir), Some(backups_dir)) =
        (crate::settings::app_dir(), crate::settings::backups_dir())
    else {
        return Ok(None);
    };
    snapshot_into(&data_dir, &backups_dir, label, MAX_SLOTS)
}

/// Lists existing snapshot directories sorted newest-first.
pub fn list_snapshots(backups_dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(backups_dir) else {
        return Vec::new();
    };
    let mut slots: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|s| s.starts_with("snap-"))
        })
        .collect();
    slots.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    slots
}

fn prune_snapshots(backups_dir: &Path, keep: usize) {
    let slots = list_snapshots(backups_dir);
    for old in slots.into_iter().skip(keep) {
        let _ = std::fs::remove_dir_all(old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_ring_keeps_at_most_five_newest_slots() {
        let root = std::env::temp_dir().join(format!("rf-backups-ring-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let backups = data.join("backups");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("settings.toml"), "theme = \"dark\"\n").unwrap();
        std::fs::write(data.join("bookmarks.json"), "[]").unwrap();

        for i in 0..8 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let made = snapshot_into(&data, &backups, &format!("s{i}"), MAX_SLOTS).unwrap();
            assert!(made.is_some());
        }
        let slots = list_snapshots(&backups);
        assert_eq!(
            slots.len(),
            MAX_SLOTS,
            "ring must retain exactly 5 newest slots"
        );
        assert!(slots[0].join("settings.toml").is_file());
        assert!(slots[0].join("bookmarks.json").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}
