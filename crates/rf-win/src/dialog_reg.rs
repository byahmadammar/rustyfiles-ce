//! "rustyfiles in Open / Save dialogs": registers rustyfiles_dialog.dll (crates/rf-dialog) as the
//! COM server of Windows' FileOpenDialog and FileSaveDialog classes, per user (HKCU, no admin).
//!
//! Community Enhanced Edition ownership policy (`Astra 09`):
//! - Never checks `.ends_with("rustyfiles_dialog.dll")` alone (which matched upstream RustyFiles!).
//! - Tracks explicit opt-in, exact owner executable identity, exact written DLL path, and per-CLSID
//!   prior values under `{software_root}\RustyFilesCE\DialogRegistration`.
//! - Restores or removes each CLSID ONLY if its current `InprocServer32` value still equals CE's
//!   exact recorded DLL path, preserving upstream RustyFiles or changed third-party handlers, and
//!   propagates cleanup errors.

use std::path::Path;
use windows_registry::{CURRENT_USER, Value};

use crate::default_fm::{
    cleanup_ce_vendor_root_if_idle, get_string_opt_checked, get_value_opt_checked,
    open_existing_key_rw_opt_checked, open_key_opt_checked, open_or_create_shared_baseline,
    prior_key_existed, prune_subkey_if_created_and_empty, record_prior_key_existence_once,
    remove_tree_checked, remove_value_checked, restore_value_if_exact_match, snapshot_typed_value,
    write_and_record_typed_value,
};

pub const CLASSES: &str = r"Software\Classes";
pub const DLL_NAME: &str = "rustyfiles_dialog.dll";
const CLSIDS: [&str; 2] = [
    "{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}",
    "{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}",
];

fn software_root(classes_root: &str) -> &str {
    classes_root
        .strip_suffix(r"\Classes")
        .unwrap_or(classes_root)
}

fn state_key_path(classes_root: &str) -> String {
    format!(
        r"{}\RustyFilesCE\DialogRegistration",
        software_root(classes_root)
    )
}

fn server_key(classes_root: &str, clsid: &str) -> String {
    format!(r"{classes_root}\CLSID\{clsid}\InprocServer32")
}

fn registered(classes_root: &str, clsid: &str) -> Option<String> {
    CURRENT_USER
        .open(server_key(classes_root, clsid))
        .and_then(|k| k.get_string(""))
        .ok()
}

fn normalize_path_id(raw: &str) -> String {
    crate::default_fm::normalize_exe_identity(raw)
}

fn paths_equal(a: &str, b: &str) -> bool {
    let na = normalize_path_id(a);
    !na.is_empty() && na == normalize_path_id(b)
}

fn runtime_ce_exe_if_app_binary() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let fname = exe.file_name()?.to_string_lossy();
    if fname.eq_ignore_ascii_case("rustyfiles.exe") {
        Some(crate::package::launch_path(&exe).display().to_string())
    } else {
        None
    }
}

struct RecordedState {
    owner_exe: String,
    written_dlls: [String; 2],
}

fn read_recorded_state(classes_root: &str) -> Option<RecordedState> {
    let state = CURRENT_USER.open(state_key_path(classes_root)).ok()?;
    if state.get_string("OptIn").ok().as_deref() != Some("1") {
        return None;
    }
    let owner_exe = state
        .get_string("OwnedExe")
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let d0 = state.get_string("WrittenDll_0").unwrap_or_default();
    let d1 = state.get_string("WrittenDll_1").unwrap_or_default();
    Some(RecordedState {
        owner_exe,
        written_dlls: [d0, d1],
    })
}

fn clsid_matches_recorded(classes_root: &str, idx: usize, rec: &RecordedState) -> bool {
    let expected = &rec.written_dlls[idx];
    !expected.is_empty()
        && registered(classes_root, CLSIDS[idx]).is_some_and(|live| paths_equal(&live, expected))
}

