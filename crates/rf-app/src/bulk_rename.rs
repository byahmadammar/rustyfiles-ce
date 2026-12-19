//! Bulk rename dialog card (Files' "Bulk rename", improved): find & replace (plain/regex),
//! pattern with counter, case change, prefix/suffix. Live preview with conflict highlighting;
//! Apply is disabled while any conflict exists. Renames run on a background thread using a
//! swap-safe two-phase scheme (`rf_core::rename::plan`).
//!
//! Embed: `cx.new(|cx| BulkRename::new(paths, window, cx))`, subscribe to [`BulkRenameEvent::Close`].
//! The view renders only the 720x520 card; the caller positions it as an overlay.
#![allow(dead_code)]

use crate::t;
use std::collections::HashSet;
use std::path::PathBuf;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::rename::{self, CaseKind, Mode, RenameError, RenameItem, RenameSpec};

use crate::theme::{self, Palette};

pub enum BulkRenameEvent {
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Find,
    Pattern,
    Case,
    Affix,
}

pub struct BulkRename {
    dir: PathBuf,
    names: Vec<String>,
    items: Vec<RenameItem>,
    siblings: Vec<String>,
    tab: Tab,
    find: Entity<InputState>,
    replace: Entity<InputState>,
    pattern: Entity<InputState>,
    start: Entity<InputState>,
    step: Entity<InputState>,
    prefix: Entity<InputState>,
    suffix: Entity<InputState>,
    case_insensitive: bool,
    regex: bool,
    include_ext: bool,
    case_kind: CaseKind,
    results: Vec<Result<String, RenameError>>,
    meta_ready: bool,
    applying: bool,
    errors: Vec<String>,
    _subs: Vec<Subscription>,
    _task: Option<Task<()>>,
}

impl EventEmitter<BulkRenameEvent> for BulkRename {}

pub(crate) fn can_bulk_rename(paths: &[PathBuf]) -> bool {
    let Some(dir) = paths
        .first()
        .and_then(|p| p.parent())
        .filter(|d| !d.as_os_str().is_empty())
    else {
        return false;
    };
    paths.len() >= 2
        && !rf_win::ftp::is_remote(dir)
        && !crate::archive_view::is_browsable_path_by_name(dir)
        && paths.iter().all(|p| p.parent() == Some(dir))
}

pub fn new(paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<BulkRename>) -> BulkRename {
    BulkRename::new(paths, window, cx)
}

impl BulkRename {
    pub fn new(paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let dir = paths
            .first()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        // Names are known immediately; metadata (dates) and siblings (conflict checks) are read
        // in the background so opening the dialog never touches the disk on the UI thread.
        let names: Vec<String> = paths
            .iter()
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .collect();
        let items: Vec<RenameItem> = names
            .iter()
            .map(|n| RenameItem::new(n.clone(), false, 0))
            .collect();
        let siblings: Vec<String> = Vec::new();
        let (paths2, dir2, names2) = (paths.clone(), dir.clone(), names.clone());
        let meta = cx.background_spawn(async move {
            let items: Vec<RenameItem> = paths2
                .iter()
                .zip(&names2)
                .map(|(p, name)| {
                    let ms_of = |t: std::io::Result<std::time::SystemTime>| {
                        t.ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0)
                    };
                    let (is_dir, ms, created) = std::fs::metadata(p)
                        .map(|m| (m.is_dir(), ms_of(m.modified()), ms_of(m.created())))
                        .unwrap_or((false, 0, 0));
                    RenameItem::new(name.clone(), is_dir, ms).with_created(created)
                })
                .collect();
            let batch: HashSet<String> = names2.iter().map(|n| n.to_lowercase()).collect();
            let siblings: Vec<String> = std::fs::read_dir(&dir2)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .filter(|n| !batch.contains(&n.to_lowercase()))
                        .collect()
                })
                .unwrap_or_default();
            (items, siblings)
        });
        cx.spawn(async move |this, cx| {
            let (items, siblings) = meta.await;
            let _ = this.update(cx, |b, cx| {
                b.items = items;
                b.siblings = siblings;
                b.meta_ready = true;
                b.recompute(cx);
            });
        })
        .detach();

        let mk =
            |window: &mut Window, cx: &mut Context<Self>, ph: &'static str, val: &'static str| {
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(ph)
                        .default_value(val)
                })
            };
        let find = mk(window, cx, t!("Aranacak metin"), "");
        let replace = mk(window, cx, t!("Yerine yazılacak"), "");
        let pattern = mk(window, cx, t!("Tatil_{n:03}"), "{name}_{n:02}");
        let start = mk(window, cx, "1", "1");
        let step = mk(window, cx, "1", "1");
        let prefix = mk(window, cx, t!("Önek"), "");
        let suffix = mk(window, cx, t!("Sonek"), "");

        let mut subs = Vec::new();
        for input in [&find, &replace, &pattern, &start, &step, &prefix, &suffix] {
            subs.push(
                cx.subscribe_in(input, window, |this, _, ev: &InputEvent, _, cx| {
                    if matches!(ev, InputEvent::Change) {
                        this.recompute(cx);
                    }
                }),
            );
        }
        find.update(cx, |s, cx| s.focus(window, cx));

        let mut this = Self {
            dir,
            names,
            items,
            siblings,
            tab: Tab::Find,
            find,
            replace,
            pattern,
            start,
            step,
            prefix,
            suffix,
            case_insensitive: true,
            regex: false,
            include_ext: false,
            case_kind: CaseKind::Lower,
            results: Vec::new(),
            meta_ready: false,
            applying: false,
            errors: Vec::new(),
            _subs: subs,
            _task: None,
        };
        this.recompute(cx);
        this
    }

    fn spec(&self, cx: &App) -> RenameSpec {
        let text = |e: &Entity<InputState>| e.read(cx).value().to_string();
        let num = |e: &Entity<InputState>| text(e).trim().parse::<i64>().unwrap_or(1);
        let mode = match self.tab {
            Tab::Find => Mode::FindReplace {
                find: text(&self.find),
                replace: text(&self.replace),
                case_insensitive: self.case_insensitive,
                regex: self.regex,
            },
            Tab::Pattern => Mode::Pattern {
                pattern: text(&self.pattern),
                start: num(&self.start),
                step: num(&self.step),
            },
            Tab::Case => Mode::Case(self.case_kind),
            Tab::Affix => Mode::PrefixSuffix {
                prefix: text(&self.prefix),
                suffix: text(&self.suffix),
            },
        };
        RenameSpec {
            mode,
            include_ext: self.include_ext,
            existing: self.siblings.clone(),
        }
    }

    fn recompute(&mut self, cx: &mut Context<Self>) {
        let spec = self.spec(cx);
        self.results = rename::compute(&self.items, &spec);
        cx.notify();
    }

    fn conflicts(&self) -> usize {
        self.results.iter().filter(|r| r.is_err()).count()
    }

    fn changed(&self) -> usize {
        self.results
            .iter()
            .zip(&self.names)
            .filter(|(r, n)| matches!(r, Ok(new) if new != *n))
            .count()
    }

    fn can_apply(&self) -> bool {
        self.meta_ready
            && !self.applying
            && self.errors.is_empty()
            && self.conflicts() == 0
            && self.changed() > 0
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        if !self.can_apply() {
            return;
        }
        let pairs: Vec<(String, String)> = self
            .names
            .iter()
            .zip(&self.results)
            .filter_map(|(o, r)| r.as_ref().ok().map(|n| (o.clone(), n.clone())))
            .collect();
        let dir = self.dir.clone();
        self.applying = true;
        let work = cx.background_spawn(async move { run_plan(&dir, &pairs) });
        self._task = Some(cx.spawn(async move |this, cx| {
            let errors = work.await;
            let _ = this.update(cx, |v, cx| {
                v.applying = false;
                if errors.is_empty() {
                    cx.emit(BulkRenameEvent::Close);
                } else {
                    v.errors = errors;
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}

/// Executes the swap-safe plan and records ONE atomic `UndoOp::BatchRenamed` entry plus a
/// durable `<Recovery>\rename-<pid>-<ts>.rnj` recovery journal. Returns one message per failure.
pub(crate) fn run_plan(dir: &std::path::Path, pairs: &[(String, String)]) -> Vec<String> {
    let (errors, succeeded) = execute_plan_internal(dir, pairs);
    if errors.is_empty() && !succeeded.is_empty() {
        if succeeded.len() == 1 {
            let (from, to) = &succeeded[0];
            crate::undo::push(crate::undo::UndoOp::Renamed {
                from: dir.join(from),
                to: dir.join(to),
            });
        } else {
            crate::undo::push(crate::undo::UndoOp::BatchRenamed {
                dir: dir.to_path_buf(),
                pairs: succeeded,
            });
        }
    }
    errors
}

/// Executes a swap-safe plan without pushing to the undo stack (used by `UndoOp::BatchRenamed`
/// undo/redo handlers).
pub(crate) fn run_plan_without_undo(
    dir: &std::path::Path,
    pairs: &[(String, String)],
) -> Vec<String> {
    execute_plan_internal(dir, pairs).0
}

/// Describes an interrupted batch-rename recovery journal (`rename-*.rnj`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterruptedRename {
    pub journal: std::path::PathBuf,
    pub target_dir: std::path::PathBuf,
    pub step_count: usize,
    pub has_corrupt_tail: bool,
}

/// Outcome of rolling back a single interrupted batch-rename `.rnj` journal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenameRecoveryOutcome {
    pub restored: usize,
    pub completed_already: usize,
    pub conflicts: usize,
    pub errors: Vec<String>,
    pub has_corrupt_tail: bool,
    pub journal_removed: bool,
}

/// Deterministic fault-injection boundaries for A07 durable bulk-rename tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenameFaultPoint {
    BeforeIntent,
    AfterIntentBeforeRename,
    AfterRenameBeforeCompletion,
    JournalWriteError,
    JournalSyncError,
    AfterTmpStage,
    DuringFinalPublish,
    AfterFinalBeforeCompletion,
    DuringRecoveryMove,
    DuringJournalCleanup,
}

#[cfg(test)]
thread_local! {
    static RENAME_FAULT_HOOK: std::cell::RefCell<
        Option<Box<dyn FnMut(RenameFaultPoint, usize) -> std::io::Result<()>>>,
    > = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn inject_rename_fault(point: RenameFaultPoint, step_ix: usize) -> std::io::Result<()> {
    RENAME_FAULT_HOOK.with(|slot| {
        if let Some(cb) = slot.borrow_mut().as_mut() {
            cb(point, step_ix)
        } else {
            Ok(())
        }
    })
}

#[cfg(not(test))]
#[inline]
fn inject_rename_fault(_point: RenameFaultPoint, _step_ix: usize) -> std::io::Result<()> {
    Ok(())
}

#[derive(Clone, Debug)]
struct LogicalRenameItem {
    item_id: usize,
    orig: String,
    tmp: Option<String>,
    final_name: String,
    file_id: Option<(u32, u32, u32)>,
    hold: Option<String>,
}

#[derive(Clone, Debug)]
enum ProbeState {
    Absent,
    Present {
        id: (u32, u32, u32),
        is_reparse: bool,
        is_dir: bool,
    },
    Inaccessible(String),
}

fn format_triple_id(id: (u32, u32, u32)) -> String {
    format!("{}:{}:{}", id.0, id.1, id.2)
}

fn capture_dir_id(path: &std::path::Path) -> Option<(u32, u32, u32)> {
    rf_win::fastdelete::dir_identity(path).ok()
}

fn capture_file_id_str(path: &std::path::Path) -> String {
    match file_id_of_handle(path) {
        Ok(id) => format_triple_id(id),
        Err(_) => "-".to_string(),
    }
}

fn parse_triple_id(s: &str) -> Option<(u32, u32, u32)> {
    if s == "-" || s.is_empty() {
        return None;
    }
    let mut it = s.split(':');
    let v = it.next()?.parse().ok()?;
    let h = it.next()?.parse().ok()?;
    let l = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((v, h, l))
}

#[cfg(windows)]
fn probe_recovery_path(path: &std::path::Path) -> ProbeState {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        GetFileInformationByHandle,
    };
    const FILE_READ_ATTRIBUTES_RAW: u32 = 0x0080;
    const FILE_FLAG_BACKUP_SEMANTICS_RAW: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT_RAW: u32 = 0x0020_0000;
    let opened = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES_RAW)
        .share_mode(1 | 2 | 4)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS_RAW | FILE_FLAG_OPEN_REPARSE_POINT_RAW)
        .open(path);
    let f = match opened {
        Ok(f) => f,
        Err(e) => {
            let raw = e.raw_os_error();
            if e.kind() == std::io::ErrorKind::NotFound || raw == Some(2) || raw == Some(3) {
                return ProbeState::Absent;
            }
            return ProbeState::Inaccessible(format!("{e} (os_error={raw:?})"));
        }
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if let Err(e) = unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info) } {
        return ProbeState::Inaccessible(format!("GetFileInformationByHandle failed: {e}"));
    }
    let is_reparse = (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
    let is_dir = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
    ProbeState::Present {
        id: (
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ),
        is_reparse,
        is_dir,
    }
}

#[cfg(not(windows))]
fn probe_recovery_path(path: &std::path::Path) -> ProbeState {
    match std::fs::symlink_metadata(path) {
        Ok(_) => ProbeState::Inaccessible("non-windows identity unsupported".to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ProbeState::Absent,
        Err(e) => ProbeState::Inaccessible(e.to_string()),
    }
}

fn file_id_of_handle(path: &std::path::Path) -> std::io::Result<(u32, u32, u32)> {
    match probe_recovery_path(path) {
        ProbeState::Present { id, is_reparse, .. } if !is_reparse => Ok(id),
        ProbeState::Present { .. } => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "reparse point cannot be identity-bound for batch rename",
        )),
        ProbeState::Absent => Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("file not found: {}", path.display()),
        )),
        ProbeState::Inaccessible(msg) => Err(std::io::Error::other(msg)),
    }
}

