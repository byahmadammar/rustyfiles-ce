//! "Set as default file manager" (Files' Advanced setting), per-user (HKCU only, no admin):
//! folders and Win+E open in rustyfiles. Same keys as Files' SetFilesAsDefault.reg. Archives
//! are offered as an app registration (see `register_app`): the user picks rustyfiles for them
//! in Windows' Default apps.
//!
//! Community Enhanced Edition ownership policy (`Astra 09`):
//! - Never matches substring `"rustyfiles"`; tracks explicit opt-in, exact CE executable identity,
//!   and per-registration prior values under `{software_root}\RustyFilesCE\FolderRegistration`.
//! - Uses isolated `RustyFilesCE.Archive` ProgID and `RustyFilesCE` `RegisteredApplications` entry
//!   so upstream RustyFiles installations coexist untouched.
//! - Restores or removes a registry entry ONLY if its current value still matches CE's exact
//!   recorded command, preserving any user-changed or third-party handler, and surfaces errors.
//!
//! The app must hand non-folder arguments (e.g. `::{CLSID}` shell namespaces like Control Panel)
//! back to explorer.exe — see `rf-app` main.

use std::path::{Path, PathBuf};
use windows_registry::{CURRENT_USER, Key, Type, Value};

pub const CLASSES: &str = r"Software\Classes";
const WIN_E_CLSID: &str = r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}";
/// The Recycle Bin and This PC classes. Their desktop icons run the open verb (issue 2577).
const RECYCLE_BIN_CLSID: &str = r"CLSID\{645FF040-5081-101B-9F08-00AA002F954E}";
const THIS_PC_CLSID: &str = r"CLSID\{20D04FE0-3AEA-1069-A2D8-08002B30309D}";
/// zip (CompressedFolder) and 7z, rar, tar, gz… (ArchiveFolder): their `open` verbs. Earlier
/// versions pointed these at rustyfiles; no more: "Open with" then merged Windows' own handler
/// ("File Explorer") with ours into one entry with Explorer's name. Ours are removed ONLY if
/// explicitly written by this exact CE executable.
const ARCHIVE_VERBS: [&str; 2] = [r"CompressedFolder\shell\open", r"ArchiveFolder\shell\open"];

/// Archive types rustyfiles browses, offered in Windows' Default apps and "Open with".
/// (Windows types a file by its last extension: a `.tar.gz` is a `.gz` to it.)
pub const ARCHIVE_EXTS: [&str; 13] = [
    ".zip", ".7z", ".rar", ".tar", ".tgz", ".txz", ".tzst", ".tbz2", ".tbz", ".gz", ".bz2", ".xz",
    ".zst",
];
const PROGID: &str = "RustyFilesCE.Archive";
/// Name under RegisteredApplications (`ms-settings:defaultapps?registeredAppUser=RustyFilesCE`).
pub const APP_NAME: &str = "RustyFilesCE";

struct RegSlot {
    tag: &'static str,
    verb_subkey: &'static str,
    ancestor_keys: &'static [&'static str],
}

const FOLDER_SLOTS: [RegSlot; 5] = [
    RegSlot {
        tag: "FolderOpen",
        verb_subkey: r"Folder\shell\open",
        ancestor_keys: &[
            "Folder",
            r"Folder\shell",
            r"Folder\shell\open",
            r"Folder\shell\open\command",
        ],
    },
    RegSlot {
        tag: "FolderExplore",
        verb_subkey: r"Folder\shell\explore",
        ancestor_keys: &[
            "Folder",
            r"Folder\shell",
            r"Folder\shell\explore",
            r"Folder\shell\explore\command",
        ],
    },
    RegSlot {
        tag: "WinE",
        verb_subkey: r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow",
        ancestor_keys: &[
            "CLSID",
            WIN_E_CLSID,
            r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell",
            r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow",
            r"CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command",
        ],
    },
    RegSlot {
        tag: "RecycleBin",
        verb_subkey: r"CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open",
        ancestor_keys: &[
            "CLSID",
            RECYCLE_BIN_CLSID,
            r"CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell",
            r"CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open",
            r"CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command",
        ],
    },
    RegSlot {
        tag: "ThisPc",
        verb_subkey: r"CLSID\{20D04FE0-3AEA-1069-A2D8-08002B30309D}\shell\open",
        ancestor_keys: &[
            "CLSID",
            THIS_PC_CLSID,
            r"CLSID\{20D04FE0-3AEA-1069-A2D8-08002B30309D}\shell",
            r"CLSID\{20D04FE0-3AEA-1069-A2D8-08002B30309D}\shell\open",
            r"CLSID\{20D04FE0-3AEA-1069-A2D8-08002B30309D}\shell\open\command",
        ],
    },
];

const PROGID_KEYS: [&str; 6] = [
    PROGID,
    r"RustyFilesCE.Archive\DefaultIcon",
    r"RustyFilesCE.Archive\shell",
    r"RustyFilesCE.Archive\shell\open",
    r"RustyFilesCE.Archive\shell\open\command",
    r"RustyFilesCE.Archive\Application",
];

/// `Software` for `Software\Classes` (tests use a scratch root).
fn software_root(classes_root: &str) -> &str {
    classes_root
        .strip_suffix(r"\Classes")
        .unwrap_or(classes_root)
}

fn state_key_path(classes_root: &str) -> String {
    format!(
        r"{}\RustyFilesCE\FolderRegistration",
        software_root(classes_root)
    )
}

pub(crate) fn shared_baseline_key_path(classes_root: &str) -> String {
    format!(
        r"{}\RustyFilesCE\SharedKeyBaseline",
        software_root(classes_root)
    )
}

fn ce_vendor_root(classes_root: &str) -> String {
    format!(r"{}\RustyFilesCE", software_root(classes_root))
}

pub fn normalize_exe_identity(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"').trim();
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    if let Ok(canon) = Path::new(stripped).canonicalize() {
        let s = canon.to_string_lossy();
        return s
            .strip_prefix(r"\\?\")
            .unwrap_or(&s)
            .replace('/', "\\")
            .to_lowercase();
    }
    stripped.replace('/', "\\").to_lowercase()
}

/// The program a command line starts: the quoted first part, or up to the first space.
fn program_of(command: &str) -> Option<PathBuf> {
    let c = command.trim();
    let p = match c.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?,
        None => c.split(' ').next()?,
    };
    (!p.is_empty()).then(|| p.into())
}

pub fn command_matches_exe(command: &str, expected_exe: &str) -> bool {
    let want = normalize_exe_identity(expected_exe);
    if want.is_empty() {
        return false;
    }
    program_of(command)
        .map(|p| normalize_exe_identity(&p.to_string_lossy()) == want)
        .unwrap_or(false)
}

pub(crate) fn is_not_found(err: &windows::core::Error) -> bool {
    let hr = err.code().0 as u32;
    // HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND = 2) or ERROR_PATH_NOT_FOUND = 3
    hr == 0x8007_0002 || hr == 0x8007_0003
}

pub(crate) fn remove_tree_checked(parent: &Key, sub: &str) -> anyhow::Result<()> {
    match parent.remove_tree(sub) {
        Ok(()) => Ok(()),
        Err(e) if is_not_found(&e) => Ok(()),
        Err(e) => Err(anyhow::anyhow!(
            "failed removing registry tree '{sub}': {e}"
        )),
    }
}

pub(crate) fn remove_value_checked(key: &Key, value_name: &str) -> anyhow::Result<()> {
    match key.remove_value(value_name) {
        Ok(()) => Ok(()),
        Err(e) if is_not_found(&e) => Ok(()),
        Err(e) => Err(anyhow::anyhow!(
            "failed removing registry value '{value_name}': {e}"
        )),
    }
}

pub(crate) fn open_key_opt_checked(parent: &Key, sub: &str) -> anyhow::Result<Option<Key>> {
    match parent.open(sub) {
        Ok(k) => Ok(Some(k)),
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("failed opening registry key '{sub}': {e}")),
    }
}

pub(crate) fn open_existing_key_rw_opt_checked(
    parent: &Key,
    sub: &str,
) -> anyhow::Result<Option<Key>> {
    if open_key_opt_checked(parent, sub)?.is_none() {
        return Ok(None);
    }
    // `Key::open` requests `KEY_READ` only; once existence is confirmed, `Key::create` opens the
    // existing key with `KEY_READ | KEY_WRITE` so retry/restore markers can be written (`0x80070005` fix).
    let rw = parent
        .create(sub)
        .map_err(|e| anyhow::anyhow!("failed opening registry key '{sub}' read-write: {e}"))?;
    Ok(Some(rw))
}

pub(crate) fn get_value_opt_checked(key: &Key, name: &str) -> anyhow::Result<Option<Value>> {
    match key.get_value(name) {
        Ok(v) => Ok(Some(v)),
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(anyhow::anyhow!(
            "failed reading registry value '{name}': {e}"
        )),
    }
}

pub(crate) fn get_string_opt_checked(key: &Key, name: &str) -> anyhow::Result<Option<String>> {
    match key.get_string(name) {
        Ok(s) => Ok(Some(s)),
        Err(e) if is_not_found(&e) => Ok(None),
        Err(e) => Err(anyhow::anyhow!(
            "failed reading registry string '{name}': {e}"
        )),
    }
}

/// Records whether `parent\sub` existed BEFORE any CE module touched `classes_root`, propagating
/// access/read errors instead of assuming non-existence (`B02-07`).
pub(crate) fn record_prior_key_existence_once(
    parent: &Key,
    baseline: &Key,
    tag_prefix: &str,
    sub: &str,
) -> anyhow::Result<()> {
    let val_name = format!("KeyExists::{tag_prefix}::{sub}");
    if get_value_opt_checked(baseline, &val_name)?.is_none() {
        let existed = open_key_opt_checked(parent, sub)?.is_some();
        baseline.set_string(&val_name, if existed { "1" } else { "0" })?;
    }
    Ok(())
}

/// Opens or creates `{software_root}\RustyFilesCE\SharedKeyBaseline`, recording whether the
/// `{software_root}\RustyFilesCE` vendor root itself pre-existed BEFORE creating any child subkey
/// under it (`B03-04`).
pub(crate) fn open_or_create_shared_baseline(classes_root: &str) -> anyhow::Result<Key> {
    let baseline_path = shared_baseline_key_path(classes_root);
    if let Some(existing) = open_existing_key_rw_opt_checked(&CURRENT_USER, &baseline_path)? {
        return Ok(existing);
    }
    let vendor_root = ce_vendor_root(classes_root);
    let vendor_existed = open_key_opt_checked(&CURRENT_USER, &vendor_root)?.is_some();
    let baseline = CURRENT_USER.create(&baseline_path)?;
    let val_name = format!("KeyExists::HKCU::{vendor_root}");
    if get_value_opt_checked(&baseline, &val_name)?.is_none() {
        baseline.set_string(&val_name, if vendor_existed { "1" } else { "0" })?;
    }
    Ok(baseline)
}

