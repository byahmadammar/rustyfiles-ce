//! 5-slot rolling local snapshot backup ring with manifest verification (Codex A10).
//!
//! Snapshots `settings.toml`, `bookmarks.json`, and `tags.json` under `<app_dir>\backups\`,
//! writing a SHA-256 `backup_manifest.json` **last** after syncing every copied file.
//! Rotation (`prune`) ONLY counts and deletes directories carrying a valid complete
//! `RustyFilesCE` manifest — foreign or incomplete folders are never touched.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_SLOTS: usize = 5;
pub const MANIFEST_FILE: &str = "backup_manifest.json";
const APP_TAG: &str = "RustyFilesCE";
const TRACKED_FILES: &[&str] = &["settings.toml", "bookmarks.json", "tags.json"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFileEntry {
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub app: String,
    pub schema_version: u32,
    pub created_unix_ms: u128,
    pub label: String,
    pub complete: bool,
    pub files: Vec<ManifestFileEntry>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Verifies that `slot` holds a complete, unmodified `RustyFilesCE` backup manifest and every
/// referenced file matches its recorded byte length and SHA-256 hash.
pub fn verify_snapshot(slot: &Path) -> Result<BackupManifest, String> {
    let mp = slot.join(MANIFEST_FILE);
    let raw =
        std::fs::read_to_string(&mp).map_err(|e| format!("missing/unreadable manifest: {e}"))?;
    let m: BackupManifest =
        serde_json::from_str(&raw).map_err(|e| format!("invalid manifest JSON: {e}"))?;
    if m.app != APP_TAG || !m.complete || m.files.is_empty() {
        return Err("manifest is not a complete RustyFilesCE snapshot".into());
    }
    for entry in &m.files {
        if !TRACKED_FILES.contains(&entry.name.as_str()) {
            return Err(format!(
                "unexpected file in backup manifest: {}",
                entry.name
            ));
        }
        let fp = slot.join(&entry.name);
        let bytes =
            std::fs::read(&fp).map_err(|e| format!("missing backup file '{}': {e}", entry.name))?;
        if bytes.len() as u64 != entry.bytes || sha256_hex(&bytes) != entry.sha256 {
            return Err(format!("backup integrity mismatch for '{}'", entry.name));
        }
    }
    Ok(m)
}

/// Creates a new manifest-verified rolling snapshot inside `backups_dir` copying any existing
/// tracked files from `data_dir`, then prunes older verified snapshots so at most `max_slots` remain.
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
    let mut manifest_files = Vec::new();
    for name in existing {
        let src = data_dir.join(name);
        let bytes = std::fs::read(&src)?;
        let dst = slot.join(name);
        let tmp = slot.join(format!("{name}.tmp"));
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_data()?;
        }
        std::fs::rename(&tmp, &dst)?;
        manifest_files.push(ManifestFileEntry {
            name: name.to_string(),
            bytes: bytes.len() as u64,
            sha256: sha256_hex(&bytes),
        });
    }
    let manifest = BackupManifest {
        app: APP_TAG.to_string(),
        schema_version: 1,
        created_unix_ms: ms,
        label: suffix.to_string(),
        complete: true,
        files: manifest_files,
    };
    let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(std::io::Error::other)?;
    let m_tmp = slot.join(format!("{MANIFEST_FILE}.tmp"));
    {
        let mut f = std::fs::File::create(&m_tmp)?;
        f.write_all(&manifest_json)?;
        f.sync_data()?;
    }
    std::fs::rename(&m_tmp, slot.join(MANIFEST_FILE))?;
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

/// Lists ONLY manifest-verified complete `RustyFilesCE` snapshot directories sorted newest-first.
pub fn list_snapshots(backups_dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(backups_dir) else {
        return Vec::new();
    };
    let mut slots: Vec<(u128, PathBuf)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter_map(|p| verify_snapshot(&p).ok().map(|m| (m.created_unix_ms, p)))
        .collect();
    slots.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.file_name().cmp(&a.1.file_name()))
    });
    slots.into_iter().map(|(_, p)| p).collect()
}

/// Deletes ONLY old manifest-verified `RustyFilesCE` snapshots beyond `keep`.
/// Never deletes incomplete snapshots or foreign directories.
fn prune_snapshots(backups_dir: &Path, keep: usize) {
    let slots = list_snapshots(backups_dir);
    for old in slots.into_iter().skip(keep) {
        let _ = std::fs::remove_dir_all(old);
    }
}

/// Verifies `slot`, auto-snapshots current configuration as `"pre-restore"`, and atomically
/// restores every file recorded in the verified snapshot manifest.
pub fn restore_snapshot(slot: &Path, data_dir: &Path, backups_dir: &Path) -> Result<usize, String> {
    let manifest = verify_snapshot(slot)?;
    let _ = snapshot_into(data_dir, backups_dir, "pre-restore", MAX_SLOTS)
        .map_err(|e| format!("failed creating pre-restore safety snapshot: {e}"))?;
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let mut restored = 0usize;
    for entry in &manifest.files {
        let src = slot.join(&entry.name);
        let bytes =
            std::fs::read(&src).map_err(|e| format!("failed reading '{}': {e}", entry.name))?;
        let dst = data_dir.join(&entry.name);
        let tmp = data_dir.join(format!("{}.restore-tmp", entry.name));
        let mut f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(&bytes).map_err(|e| e.to_string())?;
        f.sync_data().map_err(|e| e.to_string())?;
        drop(f);
        std::fs::rename(&tmp, &dst).map_err(|e| e.to_string())?;
        restored += 1;
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_ring_keeps_at_most_five_newest_verified_slots_and_preserves_foreign_dirs() {
        let root = std::env::temp_dir().join(format!("rf-backups-ring-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let backups = data.join("backups");
        let foreign = backups.join("snap-0000-foreign-user-folder");
        let incomplete = backups.join("snap-0001-incomplete");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::create_dir_all(&incomplete).unwrap();
        std::fs::write(foreign.join("notes.txt"), b"KEEP ME").unwrap();
        std::fs::write(incomplete.join("settings.toml"), b"partial").unwrap();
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
            "ring must retain exactly 5 newest verified slots"
        );
        assert!(verify_snapshot(&slots[0]).is_ok());
        assert!(
            foreign.join("notes.txt").is_file(),
            "foreign folder must never be pruned"
        );
        assert!(
            incomplete.join("settings.toml").is_file(),
            "incomplete folder must never be pruned"
        );

        // Verify restore_snapshot takes a pre-restore snapshot and restores original contents.
        std::fs::write(data.join("settings.toml"), "theme = \"corrupted-new\"\n").unwrap();
        let restored = restore_snapshot(&slots[0], &data, &backups).unwrap();
        assert_eq!(restored, 2);
        assert_eq!(
            std::fs::read_to_string(data.join("settings.toml")).unwrap(),
            "theme = \"dark\"\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