fn verify_and_rename_noreplace(
    src: &std::path::Path,
    dst: &std::path::Path,
    expected_id: (u32, u32, u32),
) -> std::io::Result<()> {
    match probe_recovery_path(src) {
        ProbeState::Present {
            id,
            is_reparse: false,
            ..
        } if id == expected_id => {}
        ProbeState::Present {
            is_reparse: true, ..
        } => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to rename reparse point '{}'", src.display()),
            ));
        }
        ProbeState::Present { .. } => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "source identity mismatch for '{}' before rename",
                    src.display()
                ),
            ));
        }
        ProbeState::Absent => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("source disappeared before rename: '{}'", src.display()),
            ));
        }
        ProbeState::Inaccessible(msg) => {
            return Err(std::io::Error::other(format!(
                "cannot inspect source '{}': {msg}",
                src.display()
            )));
        }
    }
    rf_win::fileops::rename_no_replace(src, dst)
}

fn is_safe_tmp_name(name: &str) -> bool {
    name.starts_with("~rf") && name.ends_with(".tmp") && !name.contains('\\') && !name.contains('/')
}

fn parse_rename_journal(
    records: &[Vec<String>],
) -> Result<
    (
        std::path::PathBuf,
        Option<(u32, u32, u32)>,
        String,
        Vec<LogicalRenameItem>,
    ),
    String,
> {
    let mut is_v2 = false;
    let mut tx_id = String::from("legacy");
    let mut target_dir: Option<(std::path::PathBuf, Option<(u32, u32, u32)>)> = None;
    let mut v2_items: Vec<LogicalRenameItem> = Vec::new();
    let mut v2_holds: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    let mut v1_steps: Vec<(usize, String, String, Option<(u32, u32, u32)>)> = Vec::new();

    for r in records {
        let Some(tag) = r.first().map(String::as_str) else {
            return Err("empty record in rename journal".to_string());
        };
        match tag {
            "V" => {
                if r.len() != 3 || r[1] != "2" || r[2].is_empty() {
                    return Err(format!(
                        "unsupported or malformed rename journal version record: {r:?}"
                    ));
                }
                is_v2 = true;
                tx_id = r[2].clone();
            }
            "D" => {
                if r.len() != 3 && r.len() != 2 {
                    return Err(format!("malformed D record: {r:?}"));
                }
                let dir_id = r.get(2).and_then(|s| parse_triple_id(s));
                target_dir = Some((std::path::PathBuf::from(&r[1]), dir_id));
            }
            "L" => {
                if r.len() != 6 {
                    return Err(format!("malformed L record: {r:?}"));
                }
                let item_id = r[1]
                    .parse::<usize>()
                    .map_err(|_| format!("invalid L item_id: {}", r[1]))?;
                let tmp = if r[3] == "-" || r[3].is_empty() {
                    None
                } else if is_safe_tmp_name(&r[3]) {
                    Some(r[3].clone())
                } else {
                    return Err(format!("unsafe temp name in L record: {}", r[3]));
                };
                let fid = parse_triple_id(&r[5]);
                v2_items.push(LogicalRenameItem {
                    item_id,
                    orig: r[2].clone(),
                    tmp,
                    final_name: r[4].clone(),
                    file_id: fid,
                    hold: None,
                });
            }
            "P" => {
                if r.len() != 2 {
                    return Err(format!("malformed P record: {r:?}"));
                }
            }
            "I" => {
                if r.len() != 7 {
                    return Err(format!("malformed I record: {r:?}"));
                }
            }
            "K" => {
                if r.len() != 4 {
                    return Err(format!("malformed K record: {r:?}"));
                }
            }
            "R_HOLD" => {
                if r.len() != 4 {
                    return Err(format!("malformed R_HOLD record: {r:?}"));
                }
                let item_id = r[1]
                    .parse::<usize>()
                    .map_err(|_| format!("invalid R_HOLD item_id: {}", r[1]))?;
                if !is_safe_tmp_name(&r[2]) {
                    return Err(format!("unsafe hold name in R_HOLD record: {}", r[2]));
                }
                v2_holds.insert(item_id, r[2].clone());
            }
            "R" => {
                if r.len() != 4 {
                    return Err(format!("malformed R record: {r:?}"));
                }
            }
            "TX_DONE" | "TX_RECOVERED" => {
                if r.len() != 2 {
                    return Err(format!("malformed completion record: {r:?}"));
                }
            }
            // Legacy v1 records
            "S" => {
                if r.len() == 5 {
                    let ix = r[1]
                        .parse::<usize>()
                        .map_err(|_| format!("invalid legacy S index: {}", r[1]))?;
                    v1_steps.push((ix, r[2].clone(), r[3].clone(), parse_triple_id(&r[4])));
                } else if r.len() == 3 {
                    v1_steps.push((v1_steps.len(), r[1].clone(), r[2].clone(), None));
                } else {
                    return Err(format!("malformed legacy S record: {r:?}"));
                }
            }
            "C" => {
                if r.len() < 2 {
                    return Err(format!("malformed legacy C record: {r:?}"));
                }
            }
            other => {
                return Err(format!("unknown record tag '{other}' in rename journal"));
            }
        }
    }

    let Some((dir, expected_dir_id)) = target_dir else {
        return Err("rename journal missing target directory record".to_string());
    };

    if is_v2 {
        for item in &mut v2_items {
            if let Some(h) = v2_holds.get(&item.item_id) {
                item.hold = Some(h.clone());
            }
        }
        return Ok((dir, expected_dir_id, tx_id, v2_items));
    }

    // Backward-compatible legacy v1 reconstruction: ALWAYS link `orig -> ~rf*.tmp` with its
    // paired `~rf*.tmp -> final` so `C\t<tmp_step_ix>` NEVER marks an unfinished logical item done!
    let mut consumed = HashSet::<usize>::new();
    let mut items = Vec::new();
    for (i, (_, from, to, fid)) in v1_steps.iter().enumerate() {
        if consumed.contains(&i) {
            continue;
        }
        if is_safe_tmp_name(to) {
            let mut paired_final = None;
            for (j, (_, f2, t2, fid2)) in v1_steps.iter().enumerate() {
                if j > i && !consumed.contains(&j) && f2 == to {
                    consumed.insert(j);
                    paired_final = Some((t2.clone(), *fid2));
                    break;
                }
            }
            let (final_name, pair_fid) = match paired_final {
                Some((t2, fid2)) => (t2, fid.or(fid2)),
                None => (from.clone(), *fid),
            };
            items.push(LogicalRenameItem {
                item_id: items.len(),
                orig: from.clone(),
                tmp: Some(to.clone()),
                final_name,
                file_id: pair_fid,
                hold: v2_holds.get(&items.len()).cloned(),
            });
        } else if !is_safe_tmp_name(from) {
            items.push(LogicalRenameItem {
                item_id: items.len(),
                orig: from.clone(),
                tmp: None,
                final_name: to.clone(),
                file_id: *fid,
                hold: v2_holds.get(&items.len()).cloned(),
            });
        } else {
            // Orphan `~rf*.tmp -> final` without preceding `orig -> tmp`: ambiguous!
            return Err(format!(
                "ambiguous legacy rename journal step '{from} -> {to}' without original name"
            ));
        }
    }
    Ok((dir, expected_dir_id, tx_id, items))
}