/// Returns `true` when `sub` pre-existed before CE (or when unrecorded, failing safe to `true`).
pub(crate) fn prior_key_existed(
    baseline: &Key,
    tag_prefix: &str,
    sub: &str,
) -> anyhow::Result<bool> {
    let val_name = format!("KeyExists::{tag_prefix}::{sub}");
    Ok(get_string_opt_checked(baseline, &val_name)?.as_deref() != Some("0"))
}

/// Snapshots a single registry value's prior existence and exact typed [`Value`] (`REG_*` type +
/// raw bytes), propagating any read/permission error (`B02-07`, `B03-04`).
pub(crate) fn snapshot_typed_value(
    target_key: Option<&Key>,
    state: &Key,
    tag: &str,
    value_name: &str,
) -> anyhow::Result<()> {
    let prior = match target_key {
        Some(k) => {
            // Verify both subkey and value lists are enumerable so inaccessible data fails closed.
            let _ = k.keys().map_err(|e| {
                anyhow::anyhow!("failed enumerating registry subkeys for '{tag}': {e}")
            })?;
            let _ = k.values().map_err(|e| {
                anyhow::anyhow!("failed enumerating registry values for '{tag}': {e}")
            })?;
            get_value_opt_checked(k, value_name)?
        }
        None => None,
    };
    state.set_string(
        &format!("PriorHas_{tag}"),
        if prior.is_some() { "1" } else { "0" },
    )?;
    if let Some(v) = prior {
        state.set_value(&format!("PriorVal_{tag}"), &v)?;
    } else {
        remove_value_checked(state, &format!("PriorVal_{tag}"))?;
    }
    Ok(())
}

/// Snapshots `value_name` under `target_key` unless an active CE baseline already owns the
/// unchanged live typed value (`B03-04`).
fn snapshot_owned_value_if_needed(
    target_key: Option<&Key>,
    state: &Key,
    tag: &str,
    value_name: &str,
) -> anyhow::Result<()> {
    if let Some(k) = target_key {
        let _ = k
            .keys()
            .map_err(|e| anyhow::anyhow!("failed enumerating registry subkeys for '{tag}': {e}"))?;
        let _ = k
            .values()
            .map_err(|e| anyhow::anyhow!("failed enumerating registry values for '{tag}': {e}"))?;
    }
    let live = match target_key {
        Some(k) => get_value_opt_checked(k, value_name)?,
        None => None,
    };
    let already_saved =
        get_string_opt_checked(state, &format!("PriorSavedVal_{tag}"))?.as_deref() == Some("1");
    let prev_written = get_value_opt_checked(state, &format!("WrittenVal_{tag}"))?;
    let was_restored =
        get_string_opt_checked(state, &format!("RestoredVal_{tag}"))?.as_deref() == Some("1");
    let keep_existing_snapshot = already_saved
        && !was_restored
        && match live.as_ref() {
            Some(v) => prev_written
                .as_ref()
                .is_some_and(|w| w.ty() == v.ty() && w == v),
            // Missing live value while `PriorSavedVal == "1"` (e.g. during `heal()`) preserves baseline.
            None => true,
        };
    if keep_existing_snapshot {
        return Ok(());
    }
    snapshot_typed_value(target_key, state, tag, value_name)?;
    state.set_string(&format!("PriorSavedVal_{tag}"), "1")?;
    Ok(())
}

pub(crate) fn make_expand_sz_value(s: &str) -> Value {
    let mut v = Value::from(s);
    v.set_ty(Type::ExpandString);
    v
}

pub(crate) fn write_and_record_typed_value(
    target_key_rw: &Key,
    state: &Key,
    tag: &str,
    value_name: &str,
    val: &Value,
) -> anyhow::Result<()> {
    remove_value_checked(state, &format!("RestoredVal_{tag}"))?;
    target_key_rw.set_value(value_name, val)?;
    state.set_value(&format!("WrittenVal_{tag}"), val)?;
    Ok(())
}

/// Restores or removes `value_name` under `parent\sub` ONLY if its live [`Value`] (both `REG_*`
/// type and raw bytes) equals `WrittenVal_{tag}`, recording `RestoredVal_{tag}` so partial-failure
/// retries stay idempotent without dropping ancestor-prune state (`B02-07`, `B03-04`).
pub(crate) fn restore_value_if_exact_match(
    parent: &Key,
    sub: &str,
    state: &Key,
    tag: &str,
    value_name: &str,
) -> anyhow::Result<bool> {
    if get_string_opt_checked(state, &format!("RestoredVal_{tag}"))?.as_deref() == Some("1") {
        return Ok(false);
    }
    let Some(expected_written) = get_value_opt_checked(state, &format!("WrittenVal_{tag}"))? else {
        return Ok(false);
    };
    let Some(ro) = open_key_opt_checked(parent, sub)? else {
        return Ok(false);
    };
    let Some(live) = get_value_opt_checked(&ro, value_name)? else {
        return Ok(false);
    };
    drop(ro);
    if live.ty() != expected_written.ty() || live != expected_written {
        return Ok(false);
    }
    let rw = parent
        .create(sub)
        .map_err(|e| anyhow::anyhow!("failed opening '{sub}' for restore: {e}"))?;
    if get_string_opt_checked(state, &format!("PriorHas_{tag}"))?.as_deref() == Some("1") {
        let prior = state
            .get_value(&format!("PriorVal_{tag}"))
            .map_err(|e| anyhow::anyhow!("missing PriorVal_{tag} while restoring '{sub}': {e}"))?;
        rw.set_value(value_name, &prior).map_err(|e| {
            anyhow::anyhow!("failed restoring value '{value_name}' on '{sub}': {e}")
        })?;
    } else {
        remove_value_checked(&rw, value_name)?;
    }
    state.set_string(&format!("RestoredVal_{tag}"), "1")?;
    Ok(true)
}

/// Prunes `parent\sub` ONLY when `existed_before_ce` is `false` AND `parent\sub` currently has
/// zero subkeys and zero values, propagating any enumeration or deletion error (`B02-07`).
pub(crate) fn prune_subkey_if_created_and_empty(
    parent: &Key,
    sub: &str,
    existed_before_ce: bool,
) -> anyhow::Result<()> {
    if existed_before_ce {
        return Ok(());
    }
    let Some(k) = open_key_opt_checked(parent, sub)? else {
        return Ok(());
    };
    let has_subkeys = k
        .keys()
        .map_err(|e| anyhow::anyhow!("failed enumerating subkeys of '{sub}': {e}"))?
        .next()
        .is_some();
    let has_values = k
        .values()
        .map_err(|e| anyhow::anyhow!("failed enumerating values of '{sub}': {e}"))?
        .next()
        .is_some();
    drop(k);
    if !has_subkeys && !has_values {
        remove_tree_checked(parent, sub)?;
    }
    Ok(())
}

pub(crate) fn cleanup_ce_vendor_root_if_idle(classes_root: &str) -> anyhow::Result<()> {
    let folder_active =
        open_key_opt_checked(&CURRENT_USER, &state_key_path(classes_root))?.is_some();
    let dialog_state_path = format!(
        r"{}\RustyFilesCE\DialogRegistration",
        software_root(classes_root)
    );
    let dialog_active = open_key_opt_checked(&CURRENT_USER, &dialog_state_path)?.is_some();
    if !folder_active && !dialog_active {
        let baseline_path = shared_baseline_key_path(classes_root);
        let Some(baseline) = open_key_opt_checked(&CURRENT_USER, &baseline_path)? else {
            return Ok(());
        };
        let vendor_root = ce_vendor_root(classes_root);
        let vendor_existed = prior_key_existed(&baseline, "HKCU", &vendor_root)?;
        drop(baseline);
        if !vendor_existed {
            if let Some(vk) = open_key_opt_checked(&CURRENT_USER, &vendor_root)? {
                let _ = vk.keys().map_err(|e| {
                    anyhow::anyhow!("failed enumerating subkeys of '{vendor_root}': {e}")
                })?;
                let _ = vk.values().map_err(|e| {
                    anyhow::anyhow!("failed enumerating values of '{vendor_root}': {e}")
                })?;
            }
        }
        remove_tree_checked(&CURRENT_USER, &baseline_path)?;
        prune_subkey_if_created_and_empty(&CURRENT_USER, &vendor_root, vendor_existed)?;
    }
    Ok(())
}

