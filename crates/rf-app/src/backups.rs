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

/// Verifies that `slot` holds a complete, unmodified `RustyFilesCE` backup manifest, contains NO
/// foreign/untracked files, subdirectories, or reparse points, and every referenced file matches
/// its recorded byte length and SHA-256 hash (A10).
pub fn verify_snapshot(slot: &Path) -> Result<BackupManifest, String> {
    let slot_meta = std::fs::symlink_metadata(slot)
        .map_err(|e| format!("cannot stat snapshot dir '{}': {e}", slot.display()))?;
    if !slot_meta.is_dir() || slot_meta.file_type().is_symlink() {
        return Err("snapshot path is not a plain directory".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (slot_meta.file_attributes() & 0x0400) != 0 {
            return Err("snapshot directory is a reparse point".into());
        }
    }
    let mp = slot.join(MANIFEST_FILE);
    let raw =
        std::fs::read_to_string(&mp).map_err(|e| format!("missing/unreadable manifest: {e}"))?;
    let m: BackupManifest =
        serde_json::from_str(&raw).map_err(|e| format!("invalid manifest JSON: {e}"))?;
    if m.app != APP_TAG || m.schema_version != 1 || !m.complete || m.files.is_empty() {
        return Err("manifest is not a complete RustyFilesCE v1 snapshot".into());
    }
    let mut allowed: std::collections::HashSet<&str> = std::collections::HashSet::new();
    allowed.insert(MANIFEST_FILE);
    for entry in &m.files {
        if !TRACKED_FILES.contains(&entry.name.as_str()) {
            return Err(format!(
                "unexpected file in backup manifest: {}",
                entry.name
            ));
        }
        if !allowed.insert(entry.name.as_str()) {
            return Err(format!(
                "duplicate file entry in backup manifest: {}",
                entry.name
            ));
        }
        let fp = slot.join(&entry.name);
        let fmeta = std::fs::symlink_metadata(&fp)
            .map_err(|e| format!("missing backup file '{}': {e}", entry.name))?;
        if !fmeta.is_file() || fmeta.file_type().is_symlink() {
            return Err(format!(
                "backup entry '{}' is not a regular file",
                entry.name
            ));
        }
        let bytes =
            std::fs::read(&fp).map_err(|e| format!("missing backup file '{}': {e}", entry.name))?;
        if bytes.len() as u64 != entry.bytes || sha256_hex(&bytes) != entry.sha256 {
            return Err(format!("backup integrity mismatch for '{}'", entry.name));
        }
    }
    // Fail closed if ANY untracked/foreign file or subdirectory sits inside `slot`!
    let rd = std::fs::read_dir(slot)
        .map_err(|e| format!("cannot enumerate snapshot dir '{}': {e}", slot.display()))?;
    for entry in rd {
        let e = entry
            .map_err(|e| format!("failed enumerating snapshot dir '{}': {e}", slot.display()))?;
        let fname = e.file_name();
        let Some(name_str) = fname.to_str() else {
            return Err("snapshot contains non-UTF-8 foreign entry".into());
        };
        if !allowed.contains(name_str) {
            return Err(format!(
                "snapshot contains untracked/foreign entry '{name_str}'; preserved untouched"
            ));
        }
        let emeta = std::fs::symlink_metadata(e.path())
            .map_err(|err| format!("cannot stat snapshot entry '{name_str}': {err}"))?;
        if !emeta.is_file() || emeta.file_type().is_symlink() {
            return Err(format!(
                "snapshot entry '{name_str}' is not a regular file; preserved untouched"
            ));
        }
    }
    Ok(m)
}

/// Safely removes a verified `RustyFilesCE` snapshot directory by unlinking ONLY the verified
/// manifest and tracked files, then calling non-recursive `remove_dir` (NEVER `remove_dir_all`, A10).
pub fn remove_verified_snapshot(slot: &Path) -> Result<(), String> {
    let manifest = verify_snapshot(slot)?;
    for entry in &manifest.files {
        std::fs::remove_file(slot.join(&entry.name))
            .map_err(|e| format!("failed removing snapshot file '{}': {e}", entry.name))?;
    }
    std::fs::remove_file(slot.join(MANIFEST_FILE))
        .map_err(|e| format!("failed removing snapshot manifest: {e}"))?;
    std::fs::remove_dir(slot).map_err(|e| {
        format!(
            "failed removing empty snapshot dir '{}': {e}",
            slot.display()
        )
    })
}

/// Creates a new manifest-verified rolling snapshot inside `backups_dir` copying any existing
/// tracked files from `data_dir`, then prunes older verified snapshots so at most `max_slots` remain
/// (never evicting `pinned` if provided, A10).
pub fn snapshot_into_with_pin(
    data_dir: &Path,
    backups_dir: &Path,
    label: &str,
    max_slots: usize,
    pinned: Option<&Path>,
) -> std::io::Result<Option<PathBuf>> {
    let mut existing = Vec::new();
    for &name in TRACKED_FILES {
        let p = data_dir.join(name);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_file() && !m.file_type().is_symlink() => existing.push(name),
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "tracked config path '{}' is not a regular file",
                        p.display()
                    ),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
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
    let write_res = (|| -> std::io::Result<Vec<ManifestFileEntry>> {
        let mut manifest_files = Vec::new();
        for name in &existing {
            let src = data_dir.join(name);
            let bytes = std::fs::read(&src)?;
            let dst = slot.join(name);
            let tmp = slot.join(format!("{name}.tmp"));
            let res = (|| -> std::io::Result<()> {
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(&bytes)?;
                f.sync_data()
            })();
            if let Err(e) = res {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            std::fs::rename(&tmp, &dst)?;
            manifest_files.push(ManifestFileEntry {
                name: (*name).to_string(),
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
            files: manifest_files.clone(),
        };
        let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(std::io::Error::other)?;
        let m_tmp = slot.join(format!("{MANIFEST_FILE}.tmp"));
        let mres = (|| -> std::io::Result<()> {
            let mut f = std::fs::File::create(&m_tmp)?;
            f.write_all(&manifest_json)?;
            f.sync_data()
        })();
        if let Err(e) = mres {
            let _ = std::fs::remove_file(&m_tmp);
            return Err(e);
        }
        std::fs::rename(&m_tmp, slot.join(MANIFEST_FILE))?;
        Ok(manifest_files)
    })();
    if let Err(e) = write_res {
        // Clean up only files we may have created inside the failed slot (non-recursive).
        for name in existing {
            let _ = std::fs::remove_file(slot.join(name));
            let _ = std::fs::remove_file(slot.join(format!("{name}.tmp")));
        }
        let _ = std::fs::remove_file(slot.join(format!("{MANIFEST_FILE}.tmp")));
        let _ = std::fs::remove_file(slot.join(MANIFEST_FILE));
        let _ = std::fs::remove_dir(&slot);
        return Err(e);
    }
    prune_snapshots_with_pin(backups_dir, max_slots.max(1), pinned);
    Ok(Some(slot))
}

pub fn snapshot_into(
    data_dir: &Path,
    backups_dir: &Path,
    label: &str,
    max_slots: usize,
) -> std::io::Result<Option<PathBuf>> {
    snapshot_into_with_pin(data_dir, backups_dir, label, max_slots, None)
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

/// Deletes ONLY old manifest-verified `RustyFilesCE` snapshots beyond `keep`, skipping `pinned`
/// so an active restore cannot evict the snapshot it is reading from (A10).
fn prune_snapshots_with_pin(backups_dir: &Path, keep: usize, pinned: Option<&Path>) {
    let pinned_canon = pinned.and_then(|p| std::fs::canonicalize(p).ok());
    let slots = list_snapshots(backups_dir);
    let mut kept = 0usize;
    for slot in slots {
        let is_pinned = pinned.is_some_and(|p| {
            p == slot
                || p.file_name() == slot.file_name()
                || (pinned_canon.is_some() && std::fs::canonicalize(&slot).ok() == pinned_canon)
        });
        if is_pinned {
            continue;
        }
        if kept < keep {
            kept += 1;
            continue;
        }
        if let Err(e) = remove_verified_snapshot(&slot) {
            log::warn!("backups prune preserved '{}': {e}", slot.display());
        }
    }
}

/// Verifies `slot`, pins it so the 5-slot rotation cannot evict it, takes a `"pre-restore"`
/// snapshot, re-reads all verified bytes before writing, and atomically restores every file.
pub fn restore_snapshot(slot: &Path, data_dir: &Path, backups_dir: &Path) -> Result<usize, String> {
    let manifest = verify_snapshot(slot)?;
    let _ = snapshot_into_with_pin(data_dir, backups_dir, "pre-restore", MAX_SLOTS, Some(slot))
        .map_err(|e| format!("failed creating pre-restore safety snapshot: {e}"))?;
    // Re-verify & load all payloads into memory before mutating `data_dir`.
    let mut payloads = Vec::with_capacity(manifest.files.len());
    for entry in &manifest.files {
        let src = slot.join(&entry.name);
        let bytes =
            std::fs::read(&src).map_err(|e| format!("failed reading '{}': {e}", entry.name))?;
        if bytes.len() as u64 != entry.bytes || sha256_hex(&bytes) != entry.sha256 {
            return Err(format!("backup integrity mismatch for '{}'", entry.name));
        }
        payloads.push((entry.name.clone(), bytes));
    }
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let mut restored = 0usize;
    for (name, bytes) in payloads {
        let dst = data_dir.join(&name);
        let tmp = data_dir.join(format!("{name}.restore-tmp"));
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

    #[test]
    fn a10_v3_foreign_file_in_snapshot_is_rejected_and_preserved() {
        let root =
            std::env::temp_dir().join(format!("rf-backups-a10-foreign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let backups = data.join("backups");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("settings.toml"), "theme = \"dark\"\n").unwrap();

        let slot = snapshot_into(&data, &backups, "s1", MAX_SLOTS)
            .unwrap()
            .unwrap();
        assert!(verify_snapshot(&slot).is_ok());

        // User drops a foreign file inside an otherwise valid snapshot directory.
        let foreign = slot.join("personal_notes.txt");
        std::fs::write(&foreign, b"DO NOT DELETE").unwrap();

        let err = verify_snapshot(&slot).unwrap_err();
        assert!(
            err.contains("untracked") || err.contains("foreign"),
            "unexpected error: {err}"
        );
        assert!(
            remove_verified_snapshot(&slot).is_err(),
            "must refuse removing snapshot containing foreign file"
        );
        assert!(foreign.is_file(), "foreign file must remain intact");
        assert_eq!(std::fs::read(&foreign).unwrap(), b"DO NOT DELETE");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a10_v3_oldest_of_five_snapshots_is_pinned_during_restore() {
        let root = std::env::temp_dir().join(format!("rf-backups-a10-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let backups = data.join("backups");
        std::fs::create_dir_all(&data).unwrap();

        let mut created = Vec::new();
        for i in 0..MAX_SLOTS {
            std::thread::sleep(std::time::Duration::from_millis(5));
            std::fs::write(data.join("settings.toml"), format!("step = {i}\n")).unwrap();
            let slot = snapshot_into(&data, &backups, &format!("s{i}"), MAX_SLOTS)
                .unwrap()
                .unwrap();
            created.push(slot);
        }
        let oldest = &created[0];
        assert!(verify_snapshot(oldest).is_ok());

        // Modify live settings, then restore the OLDEST of the 5 slots.
        std::fs::write(data.join("settings.toml"), "step = 999\n").unwrap();
        let restored = restore_snapshot(oldest, &data, &backups).unwrap();
        assert_eq!(restored, 1);
        assert!(
            verify_snapshot(oldest).is_ok(),
            "pinned oldest snapshot must survive pre-restore 5-slot rotation"
        );
        assert_eq!(
            std::fs::read_to_string(data.join("settings.toml")).unwrap(),
            "step = 0\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a10_v3_corrupt_manifest_missing_file_and_recovery_preserved_on_reset() {
        let root =
            std::env::temp_dir().join(format!("rf-backups-a10-edges-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let local = root.join("local");
        let recovery = local.join("Recovery");
        let backups = data.join("backups");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&recovery).unwrap();
        std::fs::write(data.join("settings.toml"), "live = true\n").unwrap();

        // 1. Missing tracked file in snapshot aborts restore before touching live data.
        let slot_missing = snapshot_into(&data, &backups, "miss", MAX_SLOTS)
            .unwrap()
            .unwrap();
        std::fs::remove_file(slot_missing.join("settings.toml")).unwrap();
        std::fs::write(data.join("settings.toml"), "live = \"keep\"\n").unwrap();
        assert!(restore_snapshot(&slot_missing, &data, &backups).is_err());
        assert_eq!(
            std::fs::read_to_string(data.join("settings.toml")).unwrap(),
            "live = \"keep\"\n"
        );

        // 2. Corrupt manifest is rejected and preserved.
        let corrupt_slot = backups.join("snap-corrupt");
        std::fs::create_dir_all(&corrupt_slot).unwrap();
        std::fs::write(corrupt_slot.join(MANIFEST_FILE), b"{not-json").unwrap();
        assert!(verify_snapshot(&corrupt_slot).is_err());
        assert!(corrupt_slot.join(MANIFEST_FILE).is_file());

        // 3. Unresolved `.jrn`, `.rnj`, and `.rfaside.rec` survive privacy reset even with delete_backups=true.
        std::fs::write(recovery.join("op1.jrn"), b"pending").unwrap();
        std::fs::write(recovery.join("op2.rnj"), b"pending").unwrap();
        std::fs::write(recovery.join("op3.rfaside.rec"), b"pending").unwrap();
        let outcome = crate::privacy_reset::reset_privacy_dirs_ex(&data, &local, &recovery, true);
        assert!(outcome.recovery_preserved);
        assert!(outcome.unresolved_recovery_count >= 3);
        assert!(recovery.join("op1.jrn").is_file());
        assert!(recovery.join("op2.rnj").is_file());
        assert!(recovery.join("op3.rfaside.rec").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}