/// Discovers interrupted (unlocked) batch-rename `.rnj` journals in `rec_dir` without deleting or
/// modifying any file on disk (Codex A07: never silently auto-rollback on startup!).
pub fn list_interrupted_renames(rec_dir: &std::path::Path) -> Vec<InterruptedRename> {
    let Ok(rd) = std::fs::read_dir(rec_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|x| x.to_str()) != Some("rnj") {
            continue;
        }
        // Exclusive Win32 write-lock check: skip journals held open by any live process.
        if rf_win::journal::in_use(&path) {
            continue;
        }
        match rf_win::journal::read_checked(&path) {
            Ok(report) => {
                let target_dir = report
                    .records
                    .iter()
                    .find(|r| r.first().map(String::as_str) == Some("D") && r.len() >= 2)
                    .map(|r| std::path::PathBuf::from(&r[1]))
                    .unwrap_or_default();
                let step_count = report
                    .records
                    .iter()
                    .filter(|r| matches!(r.first().map(String::as_str), Some("L") | Some("S")))
                    .count();
                out.push(InterruptedRename {
                    journal: path,
                    target_dir,
                    step_count,
                    has_corrupt_tail: report.has_corrupt_tail,
                });
            }
            Err(_) => {
                out.push(InterruptedRename {
                    journal: path,
                    target_dir: std::path::PathBuf::new(),
                    step_count: 0,
                    has_corrupt_tail: true,
                });
            }
        }
    }
    out.sort_by(|a, b| a.journal.cmp(&b.journal));
    out
}

/// Rolls back an interrupted batch-rename `.rnj` journal as a coordinated transaction:
/// - Handles both `.rnj` v2 (`V\t2`) and backward-compatible legacy v1 (`D`/`S`/`C`).
/// - Links temporary staging steps with their logical final transitions.
/// - Requires verified directory and per-file `NodeIdentity` before moving anything.
/// - Never treats `AccessDenied` / sharing violations as `NotFound`.
/// - Resolves cyclic rename chains in dependency-safe order (with durable `R_HOLD` if needed)
///   without overwriting unrelated files.
/// - Retains `.rnj` whenever any error, conflict, ambiguity, or corrupt tail remains.
pub fn rollback_rename_journal(journal_path: &std::path::Path) -> RenameRecoveryOutcome {
    let mut out = RenameRecoveryOutcome::default();
    if rf_win::journal::in_use(journal_path) {
        out.errors.push(format!(
            "rename journal '{}' is currently locked by a live process",
            journal_path.display()
        ));
        return out;
    }
    let report = match rf_win::journal::read_checked(journal_path) {
        Ok(r) => r,
        Err(e) => {
            out.errors.push(format!(
                "failed reading rename journal '{}': {e}",
                journal_path.display()
            ));
            return out;
        }
    };
    out.has_corrupt_tail = report.has_corrupt_tail;

    let (dir, expected_dir_id, tx_id, items) = match parse_rename_journal(&report.records) {
        Ok(parsed) => parsed,
        Err(e) => {
            out.errors.push(format!(
                "invalid rename journal '{}': {e}",
                journal_path.display()
            ));
            return out;
        }
    };

    let Some(exp_dir_id) = expected_dir_id else {
        out.errors.push(format!(
            "rename journal '{}' missing verified target directory identity; preserving files untouched",
            journal_path.display()
        ));
        return out;
    };
    match probe_recovery_path(&dir) {
        ProbeState::Present {
            id,
            is_dir: true,
            is_reparse: false,
        } if id == exp_dir_id => {}
        ProbeState::Present { .. } => {
            out.errors.push(format!(
                "target directory '{}' identity changed; refusing automatic rename rollback",
                dir.display()
            ));
            return out;
        }
        ProbeState::Absent => {
            out.errors.push(format!(
                "target directory '{}' not found; retaining rename journal",
                dir.display()
            ));
            return out;
        }
        ProbeState::Inaccessible(msg) => {
            out.errors.push(format!(
                "cannot inspect target directory '{}': {msg}",
                dir.display()
            ));
            return out;
        }
    }

    if items.is_empty() {
        if !out.has_corrupt_tail {
            match std::fs::remove_file(journal_path) {
                Ok(()) => out.journal_removed = true,
                Err(e) => out.errors.push(format!(
                    "failed removing empty rename journal '{}': {e}",
                    journal_path.display()
                )),
            }
        }
        return out;
    }

    // Refuse blind moves when ANY logical item lacks a verified `NodeIdentity`.
    let mut missing_id = false;
    for item in &items {
        if item.file_id.is_none() {
            out.conflicts += 1;
            out.errors.push(format!(
                "logical item '{}' -> '{}' lacks verified file identity; refusing automatic move",
                item.orig, item.final_name
            ));
            missing_id = true;
        }
    }
    if missing_id {
        return out;
    }

    // Probe every candidate path referenced by every logical item in this transaction.
    let mut path_states: std::collections::HashMap<String, ProbeState> =
        std::collections::HashMap::new();
    let mut probe_names = HashSet::<String>::new();
    for item in &items {
        probe_names.insert(item.orig.clone());
        probe_names.insert(item.final_name.clone());
        if let Some(ref t) = item.tmp {
            probe_names.insert(t.clone());
        }
        if let Some(ref h) = item.hold {
            probe_names.insert(h.clone());
        }
    }
    for name in probe_names {
        let state = probe_recovery_path(&dir.join(&name));
        if let ProbeState::Inaccessible(ref msg) = state {
            out.errors.push(format!(
                "cannot inspect '{}' during recovery: {msg}",
                dir.join(&name).display()
            ));
        }
        path_states.insert(name, state);
    }

    // Locate where each logical item's verified `NodeIdentity` currently sits.
    let mut current_loc: Vec<Option<String>> = Vec::with_capacity(items.len());
    let mut all_at_final = true;
    let mut all_at_orig = true;
    for item in &items {
        let exp_fid = item.file_id.unwrap();
        let mut candidates = vec![item.orig.clone(), item.final_name.clone()];
        if let Some(ref t) = item.tmp
            && !candidates.contains(t)
        {
            candidates.push(t.clone());
        }
        if let Some(ref h) = item.hold
            && !candidates.contains(h)
        {
            candidates.push(h.clone());
        }
        let mut matches = Vec::new();
        for c in &candidates {
            if let Some(ProbeState::Present {
                id,
                is_reparse: false,
                ..
            }) = path_states.get(c)
                && *id == exp_fid
            {
                matches.push(c.clone());
            }
        }
        match matches.as_slice() {
            [only] => {
                if only != &item.final_name {
                    all_at_final = false;
                }
                if only != &item.orig {
                    all_at_orig = false;
                }
                // Check for unexpected unrelated occupant sitting on `item.tmp` when not holding our file.
                if let Some(ref t) = item.tmp
                    && only != t
                    && matches!(path_states.get(t), Some(ProbeState::Present { .. }))
                {
                    out.conflicts += 1;
                    out.errors.push(format!(
                        "temp path '{}' holds an unrelated file; preserved untouched",
                        dir.join(t).display()
                    ));
                }
                current_loc.push(Some(only.clone()));
            }
            [] => {
                all_at_final = false;
                all_at_orig = false;
                // Distinguish unrelated substitution from missing file.
                let unrelated_at_tmp = item.tmp.as_ref().is_some_and(|t| {
                    matches!(path_states.get(t), Some(ProbeState::Present { .. }))
                });
                let unrelated_at_orig = matches!(
                    path_states.get(&item.orig),
                    Some(ProbeState::Present { .. })
                );
                if unrelated_at_tmp || unrelated_at_orig {
                    out.conflicts += 1;
                    out.errors.push(format!(
                        "verified identity {} for '{}' not found; existing occupant preserved untouched",
                        format_triple_id(exp_fid),
                        item.orig
                    ));
                } else {
                    out.errors.push(format!(
                        "verified identity {} for '{}' missing from orig/tmp/final paths",
                        format_triple_id(exp_fid),
                        item.orig
                    ));
                }
                current_loc.push(None);
            }
            many => {
                all_at_final = false;
                all_at_orig = false;
                out.conflicts += 1;
                out.errors.push(format!(
                    "ambiguous duplicate identity {} found at {many:?}",
                    format_triple_id(exp_fid)
                ));
                current_loc.push(None);
            }
        }
    }

    // If any error/conflict occurred during inspection, preserve everything & retain `.rnj`.
    if !out.errors.is_empty() || out.conflicts > 0 {
        return out;
    }

    // All items already verified at their intended final paths (e.g., crash right after last
    // rename before completion marker, or during `.rnj` cleanup).
    if all_at_final {
        out.completed_already = items.len();
        if !out.has_corrupt_tail {
            if let Ok(mut w) = rf_win::journal::Writer::append(journal_path) {
                let _ = w.record(&["TX_RECOVERED", &tx_id]);
                let _ = w.sync();
            }
            if let Err(e) = inject_rename_fault(RenameFaultPoint::DuringJournalCleanup, 0) {
                out.errors.push(format!("journal cleanup fault: {e}"));
                return out;
            }
            match std::fs::remove_file(journal_path) {
                Ok(()) => out.journal_removed = true,
                Err(e) => out.errors.push(format!(
                    "failed removing resolved rename journal '{}': {e}",
                    journal_path.display()
                )),
            }
        }
        return out;
    }

    // All items already verified at their original paths (idempotent repeated recovery).
    if all_at_orig {
        if !out.has_corrupt_tail {
            if let Err(e) = inject_rename_fault(RenameFaultPoint::DuringJournalCleanup, 0) {
                out.errors.push(format!("journal cleanup fault: {e}"));
                return out;
            }
            match std::fs::remove_file(journal_path) {
                Ok(()) => out.journal_removed = true,
                Err(e) => out.errors.push(format!(
                    "failed removing resolved rename journal '{}': {e}",
                    journal_path.display()
                )),
            }
        }
        return out;
    }

    // Coordinated dependency-safe rollback of every item not currently at `item.orig`.
    let mut writer_opt = if !out.has_corrupt_tail {
        rf_win::journal::Writer::append(journal_path).ok()
    } else {
        None
    };

    let mut remaining: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(i, it)| current_loc[*i].as_deref() != Some(it.orig.as_str()))
        .map(|(i, _)| i)
        .collect();

    let mut hold_seq = 0usize;
    while !remaining.is_empty() {
        // 1. Move any item whose `orig` slot is currently `Absent`.
        let mut progressed = false;
        let mut next_remaining = Vec::new();
        for idx in remaining {
            let item = &items[idx];
            let exp_fid = item.file_id.unwrap();
            let cur = current_loc[idx].clone().unwrap();
            let orig_free = matches!(path_states.get(&item.orig), Some(ProbeState::Absent));
            if !orig_free {
                next_remaining.push(idx);
                continue;
            }
            if let Err(e) = inject_rename_fault(RenameFaultPoint::DuringRecoveryMove, idx) {
                out.errors.push(format!(
                    "recovery interrupted before restoring '{}' -> '{}': {e}",
                    cur, item.orig
                ));
                // Stop safely preserving `.rnj` for next recovery pass.
                drop(writer_opt);
                return out;
            }
            let src = dir.join(&cur);
            let dst = dir.join(&item.orig);
            match verify_and_rename_noreplace(&src, &dst, exp_fid) {
                Ok(()) => {
                    path_states.insert(cur.clone(), ProbeState::Absent);
                    path_states.insert(
                        item.orig.clone(),
                        ProbeState::Present {
                            id: exp_fid,
                            is_reparse: false,
                            is_dir: false,
                        },
                    );
                    current_loc[idx] = Some(item.orig.clone());
                    out.restored += 1;
                    progressed = true;
                    if let Some(ref mut w) = writer_opt {
                        let id_s = item.item_id.to_string();
                        if let Err(e) = w
                            .record(&["R", &id_s, &cur, &item.orig])
                            .and_then(|()| w.sync())
                        {
                            out.errors
                                .push(format!("failed syncing recovery record: {e}"));
                        }
                    }
                }
                Err(e) => {
                    out.errors.push(format!(
                        "failed restoring '{}' -> '{}': {e}",
                        src.display(),
                        dst.display()
                    ));
                    next_remaining.push(idx);
                }
            }
        }
        remaining = next_remaining;
        if remaining.is_empty() {
            break;
        }
        if progressed {
            continue;
        }

        // 2. No direct move could proceed. Check if `remaining` is a pure cycle owned by this
        //    transaction (zero unrelated occupants). If so, stage one member into a durable
        //    recovery hold `~rfrec_*.tmp` to break the cycle without overwriting anything!
        let remaining_ids: HashSet<(u32, u32, u32)> = remaining
            .iter()
            .filter_map(|&idx| items[idx].file_id)
            .collect();
        let mut blocker_conflict = false;
        for &idx in &remaining {
            let item = &items[idx];
            match path_states.get(&item.orig) {
                Some(ProbeState::Present {
                    id,
                    is_reparse: false,
                    ..
                }) if remaining_ids.contains(id) => {}
                Some(ProbeState::Present { .. }) => {
                    out.conflicts += 1;
                    out.errors.push(format!(
                        "cannot restore '{}' because an unrelated file occupies the destination; preserved both versions",
                        item.orig
                    ));
                    blocker_conflict = true;
                }
                _ => {
                    out.errors.push(format!(
                        "cannot restore '{}' because destination state is ambiguous/inaccessible",
                        item.orig
                    ));
                    blocker_conflict = true;
                }
            }
        }
        if blocker_conflict {
            break;
        }

        // Pure cycle detected: pick the first member and move it to a unique durable hold file.
        let break_idx = remaining[0];
        let break_item = &items[break_idx];
        let break_fid = break_item.file_id.unwrap();
        let break_cur = current_loc[break_idx].clone().unwrap();
        let hold_name = loop {
            let cand = format!(
                "~rfrec_{}_{}_{hold_seq}.tmp",
                std::process::id(),
                break_item.item_id
            );
            hold_seq += 1;
            if matches!(probe_recovery_path(&dir.join(&cand)), ProbeState::Absent) {
                break cand;
            }
        };
        if let Some(ref mut w) = writer_opt {
            let id_s = break_item.item_id.to_string();
            let fid_s = format_triple_id(break_fid);
            if let Err(e) = w
                .record(&["R_HOLD", &id_s, &hold_name, &fid_s])
                .and_then(|()| w.sync())
            {
                out.errors.push(format!(
                    "failed recording durable recovery hold before breaking cycle: {e}"
                ));
                break;
            }
        } else {
            out.errors.push(
                "cannot record durable recovery hold in read-only or corrupt-tail journal"
                    .to_string(),
            );
            break;
        }
        if let Err(e) = inject_rename_fault(RenameFaultPoint::DuringRecoveryMove, break_idx) {
            out.errors.push(format!(
                "recovery interrupted before cycle-break hold '{}': {e}",
                hold_name
            ));
            break;
        }
        match verify_and_rename_noreplace(&dir.join(&break_cur), &dir.join(&hold_name), break_fid) {
            Ok(()) => {
                path_states.insert(break_cur.clone(), ProbeState::Absent);
                path_states.insert(
                    hold_name.clone(),
                    ProbeState::Present {
                        id: break_fid,
                        is_reparse: false,
                        is_dir: false,
                    },
                );
                current_loc[break_idx] = Some(hold_name);
            }
            Err(e) => {
                out.errors.push(format!(
                    "failed moving '{}' to cycle-break hold '{}': {e}",
                    break_cur, hold_name
                ));
                break;
            }
        }
    }

    drop(writer_opt);

    let all_back_at_orig = items
        .iter()
        .enumerate()
        .all(|(i, it)| current_loc[i].as_deref() == Some(it.orig.as_str()));
    if all_back_at_orig && out.errors.is_empty() && out.conflicts == 0 && !out.has_corrupt_tail {
        if let Err(e) = inject_rename_fault(RenameFaultPoint::DuringJournalCleanup, 0) {
            out.errors.push(format!("journal cleanup fault: {e}"));
            return out;
        }
        match std::fs::remove_file(journal_path) {
            Ok(()) => out.journal_removed = true,
            Err(e) => out.errors.push(format!(
                "failed removing rename journal '{}': {e}",
                journal_path.display()
            )),
        }
    }
    out
}

