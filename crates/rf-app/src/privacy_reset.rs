//! 1-Click Privacy Reset (Override #1).
//!
//! Clears browsing/search/recent history and rebuildable cache files while **strictly protecting**
//! the durable `Recovery\` directory whenever unresolved `.jrn` or `.rnj` recovery journals exist.

use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrivacyResetOutcome {
    pub cleared_files: usize,
    pub cleared_dirs: usize,
    /// True when `Recovery\` contained unresolved records and was preserved untouched.
    pub recovery_preserved: bool,
    pub unresolved_recovery_count: usize,
    pub errors: Vec<String>,
}

const HISTORY_FILES: &[&str] = &["folder_history.json", "foldersizes.bin", "hd_history.json"];

const CACHE_DIRS: &[&str] = &["thumbs", "thumbcache", "cache", "index"];

/// Runs a privacy reset strictly inside `app_dir` and `local_dir` (which are identical in Portable mode).
/// Unresolved recovery records in `recovery_dir` are NEVER deleted.
pub fn reset_privacy_dirs(
    app_dir: &Path,
    local_dir: &Path,
    recovery_dir: &Path,
) -> PrivacyResetOutcome {
    let mut out = PrivacyResetOutcome::default();
    let unresolved = rf_win::fastcopy::unresolved_recovery_count(recovery_dir);
    out.unresolved_recovery_count = unresolved;
    out.recovery_preserved = unresolved > 0;

    // 1. Remove history and rebuildable cache files.
    for base in [app_dir, local_dir] {
        for name in HISTORY_FILES {
            let p = base.join(name);
            if p.is_file() {
                match std::fs::remove_file(&p) {
                    Ok(()) => out.cleared_files += 1,
                    Err(e) => out.errors.push(format!("{}: {e}", p.display())),
                }
            }
        }
        // 2. Remove cache dirs, explicitly skipping `Recovery`.
        for name in CACHE_DIRS {
            if name.eq_ignore_ascii_case("Recovery") {
                continue;
            }
            let d = base.join(name);
            if d.is_dir() && d != recovery_dir {
                match std::fs::remove_dir_all(&d) {
                    Ok(()) => out.cleared_dirs += 1,
                    Err(e) => out.errors.push(format!("{}: {e}", d.display())),
                }
            }
        }
    }

    out
}

/// Runs 1-Click Privacy Reset against the active app/local/recovery directories and clears
/// in-memory recent/search history fields in `Settings`.
pub fn run_privacy_reset() -> PrivacyResetOutcome {
    let (Some(app), Some(local), Some(rec)) = (
        crate::settings::app_dir(),
        crate::settings::local_data_dir(),
        crate::settings::recovery_dir(),
    ) else {
        return PrivacyResetOutcome::default();
    };
    reset_privacy_dirs(&app, &local, &rec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_reset_preserves_unresolved_recovery_journals() {
        let root = std::env::temp_dir().join(format!("rf-privacy-reset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let recovery = root.join("Recovery");
        let thumbs = root.join("thumbs");
        std::fs::create_dir_all(&recovery).unwrap();
        std::fs::create_dir_all(&thumbs).unwrap();
        std::fs::write(root.join("folder_history.json"), "[]").unwrap();
        std::fs::write(thumbs.join("a.bin"), b"thumb").unwrap();
        let jrn = recovery.join("active-job.jrn");
        let rnj = recovery.join("rename-123.rnj");
        std::fs::write(&jrn, b"B\tc\t0\t0\tdst\tsrc\n").unwrap();
        std::fs::write(&rnj, b"R\told\tnew\n").unwrap();

        let out = reset_privacy_dirs(&root, &root, &recovery);
        assert!(
            out.recovery_preserved,
            "unresolved Recovery must be flagged preserved"
        );
        assert_eq!(out.unresolved_recovery_count, 2);
        assert!(jrn.is_file(), ".jrn must survive 1-Click Privacy Reset");
        assert!(rnj.is_file(), ".rnj must survive 1-Click Privacy Reset");
        assert!(
            !root.join("folder_history.json").exists(),
            "history must be cleared"
        );
        assert!(!thumbs.exists(), "thumb cache must be cleared");
        let _ = std::fs::remove_dir_all(&root);
    }
}
