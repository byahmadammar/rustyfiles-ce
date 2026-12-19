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
    if !succeeded.is_empty() {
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
    pub conflicts: usize,
    pub errors: Vec<String>,
    pub has_corrupt_tail: bool,
    pub journal_removed: bool,
}

fn capture_dir_id(path: &std::path::Path) -> Option<(u32, u32, u32)> {
    rf_win::fastdelete::dir_identity(path).ok()
}

fn capture_file_id_str(path: &std::path::Path) -> String {
    match rf_win::fastdelete::file_identity(path) {
        Ok(id) => format!(
            "{}:{}:{}",
            id.volume_serial, id.file_index_high, id.file_index_low
        ),
        Err(_) => "-".to_string(),
    }
}

fn parse_triple_id(s: &str) -> Option<(u32, u32, u32)> {
    if s == "-" || s.is_empty() {
        return None;
    }
    let mut it = s.split(':');
    Some((
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    ))
}

fn file_id_of_handle(path: &std::path::Path) -> std::io::Result<(u32, u32, u32)> {
    let id = rf_win::fastdelete::file_identity(path)?;
    Ok((id.volume_serial, id.file_index_high, id.file_index_low))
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
                    .filter(|r| r.first().map(String::as_str) == Some("S"))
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

/// Rolls back stranded `~rf*.tmp` swap files recorded in a single `.rnj` journal, verifying
/// directory `NodeIdentity` and per-step file `NodeIdentity` before non-replacing rename.
/// Retains the `.rnj` file whenever any error, conflict, inode mismatch, or corrupt CRC tail occurs.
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

    let mut target_dir: Option<(std::path::PathBuf, Option<(u32, u32, u32)>)> = None;
    let mut steps: Vec<(usize, String, String, Option<(u32, u32, u32)>)> = Vec::new();
    let mut committed = HashSet::<usize>::new();
    for r in &report.records {
        match r.first().map(String::as_str) {
            Some("D") if r.len() >= 2 => {
                let dir_id = r.get(2).and_then(|s| parse_triple_id(s));
                target_dir = Some((std::path::PathBuf::from(&r[1]), dir_id));
            }
            Some("S") if r.len() >= 5 => {
                if let Ok(ix) = r[1].parse::<usize>() {
                    steps.push((ix, r[2].clone(), r[3].clone(), parse_triple_id(&r[4])));
                }
            }
            Some("S") if r.len() == 3 => {
                steps.push((steps.len(), r[1].clone(), r[2].clone(), None));
            }
            Some("C") if r.len() >= 2 => {
                if let Ok(ix) = r[1].parse::<usize>() {
                    committed.insert(ix);
                }
            }
            _ => {}
        }
    }
    let Some((dir, expected_dir_id)) = target_dir else {
        out.errors.push(format!(
            "rename journal '{}' missing target directory record",
            journal_path.display()
        ));
        return out;
    };
    if let Some(exp_id) = expected_dir_id
        && capture_dir_id(&dir) != Some(exp_id)
    {
        out.errors.push(format!(
            "target directory '{}' identity changed; refusing automatic rename rollback",
            dir.display()
        ));
        return out;
    }

    for (ix, orig, tmp, expected_file_id) in steps.iter().rev() {
        if committed.contains(ix) || !tmp.starts_with("~rf") || !tmp.ends_with(".tmp") {
            continue;
        }
        let tmp_path = dir.join(tmp);
        let orig_path = dir.join(orig);
        if std::fs::symlink_metadata(&tmp_path).is_err() {
            continue;
        }
        if let Some(exp_fid) = expected_file_id {
            match file_id_of_handle(&tmp_path) {
                Ok(actual) if actual == *exp_fid => {}
                Ok(_) => {
                    out.conflicts += 1;
                    out.errors.push(format!(
                        "temp file '{}' identity mismatch; preserved untouched",
                        tmp_path.display()
                    ));
                    continue;
                }
                Err(e) => {
                    out.errors.push(format!(
                        "cannot verify temp file '{}': {e}",
                        tmp_path.display()
                    ));
                    continue;
                }
            }
        }
        if std::fs::symlink_metadata(&orig_path).is_ok() {
            out.conflicts += 1;
            continue;
        }
        match rf_win::fileops::rename_no_replace(&tmp_path, &orig_path) {
            Ok(()) => out.restored += 1,
            Err(e) => out.errors.push(format!(
                "failed restoring '{}' -> '{}': {e}",
                tmp_path.display(),
                orig_path.display()
            )),
        }
    }

    if out.errors.is_empty() && out.conflicts == 0 && !out.has_corrupt_tail {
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

fn create_rename_journal(
    rec_dir: &std::path::Path,
    dir: &std::path::Path,
    steps: &[rename::Step],
) -> std::io::Result<(std::path::PathBuf, rf_win::journal::Writer)> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    std::fs::create_dir_all(rec_dir)?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let nonce = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = rec_dir.join(format!("rename-{}-{ts}-{nonce:x}.rnj", std::process::id()));
    let mut w = rf_win::journal::Writer::create(&path)?;
    let dir_id = capture_dir_id(dir)
        .map(|(v, h, l)| format!("{v}:{h}:{l}"))
        .unwrap_or_else(|| "-".to_string());
    let dir_str = dir.to_string_lossy().into_owned();
    let written = (|| -> std::io::Result<()> {
        w.record(&["D", &dir_str, &dir_id])?;
        for (ix, s) in steps.iter().enumerate() {
            let fid = capture_file_id_str(&dir.join(&s.from));
            let ix_s = ix.to_string();
            w.record(&["S", &ix_s, &s.from, &s.to, &fid])?;
        }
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
    let pid = std::process::id();
    let tmp = |i: usize| {
        let mut n = 0;
        loop {
            let name = format!("~rf{pid}_{i}_{n}.tmp");
            if !dir.join(&name).exists() {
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
    // Fail BEFORE renaming any file if `.rnj` creation or initial sync fails (Codex A07).
    let mut journal_handle = match rec_dir {
        Some(rd) => match create_rename_journal(rd, dir, &steps) {
            Ok((jp, w)) => Some((jp, w)),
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
    let temp_names: HashSet<String> = temps.borrow().values().cloned().collect();
    let mut orig_of_tmp = std::collections::HashMap::<String, String>::new();
    for s in &steps {
        if temp_names.contains(&s.to) {
            orig_of_tmp.insert(s.to.clone(), s.from.clone());
        }
    }
    let mut errors = Vec::new();
    let mut succeeded = Vec::new();
    let mut dead: HashSet<String> = HashSet::new(); // temp names that never got created
    for (ix, s) in steps.into_iter().enumerate() {
        if dead.contains(&s.from) {
            continue;
        }
        if let Err(e) = rf_win::fileops::rename_no_replace(&dir.join(&s.from), &dir.join(&s.to)) {
            let shown = orig_of_tmp.get(&s.from).unwrap_or(&s.from);
            errors.push(format!("{shown} → {}: {e}", s.to));
            if orig_of_tmp.contains_key(&s.to) {
                dead.insert(s.to.clone());
            } else if let Some(orig) = orig_of_tmp.get(&s.from) {
                if let Err(re) =
                    rf_win::fileops::rename_no_replace(&dir.join(&s.from), &dir.join(orig))
                {
                    errors.push(format!("{orig} (kept as {}): {re}", s.from));
                }
            }
        } else {
            if let Some((_, ref mut w)) = journal_handle {
                let ix_s = ix.to_string();
                let _ = w.record(&["C", &ix_s]);
                let _ = w.sync();
            }
            if !temp_names.contains(&s.to) {
                let from = orig_of_tmp
                    .get(&s.from)
                    .cloned()
                    .unwrap_or_else(|| s.from.clone());
                succeeded.push((from, s.to.clone()));
            }
        }
    }
    if let Some((jp, w)) = journal_handle {
        drop(w);
        if errors.is_empty() {
            let _ = std::fs::remove_file(jp);
        }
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