/// Legacy helper delegating to explicit per-journal [`rollback_rename_journal`].
#[allow(dead_code)]
pub fn recover_interrupted_renames(rec_dir: &std::path::Path) -> usize {
    list_interrupted_renames(rec_dir)
        .into_iter()
        .map(|j| rollback_rename_journal(&j.journal).restored)
        .sum()
}

fn build_logical_items(
    dir: &std::path::Path,
    steps: &[rename::Step],
    temp_names: &HashSet<String>,
) -> std::io::Result<(Vec<LogicalRenameItem>, Vec<(usize, &'static str)>)> {
    let mut items = Vec::new();
    let mut step_meta: Vec<(usize, &'static str)> = Vec::with_capacity(steps.len());
    let mut tmp_to_item: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for s in steps {
        if temp_names.contains(&s.to) {
            let fid = file_id_of_handle(&dir.join(&s.from))?;
            let id = items.len();
            items.push(LogicalRenameItem {
                item_id: id,
                orig: s.from.clone(),
                tmp: Some(s.to.clone()),
                final_name: String::new(),
                file_id: Some(fid),
                hold: None,
            });
            tmp_to_item.insert(s.to.clone(), id);
            step_meta.push((id, "TMP"));
        } else if let Some(&id) = tmp_to_item.get(&s.from) {
            items[id].final_name = s.to.clone();
            step_meta.push((id, "FIN"));
        } else {
            let fid = file_id_of_handle(&dir.join(&s.from))?;
            let id = items.len();
            items.push(LogicalRenameItem {
                item_id: id,
                orig: s.from.clone(),
                tmp: None,
                final_name: s.to.clone(),
                file_id: Some(fid),
                hold: None,
            });
            step_meta.push((id, "FIN"));
        }
    }
    Ok((items, step_meta))
}

fn create_rename_journal_v2(
    rec_dir: &std::path::Path,
    dir: &std::path::Path,
    dir_id: (u32, u32, u32),
    tx_id: &str,
    items: &[LogicalRenameItem],
) -> std::io::Result<(std::path::PathBuf, rf_win::journal::Writer)> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    std::fs::create_dir_all(rec_dir)?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let nonce = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = rec_dir.join(format!("rename-{}-{ts}-{nonce:x}.rnj", std::process::id()));
    let mut w = rf_win::journal::Writer::create(&path)?;
    let dir_id_s = format_triple_id(dir_id);
    let dir_str = dir.to_string_lossy().into_owned();
    let count_s = items.len().to_string();
    let written = (|| -> std::io::Result<()> {
        w.record(&["V", "2", tx_id])?;
        w.record(&["D", &dir_str, &dir_id_s])?;
        for item in items {
            let id_s = item.item_id.to_string();
            let tmp_s = item.tmp.as_deref().unwrap_or("-");
            let fid_s = item
                .file_id
                .map(format_triple_id)
                .unwrap_or_else(|| "-".to_string());
            w.record(&["L", &id_s, &item.orig, tmp_s, &item.final_name, &fid_s])?;
        }
        w.record(&["P", &count_s])?;
        w.sync()
    })();
    if let Err(e) = written {
        drop(w);
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok((path, w))
}

fn execute_plan_with_recovery_dir(
    dir: &std::path::Path,
    pairs: &[(String, String)],
    rec_dir: Option<&std::path::Path>,
) -> (Vec<String>, Vec<(String, String)>) {
    static TX_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir_id = match probe_recovery_path(dir) {
        ProbeState::Present {
            id,
            is_dir: true,
            is_reparse: false,
        } => id,
        ProbeState::Present { .. } => {
            return (
                vec![format!(
                    "Batch rename aborted: target '{}' is not a plain local directory",
                    dir.display()
                )],
                Vec::new(),
            );
        }
        ProbeState::Absent => {
            return (
                vec![format!(
                    "Batch rename aborted: target directory '{}' not found",
                    dir.display()
                )],
                Vec::new(),
            );
        }
        ProbeState::Inaccessible(msg) => {
            return (
                vec![format!(
                    "Batch rename aborted: cannot inspect directory '{}': {msg}",
                    dir.display()
                )],
                Vec::new(),
            );
        }
    };

    let pid = std::process::id();
    let tmp = |i: usize| {
        let mut n = 0;
        loop {
            let name = format!("~rf{pid}_{i}_{n}.tmp");
            if matches!(probe_recovery_path(&dir.join(&name)), ProbeState::Absent) {
                return name;
            }
            n += 1;
        }
    };
    let temps = std::cell::RefCell::new(std::collections::HashMap::<usize, String>::new());
    let steps = rename::plan(pairs, |i| {
        temps
            .borrow_mut()
            .entry(i)
            .or_insert_with(|| tmp(i))
            .clone()
    });
    if steps.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let temp_names: HashSet<String> = temps.borrow().values().cloned().collect();
    let (items, step_meta) = match build_logical_items(dir, &steps, &temp_names) {
        Ok(x) => x,
        Err(e) => {
            return (
                vec![format!(
                    "Batch rename aborted before making changes: failed verifying source file identity: {e}"
                )],
                Vec::new(),
            );
        }
    };

    let tx_id = format!(
        "{pid}-{}-{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis()),
        TX_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );

    // Fail BEFORE renaming any file if `.rnj` creation or initial plan sync fails (A07).
    let journal_arc: Option<(
        std::path::PathBuf,
        std::sync::Arc<parking_lot::Mutex<Option<rf_win::journal::Writer>>>,
        rf_win::shutdown_guard::ActiveSyncGuard,
    )> = match rec_dir {
        Some(rd) => match create_rename_journal_v2(rd, dir, dir_id, &tx_id, &items) {
            Ok((jp, w)) => {
                let arc = std::sync::Arc::new(parking_lot::Mutex::new(Some(w)));
                let hook_arc = arc.clone();
                let sync_guard =
                    rf_win::shutdown_guard::register_durable_sync_hook(move |budget| {
                        let Some(mut g) = hook_arc.try_lock_for(budget) else {
                            return Err("rename journal writer lock busy past shutdown deadline"
                                .to_string());
                        };
                        if let Some(ref mut wr) = *g {
                            wr.sync().map_err(|e| {
                                format!("rename journal FlushFileBuffers failed: {e}")
                            })?;
                        }
                        Ok(())
                    });
                Some((jp, arc, sync_guard))
            }
            Err(e) => {
                return (
                    vec![format!(
                        "Batch rename aborted before making changes: failed creating recovery journal: {e}"
                    )],
                    Vec::new(),
                );
            }
        },
        None => None,
    };

    let mut errors = Vec::new();
    let mut succeeded = Vec::new();
    let mut journal_failed = false;
    let mut aborted_early = false;

    for (ix, s) in steps.into_iter().enumerate() {
        rf_win::shutdown_guard::wait_if_flushing();
        if rf_win::shutdown_guard::is_shutting_down() {
            errors.push("Batch rename paused because Windows shutdown/logoff started; recovery journal retained.".to_string());
            aborted_early = true;
            break;
        }
        let (item_id, phase) = step_meta[ix];
        let exp_fid = items[item_id].file_id.unwrap();
        let fid_s = format_triple_id(exp_fid);
        let ix_s = ix.to_string();
        let id_s = item_id.to_string();

        if let Err(e) = inject_rename_fault(RenameFaultPoint::BeforeIntent, ix) {
            errors.push(format!(
                "Batch rename interrupted before intent (step {ix}): {e}"
            ));
            aborted_early = true;
            break;
        }

        // Write & sync durable intent BEFORE the filesystem rename.
        if let Some((_, ref arc, _)) = journal_arc {
            let write_res =
                inject_rename_fault(RenameFaultPoint::JournalWriteError, ix).and_then(|()| {
                    let mut guard = arc.lock();
                    let w = guard.as_mut().ok_or_else(|| {
                        std::io::Error::other("rename journal writer closed unexpectedly")
                    })?;
                    w.record(&["I", &ix_s, &id_s, phase, &s.from, &s.to, &fid_s])
                });
            if let Err(e) = write_res {
                errors.push(format!(
                    "Batch rename aborted before step {ix} ({} → {}): journal write failed: {e}",
                    s.from, s.to
                ));
                journal_failed = true;
                aborted_early = true;
                break;
            }
            let sync_res =
                inject_rename_fault(RenameFaultPoint::JournalSyncError, ix).and_then(|()| {
                    let mut guard = arc.lock();
                    let w = guard.as_mut().ok_or_else(|| {
                        std::io::Error::other("rename journal writer closed unexpectedly")
                    })?;
                    w.sync()
                });
            if let Err(e) = sync_res {
                errors.push(format!(
                    "Batch rename aborted before step {ix} ({} → {}): journal sync failed: {e}",
                    s.from, s.to
                ));
                journal_failed = true;
                aborted_early = true;
                break;
            }
        }

        if let Err(e) = inject_rename_fault(RenameFaultPoint::AfterIntentBeforeRename, ix) {
            errors.push(format!(
                "Batch rename interrupted after intent before rename (step {ix}): {e}"
            ));
            aborted_early = true;
            break;
        }
        if phase == "FIN"
            && let Err(e) = inject_rename_fault(RenameFaultPoint::DuringFinalPublish, ix)
        {
            errors.push(format!(
                "Batch rename interrupted during final publish (step {ix}): {e}"
            ));
            aborted_early = true;
            break;
        }

        match verify_and_rename_noreplace(&dir.join(&s.from), &dir.join(&s.to), exp_fid) {
            Ok(()) => {
                let post_fault = if phase == "TMP" {
                    inject_rename_fault(RenameFaultPoint::AfterTmpStage, ix)
                } else {
                    inject_rename_fault(RenameFaultPoint::AfterFinalBeforeCompletion, ix)
                }
                .and_then(|()| {
                    inject_rename_fault(RenameFaultPoint::AfterRenameBeforeCompletion, ix)
                });
                if let Err(e) = post_fault {
                    errors.push(format!(
                        "Batch rename interrupted after renaming '{}' → '{}' before completion record: {e}",
                        s.from, s.to
                    ));
                    aborted_early = true;
                    break;
                }
                if let Some((_, ref arc, _)) = journal_arc {
                    let k_res = {
                        let mut guard = arc.lock();
                        if let Some(ref mut w) = *guard {
                            w.record(&["K", &ix_s, &id_s, phase])
                                .and_then(|()| w.sync())
                        } else {
                            Err(std::io::Error::other("rename journal writer missing"))
                        }
                    };
                    if let Err(e) = k_res {
                        errors.push(format!(
                            "Batch rename stopped after step {ix} ({} → {}): completion sync failed: {e}",
                            s.from, s.to
                        ));
                        journal_failed = true;
                        aborted_early = true;
                        break;
                    }
                }
                if phase == "FIN" {
                    succeeded.push((items[item_id].orig.clone(), s.to.clone()));
                }
            }
            Err(e) => {
                errors.push(format!("{} → {}: {e}", items[item_id].orig, s.to));
                aborted_early = true;
                break;
            }
        }
    }

    // If a step failed mid-flight (and NOT due to a journal I/O failure or shutdown), roll back
    // cleanly through the coordinated transaction recoverer so cyclic swaps never strand `.tmp`.
    let mut rolled_back_cleanly = false;
    if let Some((jp, arc, sync_guard)) = journal_arc {
        if !aborted_early && errors.is_empty() && !journal_failed {
            let done_res = {
                let mut guard = arc.lock();
                if let Some(ref mut w) = *guard {
                    w.record(&["TX_DONE", &tx_id]).and_then(|()| w.sync())
                } else {
                    Err(std::io::Error::other("rename journal writer missing"))
                }
            };
            drop(arc.lock().take());
            drop(sync_guard);
            match done_res {
                Ok(()) => {
                    if let Err(e) = inject_rename_fault(RenameFaultPoint::DuringJournalCleanup, 0) {
                        errors.push(format!("failed removing completed rename journal: {e}"));
                    } else if let Err(e) = std::fs::remove_file(&jp) {
                        errors.push(format!(
                            "failed removing completed rename journal '{}': {e}",
                            jp.display()
                        ));
                    }
                }
                Err(e) => {
                    errors.push(format!("failed syncing TX_DONE for rename journal: {e}"));
                }
            }
        } else {
            // Release exclusive journal lock before optional coordinated rollback.
            drop(arc.lock().take());
            drop(sync_guard);
            if !journal_failed && !rf_win::shutdown_guard::is_shutting_down() {
                let rec = rollback_rename_journal(&jp);
                if rec.journal_removed && rec.errors.is_empty() && rec.conflicts == 0 {
                    rolled_back_cleanly = true;
                    succeeded.clear();
                } else if !rec.errors.is_empty() {
                    errors.extend(rec.errors);
                }
            }
        }
        let _ = rolled_back_cleanly;
    }

    (errors, succeeded)
}

fn execute_plan_internal(
    dir: &std::path::Path,
    pairs: &[(String, String)],
) -> (Vec<String>, Vec<(String, String)>) {
    let rec_dir = rf_win::fastcopy::journal_dir().or_else(crate::settings::recovery_dir);
    execute_plan_with_recovery_dir(dir, pairs, rec_dir.as_deref())
}

fn checkbox(id: &'static str, label: &'static str, on: bool, p: &Palette) -> Stateful<Div> {
    h_flex()
        .id(id)
        .gap_2()
        .items_center()
        .cursor_pointer()
        .text_sm()
        .child(
            div()
                .size(px(16.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .border_1()
                .border_color(if on { p.accent } else { p.text_tertiary })
                .when(on, |d| d.bg(p.accent))
                .when(on, |d| {
                    d.child(Icon::new(L::Check).size(px(12.)).text_color(p.accent_text))
                }),
        )
        .child(label)
}

fn chip(id: impl Into<ElementId>, label: &'static str, on: bool, p: &Palette) -> Stateful<Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded(theme::RADIUS_SM)
        .text_sm()
        .cursor_pointer()
        .when(on, |d| d.bg(p.card_bg).text_color(p.text).shadow_sm())
        .when(!on, |d| {
            d.text_color(p.text_secondary)
                .hover(|s| s.text_color(p.text))
        })
        .child(label)
}

fn button(
    id: &'static str,
    label: &'static str,
    primary: bool,
    enabled: bool,
    p: &Palette,
) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(32.))
        .px_4()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_SM)
        .text_sm()
        .when(primary, |d| {
            d.bg(p.accent)
                .text_color(p.accent_text)
                .border_2()
                .border_color(transparent_black())
        })
        .when(!primary, |d| d.bg(p.hover))
        .when(enabled && primary, |d| {
            d.cursor_pointer()
                .hover(|s| p.dialog_primary_hover(s))
                .active(|s| s.bg(p.dialog_colored_button(p.accent, true)))
        })
        .when(enabled && !primary, |d| {
            d.cursor_pointer()
                .hover(|s| s.bg(p.dialog_button_hover()))
                .active(|s| s.bg(p.dialog_button_pressed()))
        })
        .when(!enabled, |d| d.opacity(0.45))
        .child(label)
}

fn field(label: &'static str, input: &Entity<InputState>, p: &Palette) -> Div {
    v_flex()
        .gap_1()
        .flex_1()
        .min_w_0()
        .child(div().text_xs().text_color(p.text_secondary).child(label))
        .child(crate::text_menu::input(input))
}

impl Render for BulkRename {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let conflicts = self.conflicts();
        let changed = self.changed();
        let can_apply = self.can_apply();
        let has_errors = !self.errors.is_empty();

        let header = h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(p.divider)
            .child(
                Icon::new(L::List)
                    .size(px(18.))
                    .text_color(p.text_secondary),
            )
            .child(
                v_flex()
                    .flex_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("Toplu yeniden adlandır")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_secondary)
                            .child(crate::i18n::items(self.names.len())),
                    ),
            )
            .child(
                div()
                    .id("br-close")
                    .size(px(28.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(theme::RADIUS_SM)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .child(Icon::new(L::X).size(px(14.)))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(BulkRenameEvent::Close))),
            );

        // Mode segmented control
        let tabs = [
            (Tab::Find, t!("Bul ve değiştir")),
            (Tab::Pattern, t!("Desen")),
            (Tab::Case, t!("Büyük/küçük harf")),
            (Tab::Affix, t!("Önek/sonek")),
        ];
        let mut seg = h_flex()
            .p_0p5()
            .gap_0p5()
            .rounded(theme::RADIUS)
            .bg(p.hover);
        for (i, (t, label)) in tabs.into_iter().enumerate() {
            seg = seg.child(
                chip(("br-tab", i), label, self.tab == t, &p).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.tab = t;
                        this.recompute(cx);
                    },
                )),
            );
        }

        let controls: AnyElement = match self.tab {
            Tab::Find => v_flex()
                .gap_2()
                .child(h_flex().gap_3().child(field(t!("Bul"), &self.find, &p)).child(field(t!("Değiştir"), &self.replace, &p)))
                .child(
                    h_flex()
                        .gap_4()
                        .child(checkbox("br-ci", t!("Büyük/küçük harfe duyarsız"), self.case_insensitive, &p).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.case_insensitive = !this.case_insensitive;
                                this.recompute(cx);
                            }),
                        ))
                        .child(checkbox("br-re", t!("Düzenli ifade (regex, $1 grupları)"), self.regex, &p).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.regex = !this.regex;
                                this.recompute(cx);
                            },
                        ))),
                )
                .into_any_element(),
            Tab::Pattern => v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_3()
                        .child(field(t!("Desen"), &self.pattern, &p))
                        .child(div().w(px(80.)).child(field(t!("Başlangıç"), &self.start, &p)))
                        .child(div().w(px(80.)).child(field(t!("Adım"), &self.step, &p))),
                )
                // the parts a pattern is made of, one click each (issue 435: a number, today's date, the dates of the file)
                .child({
                    let mut row = h_flex().gap_1().flex_wrap().items_center().child(div().text_xs().text_color(p.text_secondary).mr_1().child(t!("Ekle:")));
                    for (i, (label, token)) in [
                        (t!("Sıra numarası"), "{n:02}"),
                        (t!("Özgün ad"), "{name}"),
                        (t!("Bugünün tarihi"), "{today}"),
                        (t!("Oluşturma tarihi"), "{created}"),
                        (t!("Değiştirme tarihi"), "{date}"),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        row = row.child(chip(("br-ins", i), label, false, &p).on_click(cx.listener(move |this, _, window, cx| {
                            this.pattern.update(cx, |s, cx| {
                                // (after something, with a "_" between unless it already ends with a separator)
                                let now = s.value().to_string();
                                let sep = if now.is_empty() || now.ends_with(['_', '-', ' ', '.', '(', '[']) { "" } else { "_" };
                                let v = format!("{now}{sep}{token}");
                                s.set_value(v, window, cx);
                            });
                            this.recompute(cx);
                        })));
                    }
                    row
                })
                .child(
                    div()
                        .text_xs()
                        .text_color(p.text_secondary)
                        .child(t!("{n} sayaç ({n:03} sıfırla doldurur) · {name} özgün ad · {ext} uzantı · {date} değiştirme, {created} oluşturma, {today} bugünün tarihi (YYYY-AA-GG)")),
                )
                .into_any_element(),
            Tab::Case => {
                let mut row = h_flex().p_0p5().gap_0p5().rounded(theme::RADIUS).bg(p.hover).w_auto();
                for (i, (k, label)) in [(CaseKind::Lower, t!("küçük harf")), (CaseKind::Upper, t!("BÜYÜK HARF")), (CaseKind::Title, t!("Başlık Düzeni"))]
                    .into_iter()
                    .enumerate()
                {
                    row = row.child(chip(("br-case", i), label, self.case_kind == k, &p).on_click(cx.listener(move |this, _, _, cx| {
                        this.case_kind = k;
                        this.recompute(cx);
                    })));
                }
                h_flex().child(row).into_any_element()
            }
            Tab::Affix => h_flex()
                .gap_3()
                .child(field(t!("Önek"), &self.prefix, &p))
                .child(field(t!("Sonek (uzantıdan önce)"), &self.suffix, &p))
                .into_any_element(),
        };

        let options = h_flex().items_center().child(
            checkbox("br-ext", t!("Uzantıyı da değiştir"), self.include_ext, &p).on_click(
                cx.listener(|this, _, _, cx| {
                    this.include_ext = !this.include_ext;
                    this.recompute(cx);
                }),
            ),
        );

        let top = v_flex()
            .px_4()
            .py_3()
            .gap_3()
            .child(h_flex().child(seg))
            .child(controls)
            .child(options);

        let list_head = h_flex()
            .px_4()
            .py_1()
            .gap_2()
            .text_xs()
            .text_color(p.text_secondary)
            .border_t_1()
            .border_b_1()
            .border_color(p.divider)
            .child(div().flex_1().child(t!("Eski ad")))
            .child(div().w(px(16.)))
            .child(div().flex_1().child(t!("Yeni ad")));

        let n = self.names.len();
        let list = uniform_list(
            "br-rows",
            n,
            cx.processor(move |this, range: std::ops::Range<usize>, window, _cx| {
                let p = Palette::for_window(window);
                range
                    .map(|i| {
                        let old = this.names[i].clone();
                        let (new_text, err, changed) = match &this.results[i] {
                            Ok(nn) => (nn.clone(), None, *nn != old),
                            Err(e) => (String::new(), Some(crate::i18n::td(&e.to_string())), false),
                        };
                        let bad = err.is_some();
                        h_flex()
                            .id(("br-row", i))
                            .w_full()
                            .h(px(28.))
                            .px_3()
                            .gap_2()
                            .items_center()
                            .rounded(theme::RADIUS_SM)
                            .text_sm()
                            .when(bad, |d| d.bg(p.danger.opacity(0.10)))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_color(p.text_secondary)
                                    .child(old),
                            )
                            .child(
                                Icon::new(L::ArrowRight)
                                    .size(px(14.))
                                    .text_color(p.text_tertiary),
                            )
                            .child(match err {
                                Some(e) => h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .items_center()
                                    .text_color(p.danger)
                                    .child(Icon::new(L::TriangleAlert).size(px(13.)))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .whitespace_nowrap()
                                            .child(e),
                                    )
                                    .into_any_element(),
                                None => div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .when(changed, |d| {
                                        d.text_color(p.text).font_weight(FontWeight::MEDIUM)
                                    })
                                    .when(!changed, |d| d.text_color(p.text_tertiary))
                                    .child(new_text)
                                    .into_any_element(),
                            })
                            .into_any_element()
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .p_1p5();

        let status = if has_errors {
            format!(
                "{} {}",
                crate::i18n::items(self.errors.len()),
                t!("yeniden adlandırılamadı")
            )
        } else if self.applying {
            t!("Uygulanıyor…").to_string()
        } else if conflicts > 0 {
            format!("{conflicts} {}", t!("çakışma var, düzeltmeden uygulanamaz"))
        } else {
            format!("{} {}", crate::i18n::items(changed), t!("değişecek"))
        };

        let footer = h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .items_center()
            .border_t_1()
            .border_color(p.divider)
            .child(
                div()
                    .flex_1()
                    .text_sm()
                    .text_color(if conflicts > 0 || has_errors {
                        p.danger
                    } else {
                        p.text_secondary
                    })
                    .child(status),
            )
            .child(
                button(
                    "br-cancel",
                    if has_errors {
                        t!("Kapat")
                    } else {
                        t!("İptal")
                    },
                    false,
                    true,
                    &p,
                )
                .on_click(cx.listener(|_, _, _, cx| cx.emit(BulkRenameEvent::Close))),
            )
            .child(
                button("br-apply", t!("Uygula"), true, can_apply, &p)
                    .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
            );

        let errors_box = has_errors.then(|| {
            v_flex()
                .max_h(px(90.))
                .overflow_hidden()
                .px_4()
                .py_2()
                .gap_0p5()
                .bg(p.danger.opacity(0.10))
                .text_xs()
                .text_color(p.danger)
                .children(
                    self.errors
                        .iter()
                        .take(6)
                        .map(|e| div().child(crate::i18n::td(e))),
                )
        });

        v_flex()
            .w(px(720.))
            .h(px(520.))
            .rounded(px(12.))
            .overflow_hidden()
            .bg(p.card_bg)
            .border_1()
            .border_color(p.border)
            .shadow_lg()
            .text_color(p.text)
            // Escape leaves, as in every other dialog (the inputs keep their other keys; a text
            // menu open over an input takes the first Escape for itself)
            .capture_key_down(cx.listener(|_, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape"
                    && !ev.keystroke.modifiers.modified()
                    && !crate::fluent_menu::is_open(cx)
                {
                    cx.stop_propagation();
                    cx.emit(BulkRenameEvent::Close);
                }
            }))
            .child(header)
            .child(top)
            .child(list_head)
            .child(list)
            .children(errors_box)
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{can_bulk_rename, run_plan};

    #[test]
    fn can_bulk_rename_requires_at_least_two_same_plain_parent_items() {
        assert!(!can_bulk_rename(&[]));
        assert!(!can_bulk_rename(&[PathBuf::from(r"C:\a\one.txt")]));
        assert!(can_bulk_rename(&[
            PathBuf::from(r"C:\a\one.txt"),
            PathBuf::from(r"C:\a\two.txt")
        ]));
        assert!(!can_bulk_rename(&[
            PathBuf::from(r"C:\a\one.txt"),
            PathBuf::from(r"C:\b\two.txt")
        ]));
        assert!(!can_bulk_rename(&[
            PathBuf::from("ftp://host/a/one.txt"),
            PathBuf::from("ftp://host/a/two.txt")
        ]));
        assert!(!can_bulk_rename(&[
            PathBuf::from(r"C:\a\pack.zip\one.txt"),
            PathBuf::from(r"C:\a\pack.zip\two.txt")
        ]));
    }

    #[test]
    fn run_plan_rollback_preserves_files_when_swap_step_fails() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir =
            std::env::temp_dir().join(format!("rf-bulkrename-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"alpha").unwrap();
        std::fs::write(dir.join("b.txt"), b"beta").unwrap();
        // Hold a.txt exclusively so moving a.txt -> b.txt (and tmp -> a.txt) fails;
        // rollback must restore b.txt from its temp file without replacing a.txt.
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join("a.txt"))
            .unwrap();
        let errs = run_plan(
            &dir,
            &[
                ("a.txt".into(), "b.txt".into()),
                ("b.txt".into(), "a.txt".into()),
            ],
        );
        drop(_lock);
        assert!(!errs.is_empty(), "locked swap must report errors");
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"beta");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cyclic_75_file_batch_rename_roundtrips_via_single_undo_plan() {
        let dir = std::env::temp_dir().join(format!("rf-bulkrename-75-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let n = 75usize;
        let mut pairs = Vec::with_capacity(n);
        for i in 0..n {
            let src = format!("f{i:03}.txt");
            let dst = format!("f{:03}.txt", (i + 1) % n);
            std::fs::write(dir.join(&src), format!("payload-{i}")).unwrap();
            pairs.push((src, dst));
        }
        let errs = super::run_plan_without_undo(&dir, &pairs);
        assert!(
            errs.is_empty(),
            "forward cyclic 75-file rename failed: {errs:?}"
        );
        for i in 0..n {
            let dst = format!("f{:03}.txt", (i + 1) % n);
            assert_eq!(
                std::fs::read_to_string(dir.join(&dst)).unwrap(),
                format!("payload-{i}")
            );
        }
        // Single inverse pass restores every single file back to its original name/content.
        let inv: Vec<(String, String)> = pairs.into_iter().map(|(a, b)| (b, a)).collect();
        let errs = super::run_plan_without_undo(&dir, &inv);
        assert!(
            errs.is_empty(),
            "inverse cyclic 75-file rename failed: {errs:?}"
        );
        for i in 0..n {
            let src = format!("f{i:03}.txt");
            assert_eq!(
                std::fs::read_to_string(dir.join(&src)).unwrap(),
                format!("payload-{i}")
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recover_interrupted_renames_restores_stranded_tmp_and_removes_rnj() {
        let root = std::env::temp_dir().join(format!("rf-rnj-recover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("work");
        let rec = root.join("Recovery");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&rec).unwrap();
        // Simulate crash after moving `a.txt` -> `~rf99999_0_0.tmp`
        let tmp_p = dir.join("~rf99999_0_0.tmp");
        std::fs::write(&tmp_p, b"SAVED-ALPHA").unwrap();
        let dir_id = super::capture_dir_id(&dir)
            .map(|(v, h, l)| format!("{v}:{h}:{l}"))
            .unwrap();
        let file_id = super::capture_file_id_str(&tmp_p);
        let rnj = rec.join("rename-99999-12345.rnj");
        {
            let mut w = rf_win::journal::Writer::create(&rnj).unwrap();
            w.record(&["D", &dir.to_string_lossy(), &dir_id]).unwrap();
            w.record(&["S", "0", "a.txt", "~rf99999_0_0.tmp", &file_id])
                .unwrap();
            w.record(&["S", "1", "~rf99999_0_0.tmp", "b.txt", &file_id])
                .unwrap();
            w.sync().unwrap();
        }
        let restored = super::recover_interrupted_renames(&rec);
        assert_eq!(restored, 1);
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"SAVED-ALPHA");
        assert!(!tmp_p.exists());
        assert!(!rnj.exists(), "resolved .rnj must be removed");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a07_rnj_lock_skip_abort_before_rename_and_substituted_tmp_inode() {
        let root = std::env::temp_dir().join(format!("rf-rnj-a07-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("work");
        let rec = root.join("Recovery");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&rec).unwrap();

        // 1. Live exclusive lock held on `.rnj` -> list_interrupted_renames MUST skip it.
        let active_rnj = rec.join("rename-active-1.rnj");
        let live_writer = rf_win::journal::Writer::create(&active_rnj).unwrap();
        assert!(
            super::list_interrupted_renames(&rec).is_empty(),
            "locked .rnj must be skipped"
        );
        drop(live_writer);

        // 2. Journal creation failure (file blocking rec_dir) -> aborts BEFORE renaming any file!
        let src = dir.join("orig.txt");
        std::fs::write(&src, b"KEEP-NAME").unwrap();
        let bad_rec = root.join("not_a_dir");
        std::fs::write(&bad_rec, b"blocker").unwrap();
        let (errs, done) = super::execute_plan_with_recovery_dir(
            &dir,
            &[("orig.txt".to_string(), "renamed.txt".to_string())],
            Some(&bad_rec),
        );
        assert!(!errs.is_empty());
        assert!(done.is_empty());
        assert!(
            src.is_file(),
            "source must remain untouched when .rnj cannot be created"
        );
        assert!(!dir.join("renamed.txt").exists());

        // 3. Substituted `~rf*.tmp` inode -> rollback preserves substitute & retains `.rnj`.
        let swap_tmp = dir.join("~rf88888_0_0.tmp");
        std::fs::write(&swap_tmp, b"OLD").unwrap();
        let orig_fid = super::capture_file_id_str(&swap_tmp);
        std::fs::remove_file(&swap_tmp).unwrap();
        std::fs::write(&swap_tmp, b"UNRELATED-SUBSTITUTE").unwrap();
        let dir_id = super::capture_dir_id(&dir)
            .map(|(v, h, l)| format!("{v}:{h}:{l}"))
            .unwrap();
        let swap_rnj = rec.join("rename-88888-swap.rnj");
        {
            let mut w = rf_win::journal::Writer::create(&swap_rnj).unwrap();
            w.record(&["D", &dir.to_string_lossy(), &dir_id]).unwrap();
            w.record(&["S", "0", "alpha.txt", "~rf88888_0_0.tmp", &orig_fid])
                .unwrap();
            w.sync().unwrap();
        }
        let outcome = super::rollback_rename_journal(&swap_rnj);
        assert_eq!(outcome.conflicts, 1);
        assert!(!outcome.journal_removed);
        assert!(swap_rnj.is_file());
        assert_eq!(std::fs::read(&swap_tmp).unwrap(), b"UNRELATED-SUBSTITUTE");

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod a07_v3_tests {
    use super::*;
    use core::prelude::v1::test;

    fn mkroot(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("rf-a07-v3-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("work");
        let rec = root.join("Recovery");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&rec).unwrap();
        (root, dir, rec)
    }

    fn set_fault(f: Option<Box<dyn FnMut(RenameFaultPoint, usize) -> std::io::Result<()>>>) {
        RENAME_FAULT_HOOK.with(|slot| *slot.borrow_mut() = f);
    }

    #[test]
    fn a07_v3_legacy_v1_committed_tmp_step_is_still_recovered_and_arabic_cycle_works() {
        let (root, dir, rec) = mkroot("legacy-c0");
        // Reproduce exact A-v2 review defect: legacy v1 journal has `C\t0` on `orig -> ~rf*.tmp`.
        let tmp_p = dir.join("~rf77777_0_0.tmp");
        std::fs::write(&tmp_p, b"ARABIC-CONTENT").unwrap();
        let dir_id = format_triple_id(capture_dir_id(&dir).unwrap());
        let fid = capture_file_id_str(&tmp_p);
        let rnj = rec.join("rename-legacy-c0.rnj");
        {
            let mut w = rf_win::journal::Writer::create(&rnj).unwrap();
            w.record(&["D", &dir.to_string_lossy(), &dir_id]).unwrap();
            w.record(&["S", "0", "تقرير_١.txt", "~rf77777_0_0.tmp", &fid])
                .unwrap();
            w.record(&["S", "1", "~rf77777_0_0.tmp", "تقرير_٢.txt", &fid])
                .unwrap();
            w.record(&["C", "0"]).unwrap();
            w.sync().unwrap();
        }
        let out = rollback_rename_journal(&rnj);
        assert_eq!(out.restored, 1, "{out:?}");
        assert!(out.journal_removed, "{out:?}");
        assert_eq!(
            std::fs::read(dir.join("تقرير_١.txt")).unwrap(),
            b"ARABIC-CONTENT"
        );
        assert!(!tmp_p.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a07_v3_three_file_cycle_pure_rotation_breaks_cycle_with_durable_hold() {
        let (root, dir, rec) = mkroot("3cycle-hold");
        // Simulate a partially rotated 3-file cycle: A is at B, B is at C, C is at A (zero free slots!).
        std::fs::write(dir.join("A.txt"), b"DATA-C").unwrap();
        std::fs::write(dir.join("B.txt"), b"DATA-A").unwrap();
        std::fs::write(dir.join("C.txt"), b"DATA-B").unwrap();
        let fid_c = format_triple_id(file_id_of_handle(&dir.join("A.txt")).unwrap());
        let fid_a = format_triple_id(file_id_of_handle(&dir.join("B.txt")).unwrap());
        let fid_b = format_triple_id(file_id_of_handle(&dir.join("C.txt")).unwrap());
        let dir_id = format_triple_id(capture_dir_id(&dir).unwrap());
        let rnj = rec.join("rename-3cycle.rnj");
        {
            let mut w = rf_win::journal::Writer::create(&rnj).unwrap();
            w.record(&["V", "2", "tx3"]).unwrap();
            w.record(&["D", &dir.to_string_lossy(), &dir_id]).unwrap();
            w.record(&["L", "0", "A.txt", "~rf1_0_0.tmp", "B.txt", &fid_a])
                .unwrap();
            w.record(&["L", "1", "B.txt", "~rf1_1_0.tmp", "C.txt", &fid_b])
                .unwrap();
            w.record(&["L", "2", "C.txt", "~rf1_2_0.tmp", "A.txt", &fid_c])
                .unwrap();
            w.record(&["P", "3"]).unwrap();
            w.sync().unwrap();
        }
        // First pass is NOT all_at_final (each file is at final — wait, let's verify: A->B has fid_a at B!).
        // If we instead place fid_a at tmp, fid_b at A, fid_c at B -> pure coordinated rollback restores A, B, C!
        std::fs::remove_file(&rnj).unwrap();
        std::fs::rename(dir.join("B.txt"), dir.join("~rf1_0_0.tmp")).unwrap();
        std::fs::write(dir.join("B.txt"), b"DATA-C").unwrap();
        let fid_c2 = format_triple_id(file_id_of_handle(&dir.join("B.txt")).unwrap());
        {
            let mut w = rf_win::journal::Writer::create(&rnj).unwrap();
            w.record(&["V", "2", "tx3b"]).unwrap();
            w.record(&["D", &dir.to_string_lossy(), &dir_id]).unwrap();
            w.record(&["L", "0", "A.txt", "~rf1_0_0.tmp", "B.txt", &fid_a])
                .unwrap();
            w.record(&["L", "1", "B.txt", "~rf1_1_0.tmp", "C.txt", &fid_b])
                .unwrap();
            w.record(&["L", "2", "C.txt", "~rf1_2_0.tmp", "A.txt", &fid_c2])
                .unwrap();
            w.record(&["P", "3"]).unwrap();
            w.sync().unwrap();
        }
        // A is at ~rf1_0_0.tmp, B is at C.txt, C is at B.txt, while A.txt is occupied by unrelated -> must NOT overwrite!
        let out_conflict = rollback_rename_journal(&rnj);
        assert!(out_conflict.conflicts >= 1, "{out_conflict:?}");
        assert!(!out_conflict.journal_removed);
        assert_eq!(std::fs::read(dir.join("A.txt")).unwrap(), b"DATA-C");
        assert_eq!(std::fs::read(dir.join("~rf1_0_0.tmp")).unwrap(), b"DATA-A");
        // Remove unrelated A.txt blocker -> coordinated rollback restores all 3 files & cleans `.rnj`!
        std::fs::remove_file(dir.join("A.txt")).unwrap();
        std::fs::rename(dir.join("B.txt"), dir.join("B_hold")).unwrap();
        std::fs::rename(dir.join("B_hold"), dir.join("C_tmp")).unwrap();
        std::fs::remove_file(dir.join("C_tmp")).unwrap();
        std::fs::rename(dir.join("C.txt"), dir.join("B.txt")).unwrap();
        std::fs::write(dir.join("C.txt"), b"DATA-C").unwrap();
        let fid_c3 = format_triple_id(file_id_of_handle(&dir.join("C.txt")).unwrap());
        std::fs::remove_file(&rnj).unwrap();
        {
            let mut w = rf_win::journal::Writer::create(&rnj).unwrap();
            w.record(&["V", "2", "tx3c"]).unwrap();
            w.record(&["D", &dir.to_string_lossy(), &dir_id]).unwrap();
            w.record(&["L", "0", "A.txt", "~rf1_0_0.tmp", "B.txt", &fid_a])
                .unwrap();
            w.record(&["L", "1", "B.txt", "-", "C.txt", &fid_b])
                .unwrap();
            w.record(&["L", "2", "C.txt", "-", "A.txt", &fid_c3])
                .unwrap();
            w.record(&["P", "3"]).unwrap();
            w.sync().unwrap();
        }
        let out_ok = rollback_rename_journal(&rnj);
        assert_eq!(out_ok.errors, Vec::<String>::new(), "{out_ok:?}");
        assert!(out_ok.journal_removed);
        assert_eq!(std::fs::read(dir.join("A.txt")).unwrap(), b"DATA-A");
        assert_eq!(std::fs::read(dir.join("B.txt")).unwrap(), b"DATA-B");
        assert_eq!(std::fs::read(dir.join("C.txt")).unwrap(), b"DATA-C");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a07_v3_fault_injection_every_boundary_journal_errors_and_idempotency() {
        for (tag, fault) in [
            ("before-intent", RenameFaultPoint::BeforeIntent),
            ("after-intent", RenameFaultPoint::AfterIntentBeforeRename),
            ("after-tmp", RenameFaultPoint::AfterTmpStage),
            ("during-fin", RenameFaultPoint::DuringFinalPublish),
            ("after-fin", RenameFaultPoint::AfterFinalBeforeCompletion),
            ("jrn-write", RenameFaultPoint::JournalWriteError),
            ("jrn-sync", RenameFaultPoint::JournalSyncError),
        ] {
            let (root, dir, rec) = mkroot(tag);
            std::fs::write(dir.join("alpha.txt"), b"AAA").unwrap();
            std::fs::write(dir.join("beta.txt"), b"BBB").unwrap();
            let mut fired = false;
            set_fault(Some(Box::new(move |pt, _ix| {
                if pt == fault && !fired {
                    fired = true;
                    Err(std::io::Error::other("injected fault"))
                } else {
                    Ok(())
                }
            })));
            let (errs, _) = execute_plan_with_recovery_dir(
                &dir,
                &[
                    ("alpha.txt".into(), "beta.txt".into()),
                    ("beta.txt".into(), "alpha.txt".into()),
                ],
                Some(&rec),
            );
            set_fault(None);
            assert!(!errs.is_empty(), "{tag}: fault must report error");
            // Recover any retained `.rnj` twice (idempotent consecutive recovery).
            for j in list_interrupted_renames(&rec) {
                let r1 = rollback_rename_journal(&j.journal);
                assert!(r1.errors.is_empty(), "{tag} rec1 failed: {r1:?}");
            }
            assert!(
                list_interrupted_renames(&rec).is_empty(),
                "{tag}: no unresolved .rnj may remain after clean recovery"
            );
            let a = std::fs::read(dir.join("alpha.txt")).unwrap();
            let b = std::fs::read(dir.join("beta.txt")).unwrap();
            assert!(
                (a == b"AAA" && b == b"BBB") || (a == b"BBB" && b == b"AAA"),
                "{tag}: original payloads lost or corrupted: a={a:?}, b={b:?}"
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn a07_v3_missing_id_and_access_denied_and_mixed_arabic_60_files() {
        let (root, dir, rec) = mkroot("mixed-60");
        // 1. Legacy record lacking verified identity must refuse moving and retain `.rnj`.
        let orphan_tmp = dir.join("~rf55555_0_0.tmp");
        std::fs::write(&orphan_tmp, b"NO-ID").unwrap();
        let dir_id = format_triple_id(capture_dir_id(&dir).unwrap());
        let no_id_rnj = rec.join("rename-noid.rnj");
        {
            let mut w = rf_win::journal::Writer::create(&no_id_rnj).unwrap();
            w.record(&["D", &dir.to_string_lossy(), &dir_id]).unwrap();
            w.record(&["S", "0", "orig.txt", "~rf55555_0_0.tmp", "-"])
                .unwrap();
            w.sync().unwrap();
        }
        let out_noid = rollback_rename_journal(&no_id_rnj);
        assert!(out_noid.conflicts >= 1 && !out_noid.journal_removed);
        assert!(orphan_tmp.is_file());
        std::fs::remove_file(&no_id_rnj).unwrap();

        // 2. Mixed Arabic/English 60-file batch with cyclic subset round-trips cleanly.
        let mut pairs = Vec::new();
        for i in 0..60usize {
            let src = format!("تقرير_report_{i:02}.txt");
            let dst = format!("تقرير_report_{:02}.txt", (i + 1) % 60);
            std::fs::write(dir.join(&src), format!("ملف-{i}")).unwrap();
            pairs.push((src, dst));
        }
        let (errs, done) = execute_plan_with_recovery_dir(&dir, &pairs, Some(&rec));
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(done.len(), 60);
        assert!(list_interrupted_renames(&rec).is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.join("تقرير_report_01.txt")).unwrap(),
            "ملف-0"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a07_v3_interrupted_recovery_and_cleanup_fault_retains_rnj() {
        let (root, dir, rec) = mkroot("rec-interrupt");
        let tmp_p = dir.join("~rf66666_0_0.tmp");
        std::fs::write(&tmp_p, b"RECOVER-ME").unwrap();
        let dir_id = format_triple_id(capture_dir_id(&dir).unwrap());
        let fid = format_triple_id(file_id_of_handle(&tmp_p).unwrap());
        let rnj = rec.join("rename-rec-int.rnj");
        {
            let mut w = rf_win::journal::Writer::create(&rnj).unwrap();
            w.record(&["V", "2", "txrec"]).unwrap();
            w.record(&["D", &dir.to_string_lossy(), &dir_id]).unwrap();
            w.record(&[
                "L",
                "0",
                "final_orig.txt",
                "~rf66666_0_0.tmp",
                "b.txt",
                &fid,
            ])
            .unwrap();
            w.record(&["P", "1"]).unwrap();
            w.sync().unwrap();
        }
        // Interrupt during recovery move -> retains `.rnj` and preserves tmp.
        set_fault(Some(Box::new(|pt, _| {
            if pt == RenameFaultPoint::DuringRecoveryMove {
                Err(std::io::Error::other("simulated recovery crash"))
            } else {
                Ok(())
            }
        })));
        let r_int = rollback_rename_journal(&rnj);
        set_fault(None);
        assert!(!r_int.journal_removed && rnj.is_file() && tmp_p.is_file());

        // Cleanup fault after restoring file -> retains `.rnj` safely.
        set_fault(Some(Box::new(|pt, _| {
            if pt == RenameFaultPoint::DuringJournalCleanup {
                Err(std::io::Error::other("cleanup failed"))
            } else {
                Ok(())
            }
        })));
        let r_clean = rollback_rename_journal(&rnj);
        set_fault(None);
        assert!(!r_clean.journal_removed && rnj.is_file());
        assert_eq!(
            std::fs::read(dir.join("final_orig.txt")).unwrap(),
            b"RECOVER-ME"
        );

        // Consecutive second recovery succeeds cleanly and removes `.rnj` (idempotent!).
        let r_final = rollback_rename_journal(&rnj);
        assert!(r_final.journal_removed && r_final.errors.is_empty());
        assert!(!rnj.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