/// Points both COM dialog classes at `dll` owned by `owner_exe`, snapshotting prior key existence
/// and exact typed per-CLSID values (`""` and `"ThreadingModel"`) (`B02-07`).
pub fn enable_for_owner(dll: &str, owner_exe: &str, classes_root: &str) -> anyhow::Result<()> {
    anyhow::ensure!(Path::new(dll).exists(), "{dll} not found");
    let base = CURRENT_USER.create(classes_root)?;
    let baseline = open_or_create_shared_baseline(classes_root)?;
    let state = CURRENT_USER.create(state_key_path(classes_root))?;

    record_prior_key_existence_once(&base, &baseline, "Classes", "CLSID")?;
    for (idx, c) in CLSIDS.iter().enumerate() {
        let clsid_sub = format!(r"CLSID\{c}");
        let inproc_sub = format!(r"CLSID\{c}\InprocServer32");
        record_prior_key_existence_once(&base, &baseline, "Classes", &clsid_sub)?;
        record_prior_key_existence_once(&base, &baseline, "Classes", &inproc_sub)?;

        let inproc_ro = open_key_opt_checked(&base, &inproc_sub)?;
        let live_dll_val = match inproc_ro.as_ref() {
            Some(k) => get_value_opt_checked(k, "")?,
            None => None,
        };
        let already_saved =
            get_string_opt_checked(&state, &format!("PriorSaved_{idx}"))?.as_deref() == Some("1");
        let prev_written = get_value_opt_checked(&state, &format!("WrittenVal_Dll_{idx}"))?;
        let keep_existing_snapshot = already_saved
            && match live_dll_val.as_ref() {
                Some(v) => prev_written.as_ref() == Some(v),
                None => true,
            };
        if !keep_existing_snapshot {
            snapshot_typed_value(inproc_ro.as_ref(), &state, &format!("Dll_{idx}"), "")?;
            snapshot_typed_value(
                inproc_ro.as_ref(),
                &state,
                &format!("Tm_{idx}"),
                "ThreadingModel",
            )?;
            state.set_string(&format!("PriorSaved_{idx}"), "1")?;
        }
    }

    state.set_string("OptIn", "1")?;
    state.set_string("OwnedExe", owner_exe)?;
    let dll_val = Value::from(dll);
    let tm_val = Value::from("Apartment");
    for (idx, c) in CLSIDS.iter().enumerate() {
        remove_value_checked(&state, &format!("Restoring_{idx}"))?;
        state.set_string(&format!("WrittenDll_{idx}"), dll)?;
        let k = CURRENT_USER.create(server_key(classes_root, c))?;
        write_and_record_typed_value(&k, &state, &format!("Dll_{idx}"), "", &dll_val)?;
        write_and_record_typed_value(&k, &state, &format!("Tm_{idx}"), "ThreadingModel", &tm_val)?;
    }
    Ok(())
}

/// Points both classes at `dll` for the active CE binary (or `dll` itself in standalone scratch tests).
pub fn enable(dll: &str, classes_root: &str) -> anyhow::Result<()> {
    let owner = runtime_ce_exe_if_app_binary()
        .or_else(|| read_recorded_state(classes_root).map(|r| r.owner_exe))
        .unwrap_or_else(|| dll.to_string());
    enable_for_owner(dll, &owner, classes_root)
}

/// Restores or removes ONLY unchanged CLSID values and empty CE-created subkeys owned by
/// `owner_exe`, preserving foreign siblings, pre-existing empty keys, and modified `ThreadingModel`
/// or DLL entries, while propagating any read/enumeration/restore error (`B02-07`).
pub fn disable_for_owner(owner_exe: &str, classes_root: &str) -> anyhow::Result<()> {
    let Some(state) =
        open_existing_key_rw_opt_checked(&CURRENT_USER, &state_key_path(classes_root))?
    else {
        cleanup_ce_vendor_root_if_idle(classes_root)?;
        return Ok(());
    };
    if get_string_opt_checked(&state, "OptIn")?.as_deref() != Some("1") {
        return Ok(());
    }
    let rec_owner = get_string_opt_checked(&state, "OwnedExe")?.unwrap_or_default();
    if rec_owner.trim().is_empty() || !paths_equal(&rec_owner, owner_exe) {
        return Ok(());
    }

    let base = CURRENT_USER.create(classes_root)?;
    let baseline = open_or_create_shared_baseline(classes_root)?;
    for (idx, c) in CLSIDS.iter().enumerate() {
        let clsid_sub = format!(r"CLSID\{c}");
        let inproc_sub = format!(r"CLSID\{c}\InprocServer32");
        let Some(expected_dll) = get_value_opt_checked(&state, &format!("WrittenVal_Dll_{idx}"))?
        else {
            continue;
        };
        let restoring_flag = format!("Restoring_{idx}");
        let mut restoring =
            get_string_opt_checked(&state, &restoring_flag)?.as_deref() == Some("1");
        if !restoring {
            let Some(inproc_ro) = open_key_opt_checked(&base, &inproc_sub)? else {
                continue;
            };
            let live_dll = get_value_opt_checked(&inproc_ro, "")?;
            let live_tm = get_value_opt_checked(&inproc_ro, "ThreadingModel")?;
            let expected_tm = get_value_opt_checked(&state, &format!("WrittenVal_Tm_{idx}"))?;
            drop(inproc_ro);

            // If either the default DLL value OR `ThreadingModel` was modified after CE opt-in
            // (including value type or string changes), preserve the user's customized COM server!
            if live_dll.as_ref() != Some(&expected_dll) || live_tm != expected_tm {
                continue;
            }
            state.set_string(&restoring_flag, "1")?;
            restoring = true;
        }

        if restoring {
            let _ = restore_value_if_exact_match(
                &base,
                &inproc_sub,
                &state,
                &format!("Dll_{idx}"),
                "",
            )?;
            let _ = restore_value_if_exact_match(
                &base,
                &inproc_sub,
                &state,
                &format!("Tm_{idx}"),
                "ThreadingModel",
            )?;

            let inproc_existed = prior_key_existed(&baseline, "Classes", &inproc_sub)?;
            prune_subkey_if_created_and_empty(&base, &inproc_sub, inproc_existed)?;
            let clsid_existed = prior_key_existed(&baseline, "Classes", &clsid_sub)?;
            prune_subkey_if_created_and_empty(&base, &clsid_sub, clsid_existed)?;
        }
    }

    let clsid_root_existed = prior_key_existed(&baseline, "Classes", "CLSID")?;
    prune_subkey_if_created_and_empty(&base, "CLSID", clsid_root_existed)?;
    drop(baseline);
    drop(state);

    remove_tree_checked(&CURRENT_USER, &state_key_path(classes_root))?;
    cleanup_ce_vendor_root_if_idle(classes_root)?;
    Ok(())
}

