//! The items on the clipboard to be MOVED (Ctrl+X), which the lists draw faded until they are pasted or the clipboard holds something
//! else, as Explorer does (issue 201: "The opacity of a file remains the same after cutting it").
//!
//! The mark lives as long as the clipboard content it was made with: the clipboard's sequence number, read once our cut is on it, is
//! kept with the paths; any later change of the clipboard (a copy here or in any other program, a paste that moved the items) gives
//! another number and the mark is gone.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rf_win::fileops::Transfer;

struct Marks {
    paths: HashSet<PathBuf>,
    /// The clipboard's sequence number with our cut on it; `None` until the clipboard has been written.
    seq: Option<u32>,
}

static MARKS: Mutex<Option<Marks>> = Mutex::new(None);

/// A cut of `paths` is being put on the clipboard (or `None`: a copy, which ends an earlier cut's marks).
pub fn cutting(paths: Option<&[PathBuf]>) {
    let mut m = MARKS.lock().unwrap_or_else(|e| e.into_inner());
    *m = paths.map(|p| Marks {
        paths: p.iter().cloned().collect(),
        seq: None,
    });
}

/// The clipboard now holds the cut (called on the thread that wrote it, right after).
pub fn written(paths: &[PathBuf]) {
    let mut m = MARKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(marks) = m.as_mut()
        && marks.seq.is_none()
        && paths.iter().all(|p| marks.paths.contains(p))
    {
        marks.seq = Some(rf_win::clipboard::sequence());
    }
}

/// Whether there is a cut to draw at all (the lists ask this once per frame before asking per item).
pub fn any() -> bool {
    let mut m = MARKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(marks) = m.as_ref()
        && let Some(seq) = marks.seq
        && seq != rf_win::clipboard::sequence()
    {
        *m = None;
    }
    m.is_some()
}

/// Whether `path` is cut (call after [`any`]).
pub fn is_cut(path: &Path) -> bool {
    MARKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|m| m.paths.contains(path))
}

/// Esc cancels a pending cut (issue 1927): the marks go, and the clipboard is emptied so a later paste cannot still
/// move the items. Only our own cut is emptied: a clipboard changed since (a copy here or in any other program) holds
/// something else now and is left alone. True when there was a cut to cancel, so that Esc does nothing else.
pub fn cancel() -> bool {
    let paths: Vec<PathBuf> = {
        let mut m = MARKS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(marks) = m.as_ref()
            && let Some(seq) = marks.seq
            && seq != rf_win::clipboard::sequence()
        {
            *m = None;
        }
        match m.take() {
            Some(marks) => marks.paths.into_iter().collect(),
            None => return false,
        }
    };
    empty_if_cut(paths);
    true
}

/// A paste here moved `paths` (the clipboard's cut) into another folder. The paste does not change the clipboard, so the
/// marks stayed: the next Esc went to cancelling a cut that was already done and the selection stayed (issue 1927's Esc
/// needed pressing twice), and a second paste tried to move the files from where they no longer are. As Explorer does
/// after a cut is pasted, the marks go and the clipboard is emptied, if it still holds exactly that cut.
pub fn pasted(kind: Transfer, paths: &[PathBuf]) {
    if kind != Transfer::Move {
        return;
    }
    forget(paths);
    empty_if_cut(paths.to_vec());
}

/// The marks go if they are of a cut that `paths` were moved out of (an earlier cut of other items keeps its own).
fn forget(paths: &[PathBuf]) {
    let mut m = MARKS.lock().unwrap_or_else(|e| e.into_inner());
    if m.as_ref()
        .is_some_and(|marks| paths.iter().any(|p| marks.paths.contains(p)))
    {
        *m = None;
    }
}

/// Empties the clipboard if it still holds exactly the cut `paths`. OpenClipboard can wait on other apps: never on the UI
/// thread. Reading the clipboard inside the job also covers a cut whose write is still queued ahead of it on the same
/// thread, and one changed in between.
fn empty_if_cut(paths: Vec<PathBuf>) {
    rf_win::sta::run_clipboard(move |owner| {
        let clip = rf_win::clipboard::get_files(owner)
            .map_err(|e| log::warn!("clipboard: {e:#}"))
            .ok()
            .flatten();
        if clip.is_some_and(|(clip, kind)| is_our_cut(&clip, kind, &paths))
            && let Err(e) = rf_win::clipboard::clear(owner)
        {
            log::warn!("clipboard: {e:#}");
        }
    });
}

/// Whether the clipboard still holds exactly the cut `paths` to be moved, and not a copy or another program's files.
fn is_our_cut(clip: &[PathBuf], kind: Transfer, paths: &[PathBuf]) -> bool {
    kind == Transfer::Move && clip.len() == paths.len() && clip.iter().all(|p| paths.contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_files_to_be_moved_are_our_cut() {
        let paths = vec![
            PathBuf::from(r"C:\a\one.txt"),
            PathBuf::from(r"C:\a\two.txt"),
        ];
        assert!(is_our_cut(&paths, Transfer::Move, &paths));
        assert!(
            is_our_cut(
                &paths.iter().rev().cloned().collect::<Vec<_>>(),
                Transfer::Move,
                &paths
            ),
            "the order on the clipboard does not matter"
        );
        assert!(
            !is_our_cut(&paths, Transfer::Copy, &paths),
            "a copy is not a pending move"
        );
        assert!(
            !is_our_cut(&paths[..1], Transfer::Move, &paths),
            "fewer files are another cut"
        );
        assert!(
            !is_our_cut(
                &[
                    PathBuf::from(r"C:\a\one.txt"),
                    PathBuf::from(r"C:\b\three.txt")
                ],
                Transfer::Move,
                &paths
            ),
            "other files are another program's"
        );
    }

    #[test]
    fn a_pasted_cut_loses_its_marks_and_another_cut_keeps_them() {
        let cut = vec![
            PathBuf::from(r"C:\a\one.txt"),
            PathBuf::from(r"C:\a\two.txt"),
        ];
        cutting(Some(&cut));
        forget(&[PathBuf::from(r"C:\b\other.txt")]);
        assert!(
            is_cut(&cut[0]),
            "a paste of other items leaves this cut as it was"
        );
        forget(&cut);
        assert!(
            !is_cut(&cut[0]) && !is_cut(&cut[1]),
            "once moved, the items are no longer drawn as cut"
        );
    }
}