fn preflight_capabilities_readable(classes_root: &str) -> anyhow::Result<()> {
    let root = software_root(classes_root);
    let caps_path = format!(r"{root}\RustyFilesCE\Capabilities");
    let fa_path = format!(r"{caps_path}\FileAssociations");
    for path in [&caps_path, &fa_path] {
        if let Some(k) = open_key_opt_checked(&CURRENT_USER, path)? {
            let _ = k
                .keys()
                .map_err(|e| anyhow::anyhow!("failed enumerating subkeys of '{path}': {e}"))?;
            let _ = k
                .values()
                .map_err(|e| anyhow::anyhow!("failed enumerating values of '{path}': {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
fn set_command(base: &Key, sub: &str, command: &str) -> anyhow::Result<()> {
    let k = base.create(sub)?;
    k.set_string("", command)?;
    k.set_string("DelegateExecute", "")?;
    Ok(())
}

fn verb_command(classes_root: &str, verb: &str) -> Option<String> {
    CURRENT_USER
        .open(format!(r"{classes_root}\{verb}\command"))
        .and_then(|k| k.get_string(""))
        .ok()
}

fn read_owned_exe(classes_root: &str) -> Option<String> {
    let state = CURRENT_USER.open(state_key_path(classes_root)).ok()?;
    if state.get_string("OptIn").ok().as_deref() != Some("1") {
        return None;
    }
    state
        .get_string("OwnedExe")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

fn read_cleanup_owned_exe(classes_root: &str) -> Option<String> {
    let state = CURRENT_USER.open(state_key_path(classes_root)).ok()?;
    let folder_opt_in = state.get_string("OptIn").ok().as_deref() == Some("1");
    let app_opt_in = state.get_string("AppOptIn").ok().as_deref() == Some("1");
    if !folder_opt_in && !app_opt_in {
        return None;
    }
    state
        .get_string("OwnedExe")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

/// Resolves the runtime CE executable when running inside `rustyfiles.exe`; returns `None` inside
/// Cargo unit-test runner binaries so scratch-key tests using synthetic paths work seamlessly.
fn runtime_ce_exe_if_app_binary() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let fname = exe.file_name()?.to_string_lossy();
    if fname.eq_ignore_ascii_case("rustyfiles.exe") {
        Some(crate::package::launch_path(&exe).display().to_string())
    } else {
        None
    }
}

fn snapshot_slot_if_needed(
    base: &Key,
    state: &Key,
    baseline: &Key,
    slot: &RegSlot,
) -> anyhow::Result<()> {
    for anc in slot.ancestor_keys {
        record_prior_key_existence_once(base, baseline, "Classes", anc)?;
    }
    let cmd_sub = format!(r"{}\command", slot.verb_subkey);
    let cmd_key = open_key_opt_checked(base, &cmd_sub)?;
    let live_cmd = match cmd_key.as_ref() {
        Some(k) => get_value_opt_checked(k, "")?,
        None => None,
    };
    let already_saved =
        get_string_opt_checked(state, &format!("PriorSaved_{}", slot.tag))?.as_deref() == Some("1");
    let prev_written = get_value_opt_checked(state, &format!("WrittenVal_{}_Cmd", slot.tag))?;
    let keep_existing_snapshot = already_saved
        && match live_cmd.as_ref() {
            Some(v) => prev_written.as_ref() == Some(v),
            // Missing `\command` while `PriorSaved == 1` happens during `heal()`: preserve baseline!
            None => true,
        };
    if keep_existing_snapshot {
        return Ok(());
    }

    snapshot_typed_value(cmd_key.as_ref(), state, &format!("{}_Cmd", slot.tag), "")?;
    snapshot_typed_value(
        cmd_key.as_ref(),
        state,
        &format!("{}_Delegate", slot.tag),
        "DelegateExecute",
    )?;
    state.set_string(&format!("PriorSaved_{}", slot.tag), "1")?;
    Ok(())
}

fn restore_slot_if_still_ours(
    base: &Key,
    state: &Key,
    baseline: &Key,
    slot: &RegSlot,
) -> anyhow::Result<()> {
    let cmd_sub = format!(r"{}\command", slot.verb_subkey);
    let Some(expected_cmd) = get_value_opt_checked(state, &format!("WrittenVal_{}_Cmd", slot.tag))?
    else {
        return Ok(());
    };
    let restoring_flag = format!("Restoring_{}", slot.tag);
    let mut restoring = get_string_opt_checked(state, &restoring_flag)?.as_deref() == Some("1");

    if !restoring {
        let Some(cmd_ro) = open_key_opt_checked(base, &cmd_sub)? else {
            return Ok(());
        };
        let live_cmd = get_value_opt_checked(&cmd_ro, "")?;
        let live_del = get_value_opt_checked(&cmd_ro, "DelegateExecute")?;
        let expected_del =
            get_value_opt_checked(state, &format!("WrittenVal_{}_Delegate", slot.tag))?;
        drop(cmd_ro);

        // Exact typed `Value` comparison (`REG_*` type + raw bytes): if the user changed arguments
        // on the same EXE, modified `DelegateExecute`, or switched to another handler, preserve
        // the entire command registration untouched!
        if live_cmd.as_ref() != Some(&expected_cmd) || live_del != expected_del {
            return Ok(());
        }
        state.set_string(&restoring_flag, "1")?;
        restoring = true;
    }

    if restoring {
        let _ =
            restore_value_if_exact_match(base, &cmd_sub, state, &format!("{}_Cmd", slot.tag), "")?;
        let _ = restore_value_if_exact_match(
            base,
            &cmd_sub,
            state,
            &format!("{}_Delegate", slot.tag),
            "DelegateExecute",
        )?;

        // Prune ONLY empty keys that were created by CE, walking strictly bottom-up so pre-existing
        // sibling subkeys, sibling values, and pre-existing empty keys remain 100% intact, even on
        // retry after a mid-prune failure!
        for anc in slot.ancestor_keys.iter().rev() {
            let existed = prior_key_existed(baseline, "Classes", anc)?;
            prune_subkey_if_created_and_empty(base, anc, existed)?;
        }
    }
    Ok(())
}

/// Registers `exe` under `classes_root` (normally `CLASSES`; tests pass a scratch key),
/// recording explicit CE opt-in, exact executable ownership, and prior typed values per registration.
pub fn enable(exe: &str, classes_root: &str) -> anyhow::Result<()> {
    preflight_capabilities_readable(classes_root)?;
    let baseline = open_or_create_shared_baseline(classes_root)?;
    let base = CURRENT_USER.create(classes_root)?;
    let state = CURRENT_USER.create(state_key_path(classes_root))?;

    for slot in &FOLDER_SLOTS {
        snapshot_slot_if_needed(&base, &state, &baseline, slot)?;
    }

    let folder_cmd = format!("\"{exe}\" \"%1\"");
    let wine_cmd = format!("\"{exe}\"");
    let recycle_cmd = format!("\"{exe}\" \"shell:RecycleBinFolder\"");
    let thispc_cmd = format!("\"{exe}\" \"shell:MyComputerFolder\"");
    let empty_del = Value::from("");

    state.set_string("OptIn", "1")?;
    state.set_string("AppOptIn", "1")?;
    state.set_string("OwnedExe", exe)?;

    for (slot, cmd_str) in [
        (&FOLDER_SLOTS[0], folder_cmd.as_str()),
        (&FOLDER_SLOTS[1], folder_cmd.as_str()),
        (&FOLDER_SLOTS[2], wine_cmd.as_str()),
        (&FOLDER_SLOTS[3], recycle_cmd.as_str()),
        (&FOLDER_SLOTS[4], thispc_cmd.as_str()),
    ] {
        remove_value_checked(&state, &format!("Restoring_{}", slot.tag))?;
        let cmd_sub = format!(r"{}\command", slot.verb_subkey);
        let k = base.create(&cmd_sub)?;
        let cmd_val = Value::from(cmd_str);
        write_and_record_typed_value(&k, &state, &format!("{}_Cmd", slot.tag), "", &cmd_val)?;
        write_and_record_typed_value(
            &k,
            &state,
            &format!("{}_Delegate", slot.tag),
            "DelegateExecute",
            &empty_del,
        )?;
    }
    remove_archive_verbs_for_checked(exe, classes_root)?;
    register_app_with_state(exe, classes_root, &state, &baseline)
}

/// The archives' type name as Windows shows it, in the interface's language.
fn type_name() -> &'static str {
    crate::tr::tr("Sıkıştırılmış arşiv")
}

/// Registers rustyfiles CE as an app that opens archives (Default Programs capabilities) under
/// isolated `RustyFilesCE.Archive` / `RustyFilesCE` keys so upstream RustyFiles is never touched.
pub fn register_app(exe: &str, classes_root: &str) -> anyhow::Result<()> {
    preflight_capabilities_readable(classes_root)?;
    let baseline = open_or_create_shared_baseline(classes_root)?;
    let state = CURRENT_USER.create(state_key_path(classes_root))?;
    state.set_string("AppOptIn", "1")?;
    if get_string_opt_checked(&state, "OptIn")?.as_deref() != Some("1") {
        state.set_string("OwnedExe", exe)?;
    }
    register_app_with_state(exe, classes_root, &state, &baseline)
}

fn register_app_with_state(
    exe: &str,
    classes_root: &str,
    state: &Key,
    baseline: &Key,
) -> anyhow::Result<()> {
    let base = CURRENT_USER.create(classes_root)?;
    let root = software_root(classes_root);
    let reg_apps_path = format!(r"{root}\RegisteredApplications");
    let caps_path = format!(r"{root}\RustyFilesCE\Capabilities");
    let fa_path = format!(r"{caps_path}\FileAssociations");

    for pk in PROGID_KEYS {
        record_prior_key_existence_once(&base, baseline, "Classes", pk)?;
    }
    record_prior_key_existence_once(&CURRENT_USER, baseline, "HKCU", &reg_apps_path)?;
    record_prior_key_existence_once(&CURRENT_USER, baseline, "HKCU", &caps_path)?;
    record_prior_key_existence_once(&CURRENT_USER, baseline, "HKCU", &fa_path)?;
    for ext in ARCHIVE_EXTS {
        record_prior_key_existence_once(&base, baseline, "Classes", ext)?;
        let owp_sub = format!(r"{ext}\OpenWithProgids");
        record_prior_key_existence_once(&base, baseline, "Classes", &owp_sub)?;
    }

    let reg_apps_ro = open_key_opt_checked(&CURRENT_USER, &reg_apps_path)?;
    snapshot_owned_value_if_needed(reg_apps_ro.as_ref(), state, "RegAppVal", APP_NAME)?;
    for (idx, ext) in ARCHIVE_EXTS.iter().enumerate() {
        let owp_sub = format!(r"{ext}\OpenWithProgids");
        let owp_ro = open_key_opt_checked(&base, &owp_sub)?;
        snapshot_owned_value_if_needed(owp_ro.as_ref(), state, &format!("OwpVal_{idx}"), PROGID)?;
    }
    let p_ro = open_key_opt_checked(&base, PROGID)?;
    snapshot_owned_value_if_needed(p_ro.as_ref(), state, "ProgDefault", "")?;
    let di_ro = open_key_opt_checked(&base, r"RustyFilesCE.Archive\DefaultIcon")?;
    snapshot_owned_value_if_needed(di_ro.as_ref(), state, "ProgIcon", "")?;
    let pc_ro = open_key_opt_checked(&base, r"RustyFilesCE.Archive\shell\open\command")?;
    snapshot_owned_value_if_needed(pc_ro.as_ref(), state, "ProgCmd", "")?;
    let pa_ro = open_key_opt_checked(&base, r"RustyFilesCE.Archive\Application")?;
    snapshot_owned_value_if_needed(pa_ro.as_ref(), state, "ProgAppName", "ApplicationName")?;
    snapshot_owned_value_if_needed(pa_ro.as_ref(), state, "ProgAppIcon", "ApplicationIcon")?;
    snapshot_owned_value_if_needed(
        pa_ro.as_ref(),
        state,
        "ProgAppCompany",
        "ApplicationCompany",
    )?;

    let caps_ro = open_key_opt_checked(&CURRENT_USER, &caps_path)?;
    snapshot_owned_value_if_needed(caps_ro.as_ref(), state, "CapsAppName", "ApplicationName")?;
    snapshot_owned_value_if_needed(
        caps_ro.as_ref(),
        state,
        "CapsAppDesc",
        "ApplicationDescription",
    )?;
    let fa_ro = open_key_opt_checked(&CURRENT_USER, &fa_path)?;
    for (idx, ext) in ARCHIVE_EXTS.iter().enumerate() {
        snapshot_owned_value_if_needed(fa_ro.as_ref(), state, &format!("CapsFa_{idx}"), ext)?;
    }
    state.set_string("AppPriorSaved", "1")?;

    remove_value_checked(state, "Restoring_Prog")?;
    let p = base.create(PROGID)?;
    write_and_record_typed_value(&p, state, "ProgDefault", "", &Value::from(type_name()))?;
    let di = base.create(format!(r"{PROGID}\DefaultIcon"))?;
    let icon_val = make_expand_sz_value(r"%SystemRoot%\system32\zipfldr.dll");
    write_and_record_typed_value(&di, state, "ProgIcon", "", &icon_val)?;

    let prog_cmd = format!("\"{exe}\" \"%1\"");
    let pc = base.create(format!(r"{PROGID}\shell\open\command"))?;
    write_and_record_typed_value(&pc, state, "ProgCmd", "", &Value::from(prog_cmd.as_str()))?;

    let app = base.create(format!(r"{PROGID}\Application"))?;
    write_and_record_typed_value(
        &app,
        state,
        "ProgAppName",
        "ApplicationName",
        &Value::from("RustyFiles Community Enhanced"),
    )?;
    let app_icon = format!("\"{exe}\",0");
    write_and_record_typed_value(
        &app,
        state,
        "ProgAppIcon",
        "ApplicationIcon",
        &Value::from(app_icon.as_str()),
    )?;
    write_and_record_typed_value(
        &app,
        state,
        "ProgAppCompany",
        "ApplicationCompany",
        &Value::from("RustyFiles Community Enhanced"),
    )?;

    let empty_val = Value::from("");
    for (idx, e) in ARCHIVE_EXTS.iter().enumerate() {
        let owp = base.create(format!(r"{e}\OpenWithProgids"))?;
        write_and_record_typed_value(&owp, state, &format!("OwpVal_{idx}"), PROGID, &empty_val)?;
    }

    let caps = CURRENT_USER.create(&caps_path)?;
    write_and_record_typed_value(
        &caps,
        state,
        "CapsAppName",
        "ApplicationName",
        &Value::from("RustyFiles Community Enhanced"),
    )?;
    write_and_record_typed_value(
        &caps,
        state,
        "CapsAppDesc",
        "ApplicationDescription",
        &Value::from(crate::tr::tr("Hızlı dosya yöneticisi")),
    )?;
    let fa = CURRENT_USER.create(&fa_path)?;
    let progid_val = Value::from(PROGID);
    for (idx, e) in ARCHIVE_EXTS.iter().enumerate() {
        write_and_record_typed_value(&fa, state, &format!("CapsFa_{idx}"), e, &progid_val)?;
    }
    let reg_apps_rw = CURRENT_USER.create(&reg_apps_path)?;
    write_and_record_typed_value(
        &reg_apps_rw,
        state,
        "RegAppVal",
        APP_NAME,
        &Value::from(caps_path.as_str()),
    )?;
    Ok(())
}

fn unregister_app_for(classes_root: &str, state: &Key, baseline: &Key) -> anyhow::Result<()> {
    let base = CURRENT_USER.create(classes_root)?;
    if get_string_opt_checked(state, "AppPriorSaved")?.as_deref() == Some("1") {
        let mut restoring_prog =
            get_string_opt_checked(state, "Restoring_Prog")?.as_deref() == Some("1");
        if !restoring_prog {
            let cmd_unchanged = match (
                open_key_opt_checked(&base, r"RustyFilesCE.Archive\shell\open\command")?,
                get_value_opt_checked(state, "WrittenVal_ProgCmd")?,
            ) {
                (Some(ro), Some(exp)) => get_value_opt_checked(&ro, "")?
                    .as_ref()
                    .is_some_and(|live| live.ty() == exp.ty() && live == &exp),
                (None, _) => true,
                _ => false,
            };
            if cmd_unchanged {
                state.set_string("Restoring_Prog", "1")?;
                restoring_prog = true;
            }
        }
        if restoring_prog {
            let _ = restore_value_if_exact_match(
                &base,
                r"RustyFilesCE.Archive\shell\open\command",
                state,
                "ProgCmd",
                "",
            )?;
            let _ = restore_value_if_exact_match(
                &base,
                r"RustyFilesCE.Archive\DefaultIcon",
                state,
                "ProgIcon",
                "",
            )?;
            let _ = restore_value_if_exact_match(
                &base,
                r"RustyFilesCE.Archive\Application",
                state,
                "ProgAppName",
                "ApplicationName",
            )?;
            let _ = restore_value_if_exact_match(
                &base,
                r"RustyFilesCE.Archive\Application",
                state,
                "ProgAppIcon",
                "ApplicationIcon",
            )?;
            let _ = restore_value_if_exact_match(
                &base,
                r"RustyFilesCE.Archive\Application",
                state,
                "ProgAppCompany",
                "ApplicationCompany",
            )?;
            let _ = restore_value_if_exact_match(&base, PROGID, state, "ProgDefault", "")?;
            for pk in PROGID_KEYS.iter().rev() {
                let existed = prior_key_existed(baseline, "Classes", pk)?;
                prune_subkey_if_created_and_empty(&base, pk, existed)?;
            }
        }

        for (idx, e) in ARCHIVE_EXTS.iter().enumerate() {
            let owp_sub = format!(r"{e}\OpenWithProgids");
            let _ = restore_value_if_exact_match(
                &base,
                &owp_sub,
                state,
                &format!("OwpVal_{idx}"),
                PROGID,
            )?;
            let owp_existed = prior_key_existed(baseline, "Classes", &owp_sub)?;
            prune_subkey_if_created_and_empty(&base, &owp_sub, owp_existed)?;
            let ext_existed = prior_key_existed(baseline, "Classes", e)?;
            prune_subkey_if_created_and_empty(&base, e, ext_existed)?;
        }

        let root = software_root(classes_root);
        let reg_apps_path = format!(r"{root}\RegisteredApplications");
        let _ = restore_value_if_exact_match(
            &CURRENT_USER,
            &reg_apps_path,
            state,
            "RegAppVal",
            APP_NAME,
        )?;
        let reg_apps_existed = prior_key_existed(baseline, "HKCU", &reg_apps_path)?;
        prune_subkey_if_created_and_empty(&CURRENT_USER, &reg_apps_path, reg_apps_existed)?;

        let caps_path = format!(r"{root}\RustyFilesCE\Capabilities");
        let fa_path = format!(r"{caps_path}\FileAssociations");
        for (idx, e) in ARCHIVE_EXTS.iter().enumerate() {
            let _ = restore_value_if_exact_match(
                &CURRENT_USER,
                &fa_path,
                state,
                &format!("CapsFa_{idx}"),
                e,
            )?;
        }
        let fa_existed = prior_key_existed(baseline, "HKCU", &fa_path)?;
        prune_subkey_if_created_and_empty(&CURRENT_USER, &fa_path, fa_existed)?;

        let _ = restore_value_if_exact_match(
            &CURRENT_USER,
            &caps_path,
            state,
            "CapsAppName",
            "ApplicationName",
        )?;
        let _ = restore_value_if_exact_match(
            &CURRENT_USER,
            &caps_path,
            state,
            "CapsAppDesc",
            "ApplicationDescription",
        )?;
        let caps_existed = prior_key_existed(baseline, "HKCU", &caps_path)?;
        prune_subkey_if_created_and_empty(&CURRENT_USER, &caps_path, caps_existed)?;
    }
    Ok(())
}

fn app_registered(exe: &str, classes_root: &str) -> bool {
    verb_command(classes_root, &format!(r"{PROGID}\shell\open"))
        .is_some_and(|c| command_matches_exe(&c, exe))
        && CURRENT_USER
            .open(format!(
                r"{}\RegisteredApplications",
                software_root(classes_root)
            ))
            .and_then(|k| k.get_string(APP_NAME))
            .is_ok()
        && CURRENT_USER
            .open(format!(r"{classes_root}\{PROGID}\Application"))
            .and_then(|k| k.get_string("ApplicationName"))
            .is_ok()
        && CURRENT_USER
            .open(format!(r"{classes_root}\{PROGID}\shell\open\command"))
            .and_then(|k| k.get_string("DelegateExecute"))
            .is_err()
        && CURRENT_USER
            .open(format!(r"{classes_root}\{PROGID}"))
            .and_then(|k| k.get_string(""))
            .is_ok_and(|d| d == type_name())
        && CURRENT_USER
            .open(format!(
                r"{}\RustyFilesCE\Capabilities\FileAssociations",
                software_root(classes_root)
            ))
            .is_ok_and(|k| {
                ARCHIVE_EXTS
                    .iter()
                    .all(|e| k.get_string(e).is_ok_and(|p| p == PROGID))
            })
}

#[cfg(test)]
fn ours_for_exe(classes_root: &str, verb: &str, exe: &str) -> bool {
    verb_command(classes_root, verb).is_some_and(|v| command_matches_exe(&v, exe))
}

/// Removes legacy archive verb overrides ONLY when `{verb}\command` carries the exact default
/// `"<exe>" "%1"` `REG_SZ` value and empty/absent `DelegateExecute`, preserving any changed
/// arguments or foreign sibling keys/values and propagating cleanup errors (`B02-07`).
fn remove_archive_verbs_for_checked(exe: &str, classes_root: &str) -> anyhow::Result<bool> {
    let base = CURRENT_USER.create(classes_root)?;
    let expected_cmd = Value::from(format!("\"{exe}\" \"%1\"").as_str());
    let empty_del = Value::from("");
    let mut removed = false;
    for v in ARCHIVE_VERBS {
        let cmd_sub = format!(r"{v}\command");
        let Some(cmd_ro) = open_key_opt_checked(&base, &cmd_sub)? else {
            continue;
        };
        let live_cmd = get_value_opt_checked(&cmd_ro, "")?;
        let live_del = get_value_opt_checked(&cmd_ro, "DelegateExecute")?;
        drop(cmd_ro);
        if live_cmd.as_ref() != Some(&expected_cmd)
            || live_del.as_ref().is_some_and(|d| d != &empty_del)
        {
            continue;
        }
        let cmd_rw = base.create(&cmd_sub)?;
        remove_value_checked(&cmd_rw, "")?;
        if live_del.is_some() {
            remove_value_checked(&cmd_rw, "DelegateExecute")?;
        }
        drop(cmd_rw);
        prune_subkey_if_created_and_empty(&base, &cmd_sub, false)?;
        prune_subkey_if_created_and_empty(&base, v, false)?;
        removed = true;
    }
    Ok(removed)
}

/// Brings an older CE registration owned by `exe` up to date.
pub fn add_archives(exe: &str, classes_root: &str) -> bool {
    if !is_enabled_for(exe, classes_root) {
        return false;
    }
    let removed = remove_archive_verbs_for_checked(exe, classes_root).unwrap_or(false);
    let added = !app_registered(exe, classes_root) && register_app(exe, classes_root).is_ok();
    let mut class_verbs = false;
    if let (Ok(baseline), Ok(base), Ok(state)) = (
        open_or_create_shared_baseline(classes_root),
        CURRENT_USER.create(classes_root),
        CURRENT_USER.create(state_key_path(classes_root)),
    ) {
        let empty_del = Value::from("");
        for (slot, shell_name) in [
            (&FOLDER_SLOTS[3], "shell:RecycleBinFolder"),
            (&FOLDER_SLOTS[4], "shell:MyComputerFolder"),
        ] {
            if verb_command(classes_root, slot.verb_subkey).is_none_or(|c| c.trim().is_empty())
                && snapshot_slot_if_needed(&base, &state, &baseline, slot).is_ok()
            {
                let cmd_sub = format!(r"{}\command", slot.verb_subkey);
                if let Ok(k) = base.create(&cmd_sub) {
                    let cmd_val = Value::from(format!("\"{exe}\" \"{shell_name}\"").as_str());
                    let _ = remove_value_checked(&state, &format!("Restoring_{}", slot.tag));
                    class_verbs |= write_and_record_typed_value(
                        &k,
                        &state,
                        &format!("{}_Cmd", slot.tag),
                        "",
                        &cmd_val,
                    )
                    .is_ok()
                        && write_and_record_typed_value(
                            &k,
                            &state,
                            &format!("{}_Delegate", slot.tag),
                            "DelegateExecute",
                            &empty_del,
                        )
                        .is_ok();
                }
            }
        }
    }
    removed || added || class_verbs
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherHandler {
    /// The command it runs (`"E:\apps\fpilot\FPilot.exe" "%1"`).
    pub command: String,
    /// Its program, when the command names one.
    pub program: Option<PathBuf>,
    /// Whether that program is still on the disk.
    pub program_exists: bool,
}

/// The verb `Directory\shell` opens with for this user and that verb's command, when the user's own
/// classes have one that is not owned by this CE copy (upstream RustyFiles or third-party file managers
/// are reported as `Some(OtherHandler)` rather than mistaken for CE).
pub fn other_folder_handler(classes_root: &str) -> Option<OtherHandler> {
    let verb = CURRENT_USER
        .open(format!(r"{classes_root}\Directory\shell"))
        .and_then(|k| k.get_string(""))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "open".into());
    let command = verb_command(classes_root, &format!(r"Directory\shell\{verb}"))?;
    let active_ce = runtime_ce_exe_if_app_binary().or_else(|| read_owned_exe(classes_root));
    if let Some(ce_exe) = active_ce.as_deref() {
        if read_owned_exe(classes_root)
            .as_deref()
            .is_some_and(|owned| normalize_exe_identity(owned) == normalize_exe_identity(ce_exe))
            && command_matches_exe(&command, ce_exe)
        {
            return None;
        }
    }
    let program = program_of(&command);
    let program_exists = program.as_ref().is_some_and(|p| p.exists());
    Some(OtherHandler {
        command,
        program,
        program_exists,
    })
}

/// Puts our command in the place of another program's folder handler (`Directory\shell`), keeping
/// its prior typed values and key existence under `RustyFilesCE\FolderRegistration` to be restored
/// by [`disable_for`] ONLY if `Directory\shell\open\command` still equals CE's exact written value.
pub fn take_over_folders(exe: &str, classes_root: &str) -> anyhow::Result<()> {
    const DIR_KEYS: [&str; 4] = [
        "Directory",
        r"Directory\shell",
        r"Directory\shell\open",
        r"Directory\shell\open\command",
    ];
    let baseline = open_or_create_shared_baseline(classes_root)?;
    let base = CURRENT_USER.create(classes_root)?;
    let state = CURRENT_USER.create(state_key_path(classes_root))?;

    for dk in DIR_KEYS {
        record_prior_key_existence_once(&base, &baseline, "Classes", dk)?;
    }

    let cmd_ro = open_key_opt_checked(&base, r"Directory\shell\open\command")?;
    let live_cmd = match cmd_ro.as_ref() {
        Some(k) => get_value_opt_checked(k, "")?,
        None => None,
    };
    let already_saved = get_string_opt_checked(&state, "DirSaved")?.as_deref() == Some("1");
    let prev_written = get_value_opt_checked(&state, "WrittenVal_DirCmd")?;
    let keep_existing_snapshot = already_saved
        && match live_cmd.as_ref() {
            Some(v) => prev_written.as_ref() == Some(v),
            None => true,
        };

    if !keep_existing_snapshot {
        let shell_ro = open_key_opt_checked(&base, r"Directory\shell")?;
        snapshot_typed_value(shell_ro.as_ref(), &state, "DirShellDefault", "")?;
        snapshot_typed_value(cmd_ro.as_ref(), &state, "DirCmd", "")?;
        snapshot_typed_value(cmd_ro.as_ref(), &state, "DirDelegate", "DelegateExecute")?;
        state.set_string("DirSaved", "1")?;
    }

    let written = format!("\"{exe}\" \"%1\"");
    state.set_string("OptIn", "1")?;
    state.set_string("OwnedExe", exe)?;

    remove_value_checked(&state, "Restoring_Dir")?;
    let shell = base.create(r"Directory\shell")?;
    write_and_record_typed_value(&shell, &state, "DirShellDefault", "", &Value::from("open"))?;
    let cmd_rw = base.create(r"Directory\shell\open\command")?;
    write_and_record_typed_value(
        &cmd_rw,
        &state,
        "DirCmd",
        "",
        &Value::from(written.as_str()),
    )?;
    write_and_record_typed_value(
        &cmd_rw,
        &state,
        "DirDelegate",
        "DelegateExecute",
        &Value::from(""),
    )?;
    Ok(())
}

fn give_back_folders_for(classes_root: &str, state: &Key, baseline: &Key) -> anyhow::Result<()> {
    const DIR_KEYS: [&str; 4] = [
        "Directory",
        r"Directory\shell",
        r"Directory\shell\open",
        r"Directory\shell\open\command",
    ];
    if get_string_opt_checked(state, "DirSaved")?.as_deref() != Some("1") {
        return Ok(());
    }
    let base = CURRENT_USER.create(classes_root)?;
    let Some(expected_cmd) = get_value_opt_checked(state, "WrittenVal_DirCmd")? else {
        return Ok(());
    };
    let mut restoring = get_string_opt_checked(state, "Restoring_Dir")?.as_deref() == Some("1");
    if !restoring {
        let Some(cmd_ro) = open_key_opt_checked(&base, r"Directory\shell\open\command")? else {
            return Ok(());
        };
        let live_cmd = get_value_opt_checked(&cmd_ro, "")?;
        let live_del = get_value_opt_checked(&cmd_ro, "DelegateExecute")?;
        let expected_del = get_value_opt_checked(state, "WrittenVal_DirDelegate")?;
        drop(cmd_ro);

        // Exact `Value` check: if the user changed arguments on the same EXE, modified
        // `DelegateExecute`, or switched to another handler, preserve `Directory\shell` untouched!
        if live_cmd.as_ref() != Some(&expected_cmd) || live_del != expected_del {
            return Ok(());
        }
        state.set_string("Restoring_Dir", "1")?;
        restoring = true;
    }

    if restoring {
        let _ = restore_value_if_exact_match(
            &base,
            r"Directory\shell\open\command",
            state,
            "DirCmd",
            "",
        )?;
        let _ = restore_value_if_exact_match(
            &base,
            r"Directory\shell\open\command",
            state,
            "DirDelegate",
            "DelegateExecute",
        )?;
        let _ =
            restore_value_if_exact_match(&base, r"Directory\shell", state, "DirShellDefault", "")?;

        for dk in DIR_KEYS.iter().rev() {
            let existed = prior_key_existed(baseline, "Classes", dk)?;
            prune_subkey_if_created_and_empty(&base, dk, existed)?;
        }
    }
    Ok(())
}

/// Restores or removes ONLY unchanged registrations explicitly opted into by `exe`, leaving any
/// upstream RustyFiles installation or user-changed third-party handler untouched, and surfacing errors.
pub fn disable_for(exe: &str, classes_root: &str) -> anyhow::Result<()> {
    let Some(state) =
        open_existing_key_rw_opt_checked(&CURRENT_USER, &state_key_path(classes_root))?
    else {
        cleanup_ce_vendor_root_if_idle(classes_root)?;
        return Ok(());
    };
    let folder_opt_in = get_string_opt_checked(&state, "OptIn")?.as_deref() == Some("1");
    let app_opt_in = get_string_opt_checked(&state, "AppOptIn")?.as_deref() == Some("1");
    if !folder_opt_in && !app_opt_in {
        return Ok(());
    }
    let owned = get_string_opt_checked(&state, "OwnedExe")?.unwrap_or_default();
    if owned.trim().is_empty() || normalize_exe_identity(&owned) != normalize_exe_identity(exe) {
        return Ok(());
    }

    let base = CURRENT_USER.create(classes_root)?;
    let baseline = open_or_create_shared_baseline(classes_root)?;
    if folder_opt_in {
        for slot in &FOLDER_SLOTS {
            restore_slot_if_still_ours(&base, &state, &baseline, slot)?;
        }
        give_back_folders_for(classes_root, &state, &baseline)?;
        remove_archive_verbs_for_checked(exe, classes_root)?;
    }
    unregister_app_for(classes_root, &state, &baseline)?;
    drop(baseline);
    drop(state);

    remove_tree_checked(&CURRENT_USER, &state_key_path(classes_root))?;
    cleanup_ce_vendor_root_if_idle(classes_root)?;
    Ok(())
}

/// Disables CE folder/app registrations for the active CE binary (or the recorded CE owner in unit tests).
pub fn disable(classes_root: &str) -> anyhow::Result<()> {
    let Some(exe) = runtime_ce_exe_if_app_binary().or_else(|| read_cleanup_owned_exe(classes_root))
    else {
        cleanup_ce_vendor_root_if_idle(classes_root)?;
        return Ok(());
    };
    disable_for(&exe, classes_root)
}

/// True iff `exe` explicitly opted into CE folder handling and `Folder\shell\open\command` still points to `exe`.
pub fn is_enabled_for(exe: &str, classes_root: &str) -> bool {
    let Some(owned) = read_owned_exe(classes_root) else {
        return false;
    };
    if normalize_exe_identity(&owned) != normalize_exe_identity(exe) {
        return false;
    }
    verb_command(classes_root, r"Folder\shell\open").is_some_and(|v| command_matches_exe(&v, exe))
}

pub fn is_enabled(classes_root: &str) -> bool {
    let Some(exe) = runtime_ce_exe_if_app_binary().or_else(|| read_owned_exe(classes_root)) else {
        return false;
    };
    is_enabled_for(&exe, classes_root)
}

/// The exe our CE `Folder\shell\open` command points at (`None` when CE has not opted in or another handler owns it).
pub fn registered_exe(classes_root: &str) -> Option<PathBuf> {
    let owned = read_owned_exe(classes_root)?;
    let v = verb_command(classes_root, r"Folder\shell\open")?;
    command_matches_exe(&v, &owned)
        .then(|| program_of(&v))
        .flatten()
}

/// While THIS CE installation opted in as default file manager, re-points a stale missing CE exe path
/// (or a lost `open` verb when `explore` still matches CE's recorded `OwnedExe`) to `current`.
/// Never hijacks upstream RustyFiles or another handler when CE was not opted in.
pub fn heal(current: &str, classes_root: &str) -> bool {
    if !Path::new(current).exists() {
        return false;
    }
    let Some(owned) = read_owned_exe(classes_root) else {
        return false;
    };
    match registered_exe(classes_root) {
        Some(old) if !old.exists() => enable(current, classes_root).is_ok(),
        Some(_) => false,
        None if verb_command(classes_root, r"Folder\shell\explore")
            .is_some_and(|c| command_matches_exe(&c, &owned)) =>
        {
            enable(current, classes_root).is_ok()
        }
        None => false,
    }
}

/// True when the argument should be handed back to Explorer (shell namespaces, non-folders).
pub fn should_forward_to_explorer(arg: &str) -> bool {
    let a = arg.trim().trim_matches('"');
    !a.is_empty() && (a.starts_with("::") || a.starts_with("shell:") || !Path::new(a).is_dir())
}

/// Opens a place of the shell (`::{CLSID}`, `shell:...`) in File Explorer through Explorer's own
/// "open in new window" verb, whose handler is Explorer's and never ours.
pub fn open_place_in_explorer(arg: &str) -> bool {
    use windows::Win32::UI::Shell::{
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows::core::{PCWSTR, w};
    let file = crate::wide::wide(arg.trim().trim_matches('"'));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("opennewwindow"),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL.0,
        ..Default::default()
    };
    crate::shell::ensure_com();
    unsafe { ShellExecuteExW(&mut info) }.is_ok()
}

/// Whether `arg` names a place of the shell rather than a path (`::{CLSID}...`, `shell:...`).
pub fn is_shell_place(arg: &str) -> bool {
    let a = arg.trim().trim_matches('"');
    a.starts_with("::") || a.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("shell:"))
}

fn forward_log() -> PathBuf {
    std::env::temp_dir().join("rustyfiles-forward.txt")
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

pub fn forwarded_recently(arg: &str) -> bool {
    forwarded_within(&forward_log(), arg, now_ms(), 5_000)
}

pub fn note_forward(arg: &str) {
    note_in(&forward_log(), arg, now_ms());
}

fn forwarded_within(log: &Path, arg: &str, now: u128, window_ms: u128) -> bool {
    let Ok(text) = std::fs::read_to_string(log) else {
        return false;
    };
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .any(|(t, a)| {
            a == arg
                && t.parse::<u128>()
                    .is_ok_and(|t| now.saturating_sub(t) <= window_ms)
        })
}

fn note_in(log: &Path, arg: &str, now: u128) {
    let old = std::fs::read_to_string(log).unwrap_or_default();
    let mut lines: Vec<&str> = old.lines().filter(|l| !l.is_empty()).collect();
    let keep = lines.len().saturating_sub(7);
    lines.drain(..keep);
    let mut out: String = lines.iter().map(|l| format!("{l}\n")).collect();
    out.push_str(&format!("{now}\t{arg}\n"));
    let _ = std::fs::write(log, out);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_programs_folder_handler_is_seen_taken_over_and_given_back() {
        let root = format!(
            r"Software\rustyfiles-test-handler-{}\Classes",
            std::process::id()
        );
        let _ = CURRENT_USER.remove_tree(software_root(&root));
        let base = CURRENT_USER.create(&root).unwrap();
        assert_eq!(other_folder_handler(&root), None, "nothing there");
        base.create(r"Directory\shell")
            .unwrap()
            .set_string("", "open")
            .unwrap();
        base.create(r"Directory\shell\open\command")
            .unwrap()
            .set_string("", r#""E:\apps\fpilot\FPilot.exe" "%1""#)
            .unwrap();
        let h = other_folder_handler(&root).unwrap();
        assert_eq!(h.program, Some(PathBuf::from(r"E:\apps\fpilot\FPilot.exe")));
        take_over_folders(r"C:\x\rustyfiles.exe", &root).unwrap();
        assert_eq!(other_folder_handler(&root), None, "ours now");
        take_over_folders(r"C:\x\rustyfiles.exe", &root).unwrap();
        disable_for(r"C:\x\rustyfiles.exe", &root).unwrap();
        assert_eq!(
            other_folder_handler(&root).map(|h| h.command),
            Some(r#""E:\apps\fpilot\FPilot.exe" "%1""#.to_string()),
            "the first program's own command back"
        );
        let _ = CURRENT_USER.remove_tree(software_root(&root));
    }

    #[test]
    fn enable_disable_in_scratch_key() {
        let root = format!(r"Software\rustyfiles-test-{}\Classes", std::process::id());
        let _ =
            CURRENT_USER.remove_tree(format!(r"Software\rustyfiles-test-{}", std::process::id()));
        enable(r"C:\x\rustyfiles.exe", &root).unwrap();
        assert!(is_enabled(&root));
        assert!(is_enabled_for(r"C:\x\rustyfiles.exe", &root));
        assert!(!is_enabled_for(r"C:\other-install\rustyfiles.exe", &root));
        let k = CURRENT_USER
            .open(format!(r"{root}\{WIN_E_CLSID}\shell\opennewwindow\command"))
            .unwrap();
        assert_eq!(k.get_string("").unwrap(), "\"C:\\x\\rustyfiles.exe\"");
        assert!(
            !ARCHIVE_VERBS
                .iter()
                .any(|v| ours_for_exe(&root, v, r"C:\x\rustyfiles.exe"))
        );
        assert!(app_registered(r"C:\x\rustyfiles.exe", &root));
        let fa = CURRENT_USER
            .open(format!(
                r"Software\rustyfiles-test-{}\RustyFilesCE\Capabilities\FileAssociations",
                std::process::id()
            ))
            .unwrap();
        assert_eq!(fa.get_string(".zip").unwrap(), PROGID);
        let base = CURRENT_USER.create(&root).unwrap();
        set_command(
            &base,
            &format!(r"{}\command", ARCHIVE_VERBS[1]),
            r#""C:\x\rustyfiles.exe" "%1""#,
        )
        .unwrap();
        assert!(add_archives(r"C:\x\rustyfiles.exe", &root));
        assert!(!ours_for_exe(
            &root,
            ARCHIVE_VERBS[1],
            r"C:\x\rustyfiles.exe"
        ));
        assert!(!add_archives(r"C:\x\rustyfiles.exe", &root));
        let _ = base.remove_tree(r"Folder\shell\open\command");
        assert!(!is_enabled(&root));
        let me = std::env::current_exe().unwrap().display().to_string();
        assert!(heal(&me, &root));
        assert!(is_enabled_for(&me, &root));
        disable_for(&me, &root).unwrap();
        assert!(!is_enabled(&root));
        assert!(!app_registered(&me, &root));
        assert!(CURRENT_USER.open(format!(r"{root}\{PROGID}")).is_err());
        set_command(
            &base,
            &format!(r"{}\command", ARCHIVE_VERBS[0]),
            r"C:\7z\7zFM.exe %1",
        )
        .unwrap();
        disable(&root).unwrap();
        assert!(
            CURRENT_USER
                .open(format!(r"{root}\{}\command", ARCHIVE_VERBS[0]))
                .is_ok()
        );
        let _ =
            CURRENT_USER.remove_tree(format!(r"Software\rustyfiles-test-{}", std::process::id()));
        assert!(should_forward_to_explorer(
            "::{26EE0668-A00A-44D7-9371-BEB064C98683}"
        ));
        assert!(is_shell_place("::{26EE0668-A00A-44D7-9371-BEB064C98683}"));
        assert!(is_shell_place(
            "\"shell:::{26EE0668-A00A-44D7-9371-BEB064C98683}\""
        ));
        assert!(is_shell_place("Shell:Fonts"));
        assert!(!is_shell_place(r"C:\Users"));
        assert!(!is_shell_place(r"\\nas\share"));
        assert!(!should_forward_to_explorer(r"C:\Windows"));
    }

    #[test]
    fn heals_a_missing_exe() {
        let root = format!(r"Software\rustyfiles-heal-{}\Classes", std::process::id());
        let _ =
            CURRENT_USER.remove_tree(format!(r"Software\rustyfiles-heal-{}", std::process::id()));
        let me = std::env::current_exe().unwrap().display().to_string();
        enable(r"C:\yok\rustyfiles.exe", &root).unwrap();
        assert_eq!(
            registered_exe(&root),
            Some(PathBuf::from(r"C:\yok\rustyfiles.exe"))
        );
        let fake = std::env::temp_dir().join(format!("rustyfiles-heal-{}.exe", std::process::id()));
        std::fs::copy(&me, &fake).unwrap();
        assert!(heal(&fake.display().to_string(), &root));
        assert_eq!(registered_exe(&root), Some(fake.clone()));
        assert!(!heal(&fake.display().to_string(), &root));
        let _ =
            CURRENT_USER.remove_tree(format!(r"Software\rustyfiles-heal-{}", std::process::id()));
        let _ = std::fs::remove_file(&fake);
    }

    #[test]
    fn forward_loop_guard() {
        let log = std::env::temp_dir().join(format!("rf-fwd-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&log);
        assert!(!forwarded_within(&log, r"\\nas", 1_000, 5_000));
        note_in(&log, r"\\nas", 1_000);
        assert!(forwarded_within(&log, r"\\nas", 4_000, 5_000));
        assert!(!forwarded_within(&log, r"\\nas", 9_000, 5_000));
        assert!(!forwarded_within(&log, r"\\other", 2_000, 5_000));
        for i in 0..20 {
            note_in(&log, &format!("x{i}"), 2_000 + i);
        }
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 8);
        let _ = std::fs::remove_file(&log);
    }

    #[test]
    fn b03_04_capabilities_rollback_preserves_typed_values_foreign_siblings_empty_keys_edits_and_retries()
     {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
                string_sd: *const u16,
                revision: u32,
                out_sd: *mut *mut std::ffi::c_void,
                out_size: *mut u32,
            ) -> i32;
            fn RegOpenKeyExW(
                hkey: isize,
                subkey: *const u16,
                options: u32,
                sam_desired: u32,
                out_key: *mut isize,
            ) -> i32;
            fn RegSetValueExW(
                hkey: isize,
                value_name: *const u16,
                reserved: u32,
                dw_type: u32,
                lp_data: *const u8,
                cb_data: u32,
            ) -> i32;
            fn RegSetKeySecurity(hkey: isize, sec_info: u32, sd: *mut std::ffi::c_void) -> i32;
            fn RegCloseKey(hkey: isize) -> i32;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LocalFree(hmem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        }

        const HKEY_CURRENT_USER_RAW: isize = -0x7FFF_FFFFisize; // 0x80000001u32 as i32 as isize
        const KEY_SET_VALUE_ACCESS: u32 = 0x0002;
        const WRITE_DAC_ACCESS: u32 = 0x0004_0000;
        const DACL_SECURITY_INFORMATION_FLAG: u32 = 0x0000_0004;
        const REG_BINARY_TY: u32 = 3;
        const REG_MULTI_SZ_TY: u32 = 7;

        fn set_raw_hkcu_value(subkey: &str, value_name: &str, reg_type: u32, bytes: &[u8]) {
            let wsub: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
            let wval: Vec<u16> = value_name.encode_utf16().chain(Some(0)).collect();
            unsafe {
                let mut hk: isize = 0;
                assert_eq!(
                    RegOpenKeyExW(
                        HKEY_CURRENT_USER_RAW,
                        wsub.as_ptr(),
                        0,
                        KEY_SET_VALUE_ACCESS,
                        &mut hk
                    ),
                    0,
                    "RegOpenKeyExW(KEY_SET_VALUE) failed for {subkey}"
                );
                let rc = RegSetValueExW(
                    hk,
                    wval.as_ptr(),
                    0,
                    reg_type,
                    bytes.as_ptr(),
                    bytes.len() as u32,
                );
                let _ = RegCloseKey(hk);
                assert_eq!(
                    rc, 0,
                    "RegSetValueExW failed on {subkey}\\{value_name}: {rc}"
                );
            }
        }

        fn apply_dacl_to_hkcu_subkey(subkey: &str, sddl: &str) {
            let wsub: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
            let wsddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
            unsafe {
                let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
                assert_ne!(
                    ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        wsddl.as_ptr(),
                        1,
                        &mut sd,
                        std::ptr::null_mut(),
                    ),
                    0,
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW failed for {sddl}"
                );
                let mut hk: isize = 0;
                let open_rc = RegOpenKeyExW(
                    HKEY_CURRENT_USER_RAW,
                    wsub.as_ptr(),
                    0,
                    WRITE_DAC_ACCESS,
                    &mut hk,
                );
                if open_rc != 0 {
                    let _ = LocalFree(sd);
                    panic!("RegOpenKeyExW(WRITE_DAC) failed on {subkey}: {open_rc}");
                }
                let rc = RegSetKeySecurity(hk, DACL_SECURITY_INFORMATION_FLAG, sd);
                let _ = RegCloseKey(hk);
                let _ = LocalFree(sd);
                assert_eq!(rc, 0, "RegSetKeySecurity failed on {subkey}: {rc}");
            }
        }

        struct DaclResetGuard(Option<String>);
        impl DaclResetGuard {
            fn lock(subkey: &str, sddl: &str) -> Self {
                apply_dacl_to_hkcu_subkey(subkey, sddl);
                Self(Some(subkey.to_string()))
            }
            fn unlock(&mut self) {
                if let Some(sub) = self.0.take() {
                    apply_dacl_to_hkcu_subkey(&sub, "D:(A;OICI;KA;;;WD)");
                }
            }
        }
        impl Drop for DaclResetGuard {
            fn drop(&mut self) {
                if let Some(sub) = self.0.take() {
                    let wsub: Vec<u16> = sub.encode_utf16().chain(Some(0)).collect();
                    let wsddl: Vec<u16> =
                        "D:(A;OICI;KA;;;WD)".encode_utf16().chain(Some(0)).collect();
                    unsafe {
                        let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
                        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                            wsddl.as_ptr(),
                            1,
                            &mut sd,
                            std::ptr::null_mut(),
                        ) != 0
                        {
                            let mut hk: isize = 0;
                            if RegOpenKeyExW(
                                HKEY_CURRENT_USER_RAW,
                                wsub.as_ptr(),
                                0,
                                WRITE_DAC_ACCESS,
                                &mut hk,
                            ) == 0
                            {
                                let _ = RegSetKeySecurity(hk, DACL_SECURITY_INFORMATION_FLAG, sd);
                                let _ = RegCloseKey(hk);
                            }
                            let _ = LocalFree(sd);
                        }
                    }
                }
            }
        }

        fn snapshot_hkcu_tree(
            root_path: &str,
        ) -> anyhow::Result<Vec<(String, Vec<(String, String)>)>> {
            fn walk(
                base: &str,
                rel: &str,
                out: &mut Vec<(String, Vec<(String, String)>)>,
            ) -> anyhow::Result<()> {
                let full = if rel.is_empty() {
                    base.to_string()
                } else {
                    format!(r"{base}\{rel}")
                };
                let k = CURRENT_USER.open(&full).map_err(|e| {
                    anyhow::anyhow!("snapshot_hkcu_tree failed opening '{full}': {e}")
                })?;
                let mut vals: Vec<(String, String)> = Vec::new();
                for (name, val) in k.values().map_err(|e| {
                    anyhow::anyhow!("snapshot_hkcu_tree failed enumerating values of '{full}': {e}")
                })? {
                    let hex: String = val.iter().map(|b| format!("{b:02x}")).collect();
                    vals.push((name, format!("{:?}:{hex}", val.ty())));
                }
                vals.sort();
                out.push((rel.to_string(), vals));
                let mut children: Vec<String> = k
                    .keys()
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "snapshot_hkcu_tree failed enumerating subkeys of '{full}': {e}"
                        )
                    })?
                    .collect();
                children.sort();
                for child in children {
                    let child_rel = if rel.is_empty() {
                        child
                    } else {
                        format!(r"{rel}\{child}")
                    };
                    walk(base, &child_rel, out)?;
                }
                Ok(())
            }
            let mut out = Vec::new();
            walk(root_path, "", &mut out)?;
            Ok(out)
        }

        // Disposable scratch hive under HKCU — never touches real HKCU\Software\Classes or HKCU\Software\RustyFilesCE.
        let hive = format!(r"Software\rustyfiles-ce-b03-04-{}", std::process::id());
        let _ = CURRENT_USER.remove_tree(&hive);
        struct HiveGuard(String);
        impl Drop for HiveGuard {
            fn drop(&mut self) {
                let _ = CURRENT_USER.remove_tree(&self.0);
            }
        }
        let _hive_guard = HiveGuard(hive.clone());

        let classes = format!(r"{hive}\Classes");
        let caps_path = format!(r"{hive}\RustyFilesCE\Capabilities");
        let fa_path = format!(r"{caps_path}\FileAssociations");
        let ce_exe = r"C:\ce-b03-04\rustyfiles.exe";

        // --- Sub-case 1: Pre-existing values of different REG_* types, unknown sibling values & subkeys,
        //     pre-existing empty key, denied write + denied enumeration during rollback, safe retry, and
        //     idempotent repeated cleanup ---
        {
            let _ = CURRENT_USER.remove_tree(&hive);
            CURRENT_USER.create(&classes).unwrap();

            let caps = CURRENT_USER.create(&caps_path).unwrap();
            // Owned target names seeded with non-REG_SZ types (`REG_EXPAND_SZ`, `REG_DWORD`):
            caps.set_expand_string("ApplicationName", r"%ProgramFiles%\PriorSuite\PriorApp")
                .unwrap();
            caps.set_u32("ApplicationDescription", 0x00C0_FFEE).unwrap();
            // Unknown sibling value on Capabilities:
            caps.set_u32("CustomForeignFlag", 7).unwrap();
            // Unknown non-empty sibling subkey under Capabilities:
            CURRENT_USER
                .create(format!(r"{caps_path}\URLAssociations"))
                .unwrap()
                .set_string("sftp", "PriorSuite.SftpUrl")
                .unwrap();
            // Pre-existing EMPTY sibling subkeys under Capabilities and RustyFilesCE:
            CURRENT_USER
                .create(format!(r"{caps_path}\EmptyPreExistingChild"))
                .unwrap();
            CURRENT_USER
                .create(format!(r"{hive}\RustyFilesCE\EmptyVendorChild"))
                .unwrap();

            let fa = CURRENT_USER.create(&fa_path).unwrap();
            // Owned archive extensions seeded with `REG_SZ`, `REG_BINARY`, and `REG_MULTI_SZ`
            // (leaving `.tar`..`.tbz` absent before CE so rollback must remove those 6 and restore these 3):
            fa.set_string(".zip", "PriorSuite.Zip").unwrap();
            set_raw_hkcu_value(
                &fa_path,
                ".7z",
                REG_BINARY_TY,
                &[0xDE, 0xAD, 0xBE, 0xEF, 0x42],
            );
            let multi_sz_utf16: Vec<u8> = "Prior7zA\0Prior7zB\0\0"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            set_raw_hkcu_value(&fa_path, ".rar", REG_MULTI_SZ_TY, &multi_sz_utf16);
            // Unknown foreign sibling value in FileAssociations:
            fa.set_string(".iso", "PriorSuite.Iso").unwrap();

            let seeded_baseline = snapshot_hkcu_tree(&hive).unwrap();

            // Register twice (`enable` -> `enable`) to verify re-registration keeps original pre-CE typed baseline:
            enable(ce_exe, &classes).unwrap();
            enable(ce_exe, &classes).unwrap();
            assert_eq!(
                CURRENT_USER
                    .open(&caps_path)
                    .unwrap()
                    .get_string("ApplicationName")
                    .unwrap(),
                "RustyFiles Community Enhanced"
            );
            assert_eq!(
                CURRENT_USER
                    .open(&fa_path)
                    .unwrap()
                    .get_string(".zip")
                    .unwrap(),
                PROGID
            );
            assert_eq!(
                CURRENT_USER
                    .open(&fa_path)
                    .unwrap()
                    .get_string(".tar")
                    .unwrap(),
                PROGID
            );

            // 1a. Deny `KEY_SET_VALUE` (`0x0002`) on `FileAssociations` -> cleanup MUST fail with `Err` and retain retry state:
            let mut fa_write_deny =
                DaclResetGuard::lock(&fa_path, "D:P(D;;0x0002;;;WD)(A;;0xF003D;;;WD)");
            let err_write = disable_for(ce_exe, &classes);
            fa_write_deny.unlock();
            assert!(
                err_write.is_err(),
                "denied write on FileAssociations must surface an error rather than silently succeeding"
            );
            assert!(
                CURRENT_USER.open(state_key_path(&classes)).is_ok(),
                "FolderRegistration retry state must remain intact after failed cleanup"
            );

            // 1b. Deny `KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS` (`0x0009`) on `Capabilities`
            //     (after `FileAssociations` values roll back first!) -> cleanup MUST fail with `Err` and retain retry state:
            let mut caps_enum_deny =
                DaclResetGuard::lock(&caps_path, "D:P(D;;0x0009;;;WD)(A;;0xF0036;;;WD)");
            let err_enum = disable_for(ce_exe, &classes);
            caps_enum_deny.unlock();
            assert!(
                err_enum.is_err(),
                "denied read/enumeration on Capabilities must surface an error and retain retry state"
            );
            assert!(
                CURRENT_USER.open(state_key_path(&classes)).is_ok(),
                "FolderRegistration retry state must survive mid-Capabilities failure"
            );

            // 1c. Retry cleanup after access is restored -> exact typed values, siblings, and empty keys restored!
            disable_for(ce_exe, &classes).unwrap();
            assert_eq!(
                snapshot_hkcu_tree(&hive).unwrap(),
                seeded_baseline,
                "retry after denied access must restore exact REG_EXPAND_SZ/REG_DWORD/REG_BINARY/REG_MULTI_SZ values, siblings, and empty keys"
            );

            // 1d. Repeated cleanups are safe idempotent no-ops:
            disable_for(ce_exe, &classes).unwrap();
            disable(&classes).unwrap();
            assert_eq!(snapshot_hkcu_tree(&hive).unwrap(), seeded_baseline);
        }

        // --- Sub-case 2: Pre-existing EMPTY `Capabilities\FileAssociations` key survives standalone
        //     `register_app` -> `disable_for` -> repeated `disable_for` ---
        {
            let _ = CURRENT_USER.remove_tree(&hive);
            CURRENT_USER.create(&classes).unwrap();
            CURRENT_USER.create(&fa_path).unwrap(); // Empty FileAssociations, Capabilities, and RustyFilesCE!
            let empty_fa_baseline = snapshot_hkcu_tree(&hive).unwrap();

            register_app(ce_exe, &classes).unwrap();
            assert_eq!(
                CURRENT_USER
                    .open(&fa_path)
                    .unwrap()
                    .get_string(".7z")
                    .unwrap(),
                PROGID
            );

            disable_for(ce_exe, &classes).unwrap();
            assert_eq!(
                snapshot_hkcu_tree(&hive).unwrap(),
                empty_fa_baseline,
                "pre-existing empty Capabilities\\FileAssociations key must survive rollback empty"
            );
            disable_for(ce_exe, &classes).unwrap();
            assert_eq!(snapshot_hkcu_tree(&hive).unwrap(), empty_fa_baseline);
        }

        // --- Sub-case 3: Clean hive prunes CE-created Capabilities/RustyFilesCE completely, while later
        //     external edits (content edit, REG_* type change with identical text, and new sibling) survive ---
        {
            // 3a. Clean hive full pruning:
            let _ = CURRENT_USER.remove_tree(&hive);
            CURRENT_USER.create(&classes).unwrap();
            let clean_baseline = snapshot_hkcu_tree(&hive).unwrap();

            register_app(ce_exe, &classes).unwrap();
            assert!(CURRENT_USER.open(&fa_path).is_ok());
            disable_for(ce_exe, &classes).unwrap();
            assert_eq!(
                snapshot_hkcu_tree(&hive).unwrap(),
                clean_baseline,
                "CE-created Capabilities, FileAssociations, and RustyFilesCE keys must prune completely when empty"
            );

            // 3b. Later external edits after `enable`:
            CURRENT_USER
                .create(&caps_path)
                .unwrap()
                .set_expand_string("ApplicationName", r"%SystemRoot%\OriginalAppName")
                .unwrap();
            enable(ce_exe, &classes).unwrap();

            // External edits:
            // 1) Content edit on ApplicationDescription:
            CURRENT_USER
                .create(&caps_path)
                .unwrap()
                .set_string("ApplicationDescription", "User Customized Description")
                .unwrap();
            // 2) Type-only edit on `.zip` (`REG_EXPAND_SZ` with identical text `PROGID`):
            CURRENT_USER
                .create(&fa_path)
                .unwrap()
                .set_expand_string(".zip", PROGID)
                .unwrap();
            // 3) Content edit on `.7z` + newly added foreign sibling `.cab`:
            let fa_ext = CURRENT_USER.create(&fa_path).unwrap();
            fa_ext.set_string(".7z", "External.7zProgId").unwrap();
            fa_ext.set_string(".cab", "External.CabProgId").unwrap();

            disable_for(ce_exe, &classes).unwrap();
            disable_for(ce_exe, &classes).unwrap();

            let caps_after = CURRENT_USER.open(&caps_path).unwrap();
            let restored_name = caps_after.get_value("ApplicationName").unwrap();
            assert_eq!(
                restored_name.ty(),
                Type::ExpandString,
                "unchanged ApplicationName must restore exact prior REG_EXPAND_SZ type"
            );
            assert_eq!(
                restored_name,
                make_expand_sz_value(r"%SystemRoot%\OriginalAppName"),
                "unchanged ApplicationName must restore exact unexpanded REG_EXPAND_SZ bytes"
            );
            assert_eq!(
                caps_after.get_string("ApplicationDescription").unwrap(),
                "User Customized Description",
                "externally edited ApplicationDescription must survive untouched"
            );

            let fa_after = CURRENT_USER.open(&fa_path).unwrap();
            let edited_zip = fa_after.get_value(".zip").unwrap();
            assert_eq!(
                edited_zip.ty(),
                Type::ExpandString,
                "type-edited .zip (REG_EXPAND_SZ vs written REG_SZ) must NOT be deleted"
            );
            assert_eq!(
                edited_zip,
                make_expand_sz_value(PROGID),
                "type-edited .zip must retain exact external REG_EXPAND_SZ payload"
            );
            assert_eq!(fa_after.get_string(".7z").unwrap(), "External.7zProgId");
            assert_eq!(fa_after.get_string(".cab").unwrap(), "External.CabProgId");
            for unchanged_ext in [
                ".rar", ".tar", ".tgz", ".txz", ".tzst", ".tbz2", ".tbz", ".gz", ".bz2", ".xz",
                ".zst",
            ] {
                assert!(
                    get_value_opt_checked(&fa_after, unchanged_ext)
                        .unwrap()
                        .is_none(),
                    "unchanged CE-owned FileAssociations value {unchanged_ext} must be removed"
                );
            }
            assert!(CURRENT_USER.open(state_key_path(&classes)).is_err());
            assert!(
                CURRENT_USER
                    .open(shared_baseline_key_path(&classes))
                    .is_err()
            );
        }

        // --- Sub-case 4: Denied access on pre-existing Capabilities during registration fails closed ---
        {
            let _ = CURRENT_USER.remove_tree(&hive);
            CURRENT_USER.create(&classes).unwrap();
            CURRENT_USER
                .create(&caps_path)
                .unwrap()
                .set_string("PreExistingProtected", "DoNotOverwrite")
                .unwrap();
            let before_denied_reg = snapshot_hkcu_tree(&hive).unwrap();

            let mut reg_deny =
                DaclResetGuard::lock(&caps_path, "D:P(D;;0x0009;;;WD)(A;;0xF0036;;;WD)");
            let reg_res = register_app(ce_exe, &classes);
            let en_res = enable(ce_exe, &classes);
            reg_deny.unlock();

            assert!(
                reg_res.is_err(),
                "register_app must fail closed when Capabilities read/enum is denied"
            );
            assert!(
                en_res.is_err(),
                "enable must fail closed when Capabilities read/enum is denied"
            );
            assert_eq!(
                snapshot_hkcu_tree(&hive).unwrap(),
                before_denied_reg,
                "failed registration under denied access must leave hive untouched"
            );
        }

        // --- Sub-case 5: v1.3.0 RecycleBin/ThisPC shell class verbs and 13 archive extensions round-trip & preserve foreign verbs ---
        {
            let _ = CURRENT_USER.remove_tree(&hive);
            let cbase = CURRENT_USER.create(&classes).unwrap();
            cbase
                .create(format!(r"{RECYCLE_BIN_CLSID}\shell\open\command"))
                .unwrap()
                .set_string("", r"C:\Foreign\BinMgr.exe")
                .unwrap();
            let baseline = snapshot_hkcu_tree(&hive).unwrap();

            enable(ce_exe, &classes).unwrap();
            assert_eq!(
                verb_command(&classes, &format!(r"{RECYCLE_BIN_CLSID}\shell\open")).as_deref(),
                Some(r#""C:\ce-b03-04\rustyfiles.exe" "shell:RecycleBinFolder""#)
            );
            assert_eq!(
                verb_command(&classes, &format!(r"{THIS_PC_CLSID}\shell\open")).as_deref(),
                Some(r#""C:\ce-b03-04\rustyfiles.exe" "shell:MyComputerFolder""#)
            );
            for ext in [".gz", ".bz2", ".xz", ".zst"] {
                assert_eq!(
                    CURRENT_USER
                        .open(&fa_path)
                        .unwrap()
                        .get_string(ext)
                        .unwrap(),
                    PROGID
                );
            }

            disable_for(ce_exe, &classes).unwrap();
            assert_eq!(
                snapshot_hkcu_tree(&hive).unwrap(),
                baseline,
                "prior RecycleBin handler restored and ThisPC/13 archive exts pruned"
            );
            let _ = CURRENT_USER.remove_tree(&hive);
        }
    }
}