/// Restores or removes CE dialog registrations for the active CE binary (or recorded test owner).
pub fn disable(classes_root: &str) -> anyhow::Result<()> {
    let Some(owner) = runtime_ce_exe_if_app_binary()
        .or_else(|| read_recorded_state(classes_root).map(|r| r.owner_exe))
    else {
        cleanup_ce_vendor_root_if_idle(classes_root)?;
        return Ok(());
    };
    disable_for_owner(&owner, classes_root)
}

/// The DLL paths the two classes are registered with now (ours or someone else's).
pub fn registered_paths(classes_root: &str) -> Vec<String> {
    CLSIDS
        .iter()
        .filter_map(|c| registered(classes_root, c))
        .collect()
}

pub fn any_ours_for_owner(owner_exe: &str, classes_root: &str) -> bool {
    let Some(rec) = read_recorded_state(classes_root) else {
        return false;
    };
    paths_equal(&rec.owner_exe, owner_exe)
        && (0..CLSIDS.len()).any(|idx| clsid_matches_recorded(classes_root, idx, &rec))
}

/// Whether either class is currently registered with this CE installation's recorded DLL.
pub fn any_ours(classes_root: &str) -> bool {
    let Some(owner) = runtime_ce_exe_if_app_binary()
        .or_else(|| read_recorded_state(classes_root).map(|r| r.owner_exe))
    else {
        return false;
    };
    any_ours_for_owner(&owner, classes_root)
}

pub fn is_enabled_for_owner(owner_exe: &str, classes_root: &str) -> bool {
    let Some(rec) = read_recorded_state(classes_root) else {
        return false;
    };
    paths_equal(&rec.owner_exe, owner_exe)
        && (0..CLSIDS.len()).all(|idx| clsid_matches_recorded(classes_root, idx, &rec))
}

pub fn is_enabled(classes_root: &str) -> bool {
    let Some(owner) = runtime_ce_exe_if_app_binary()
        .or_else(|| read_recorded_state(classes_root).map(|r| r.owner_exe))
    else {
        return false;
    };
    is_enabled_for_owner(&owner, classes_root)
}

/// Returns the registered COM `InprocServer32` DLL path when a non-CE handler (for example upstream RustyFiles)
/// currently owns either FileOpenDialog or FileSaveDialog.
pub fn foreign_registered_dll(owner_exe: &str, classes_root: &str) -> Option<String> {
    let rec = read_recorded_state(classes_root).filter(|r| paths_equal(&r.owner_exe, owner_exe));
    for (idx, clsid) in CLSIDS.iter().enumerate() {
        if let Some(current) = registered(classes_root, clsid) {
            let trimmed = current.trim();
            if trimmed.is_empty() {
                continue;
            }
            let owned_by_ce = rec
                .as_ref()
                .is_some_and(|r| paths_equal(trimmed, &r.written_dlls[idx]));
            if !owned_by_ce {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Removes a CE-owned registration whose recorded DLL no longer exists on disk.
pub fn drop_dangling(classes_root: &str) -> bool {
    let Some(rec) = read_recorded_state(classes_root) else {
        return false;
    };
    if let Some(app_exe) = runtime_ce_exe_if_app_binary() {
        if !paths_equal(&rec.owner_exe, &app_exe) {
            return false;
        }
    }
    let dangling = (0..CLSIDS.len()).any(|idx| {
        clsid_matches_recorded(classes_root, idx, &rec)
            && !Path::new(&rec.written_dlls[idx]).exists()
    });
    dangling && disable_for_owner(&rec.owner_exe, classes_root).is_ok()
}

/// While enabled for this CE installation: updates the registered DLL copy path to `dll`.
pub fn point_to(dll: &str, classes_root: &str) -> bool {
    let Some(owner) = runtime_ce_exe_if_app_binary()
        .or_else(|| read_recorded_state(classes_root).map(|r| r.owner_exe))
    else {
        return false;
    };
    let differs = CLSIDS
        .iter()
        .any(|c| registered(classes_root, c).is_none_or(|p| !paths_equal(&p, dll)));
    is_enabled_for_owner(&owner, classes_root)
        && differs
        && enable_for_owner(dll, &owner, classes_root).is_ok()
}

/// While opted in by this CE installation, heals a moved CE DLL path to `dll`.
pub fn heal(dll: &str, classes_root: &str) -> bool {
    let Some(rec) = read_recorded_state(classes_root) else {
        return false;
    };
    if let Some(app_exe) = runtime_ce_exe_if_app_binary() {
        if !paths_equal(&rec.owner_exe, &app_exe) {
            return false;
        }
    }
    let stale = (0..CLSIDS.len()).any(|idx| {
        clsid_matches_recorded(classes_root, idx, &rec)
            && !paths_equal(&rec.written_dlls[idx], dll)
            && !Path::new(&rec.written_dlls[idx]).exists()
    });
    stale && Path::new(dll).exists() && enable_for_owner(dll, &rec.owner_exe, classes_root).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enable_disable_heal_in_scratch_key() {
        let root = format!(
            r"Software\rustyfiles-dlg-test-{}\Classes",
            std::process::id()
        );
        let _ = CURRENT_USER.remove_tree(software_root(&root));
        let dir = std::env::temp_dir().join(format!("rf-dlg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dll = dir.join(DLL_NAME);
        std::fs::write(&dll, b"x").unwrap();
        let dll = dll.to_string_lossy().into_owned();
        assert!(!is_enabled(&root));
        enable(&dll, &root).unwrap();
        assert!(is_enabled(&root));
        assert_eq!(
            CURRENT_USER
                .open(server_key(&root, CLSIDS[1]))
                .unwrap()
                .get_string("ThreadingModel")
                .unwrap(),
            "Apartment"
        );
        // the DLL moved: heal points at the new one
        let moved = dir.join("yeni").join(DLL_NAME);
        std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
        std::fs::rename(&dll, &moved).unwrap();
        let moved_str = moved.to_string_lossy().into_owned();
        assert!(heal(&moved_str, &root));
        assert!(!heal(&moved_str, &root));
        assert_eq!(
            registered(&root, CLSIDS[0]).as_deref(),
            Some(moved_str.as_str())
        );
        // the DLL vanished with nothing to replace it: drop_dangling gives Windows' own dialog back
        std::fs::remove_file(&moved).unwrap();
        assert!(any_ours(&root));
        assert!(drop_dangling(&root));
        assert!(!is_enabled(&root) && !any_ours(&root));
        // another handler's CLSID (including upstream RustyFiles!) is left alone and restored if CE temporarily opts in
        CURRENT_USER
            .create(server_key(&root, CLSIDS[0]))
            .unwrap()
            .set_string(
                "",
                r"C:\Upstream\rustyfiles\dialog\1.2.2\rustyfiles_dialog.dll",
            )
            .unwrap();
        assert!(
            !any_ours(&root),
            "upstream rustyfiles_dialog.dll must NOT be mistaken for CE"
        );
        disable(&root).unwrap();
        assert_eq!(
            registered(&root, CLSIDS[0]).as_deref(),
            Some(r"C:\Upstream\rustyfiles\dialog\1.2.2\rustyfiles_dialog.dll")
        );
        let _ = CURRENT_USER.remove_tree(software_root(&root));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
