//! Comparing the folders of the two panes: what the other folder lacks, which file is newer, which differs in size, and, when
//! asked for, which files of the same size and time differ in their contents.
//!
//! Only the two folders themselves are compared, not the folders inside them: a folder that both sides have is equal here. The
//! comparison reads nothing from the disk but the contents check ([`same_content`]), which the caller runs off the UI thread.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

/// Two times this close count as the same: FAT and exFAT keep a file's time to 2 seconds, so a copy on a USB stick would
/// otherwise look older or newer than its original.
pub const TIME_SLACK_MS: i64 = 2_000;

/// What an item is, seen from the other folder. An item that the other folder has as it is gets no mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mark {
    /// The other folder has no item of that name.
    Unique,
    /// The other folder's file of that name is older.
    Newer,
    /// The other folder's file of that name is newer.
    Older,
    /// Same time, another size.
    Differs,
    /// A file on one side, a folder of the same name on the other.
    KindDiffers,
    /// Same size and time, other contents (known only after a contents check).
    ContentDiffers,
}

impl Mark {
    /// Whether the item is one to copy to the other side: what is missing there, newer here, or not the same. An older file is
    /// not (copying it would replace the newer one), nor a file against a folder (neither can replace the other).
    pub fn worth_copying(self) -> bool {
        !matches!(self, Mark::Older | Mark::KindDiffers)
    }
}

/// The facts of one item the comparison needs.
#[derive(Clone, Copy, Debug)]
pub struct Item<'a> {
    pub name: &'a str,
    pub dir: bool,
    pub size: u64,
    /// Unix time in milliseconds; 0 = unknown.
    pub modified_ms: i64,
}

impl<'a> Item<'a> {
    pub fn of(e: &'a crate::Entry) -> Self {
        Item {
            name: &e.name,
            dir: e.is_dir(),
            size: e.size,
            modified_ms: e.modified_ms,
        }
    }
}

/// The key two names meet on: the name in lower case, as Windows does not tell "Photo.JPG" from "photo.jpg" in one folder.
/// Nothing else is folded, unlike `entry::fold_case`: "kır.txt" and "kir.txt" are two files for Windows, and so are a composed
/// and a decomposed "é" (NTFS keeps names as they were written, without normalizing them), so they are two here.
pub fn name_key(name: &str) -> String {
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    name.chars().flat_map(char::to_lowercase).collect()
}

/// A finished contents check of one pair of files, kept with the facts it was made on: once a file changes, it no longer counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentCheck {
    pub size: u64,
    pub left_ms: i64,
    pub right_ms: i64,
    pub same: bool,
}

/// Contents checks by [`name_key`].
pub type ContentChecks = HashMap<String, ContentCheck>;

/// How many items carry each mark, on one side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub unique: usize,
    pub newer: usize,
    pub older: usize,
    pub differs: usize,
}

impl Summary {
    pub fn total(&self) -> usize {
        self.unique + self.newer + self.older + self.differs
    }
}

/// The marks of one side, by [`name_key`].
#[derive(Clone, Debug, Default)]
pub struct Marks {
    pub by_key: HashMap<String, Mark>,
    pub summary: Summary,
}

impl Marks {
    pub fn get(&self, name: &str) -> Option<Mark> {
        self.by_key.get(&name_key(name)).copied()
    }
}

/// The marks of both folders.
#[derive(Clone, Debug, Default)]
pub struct Comparison {
    pub left: Marks,
    pub right: Marks,
}

/// Compares the items of the left folder with those of the right one. `checks` are the contents checks made so far (keyed and
/// sided as [`content_pairs`] gives them).
pub fn compare(left: &[Item], right: &[Item], checks: &ContentChecks) -> Comparison {
    let right_by_key: HashMap<String, &Item> =
        right.iter().map(|i| (name_key(i.name), i)).collect();
    let mut out = Comparison::default();
    let mut matched: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for l in left {
        let key = name_key(l.name);
        let Some(r) = right_by_key.get(&key) else {
            out.left.add(key, Mark::Unique);
            continue;
        };
        matched.insert(r.name);
        if let Some((lm, rm)) = pair_marks(l, r, checks.get(&key)) {
            out.left.add(key.clone(), lm);
            out.right.add(key, rm);
        }
    }
    for r in right {
        if !matched.contains(r.name) {
            out.right.add(name_key(r.name), Mark::Unique);
        }
    }
    out
}

impl Marks {
    fn add(&mut self, key: String, mark: Mark) {
        match mark {
            Mark::Unique => self.summary.unique += 1,
            Mark::Newer => self.summary.newer += 1,
            Mark::Older => self.summary.older += 1,
            Mark::Differs | Mark::KindDiffers | Mark::ContentDiffers => self.summary.differs += 1,
        }
        self.by_key.insert(key, mark);
    }
}

/// The marks of two items of the same name, left's first; `None` when they are equal.
fn pair_marks(l: &Item, r: &Item, check: Option<&ContentCheck>) -> Option<(Mark, Mark)> {
    match (l.dir, r.dir) {
        (true, true) => return None,
        (true, false) | (false, true) => return Some((Mark::KindDiffers, Mark::KindDiffers)),
        (false, false) => {}
    }
    // (an unknown time, as some network and phone folders give, says nothing: only the size is compared then)
    if l.modified_ms != 0 && r.modified_ms != 0 {
        let gap = l.modified_ms - r.modified_ms;
        if gap > TIME_SLACK_MS {
            return Some((Mark::Newer, Mark::Older));
        }
        if gap < -TIME_SLACK_MS {
            return Some((Mark::Older, Mark::Newer));
        }
    }
    if l.size != r.size {
        return Some((Mark::Differs, Mark::Differs));
    }
    match check {
        Some(c)
            if c.size == l.size
                && c.left_ms == l.modified_ms
                && c.right_ms == r.modified_ms
                && !c.same =>
        {
            Some((Mark::ContentDiffers, Mark::ContentDiffers))
        }
        _ => None,
    }
}

/// A pair of files whose contents are worth reading: same name, size and time, so nothing else tells them apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentPair {
    pub key: String,
    pub left_name: String,
    pub right_name: String,
    pub size: u64,
    pub left_ms: i64,
    pub right_ms: i64,
}

impl ContentPair {
    /// The check of this pair, with `same` its answer.
    pub fn checked(&self, same: bool) -> ContentCheck {
        ContentCheck {
            size: self.size,
            left_ms: self.left_ms,
            right_ms: self.right_ms,
            same,
        }
    }
}

/// The pairs a contents check reads, leaving out those already checked on the same facts. Empty files are equal without
/// reading them.
pub fn content_pairs(left: &[Item], right: &[Item], checks: &ContentChecks) -> Vec<ContentPair> {
    let right_by_key: HashMap<String, &Item> =
        right.iter().map(|i| (name_key(i.name), i)).collect();
    left.iter()
        .filter(|l| !l.dir && l.size > 0)
        .filter_map(|l| {
            let key = name_key(l.name);
            let r = right_by_key.get(&key)?;
            if r.dir || pair_marks(l, r, None).is_some() {
                return None;
            }
            let pair = ContentPair {
                key,
                left_name: l.name.to_string(),
                right_name: r.name.to_string(),
                size: l.size,
                left_ms: l.modified_ms,
                right_ms: r.modified_ms,
            };
            match checks.get(&pair.key) {
                Some(c) if *c == pair.checked(c.same) => None,
                _ => Some(pair),
            }
        })
        .collect()
}

/// Whether two readers give the same bytes. `cancelled` is asked between chunks; `None` when it said yes. `progress` gets the
/// bytes read from each side since the last call.
pub fn same_reader(
    a: &mut dyn Read,
    b: &mut dyn Read,
    progress: &mut dyn FnMut(u64),
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<Option<bool>> {
    const CHUNK: usize = 1 << 20;
    let mut x = vec![0u8; CHUNK];
    let mut y = vec![0u8; CHUNK];
    loop {
        if cancelled() {
            return Ok(None);
        }
        let n = fill(a, &mut x)?;
        let m = fill(b, &mut y)?;
        if n != m || x[..n] != y[..m] {
            return Ok(Some(false));
        }
        if n == 0 {
            return Ok(Some(true));
        }
        progress(n as u64);
    }
}

/// Reads until `buf` is full or the reader ends: a reader may give less than asked for before its end (a network file does),
/// and the two sides' chunks must line up.
fn fill(r: &mut dyn Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Whether two files have the same contents (see [`same_reader`]). Files of other sizes are told apart without reading them.
pub fn same_content(
    a: &Path,
    b: &Path,
    progress: &mut dyn FnMut(u64),
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<Option<bool>> {
    let mut fa = std::fs::File::open(a)?;
    let mut fb = std::fs::File::open(b)?;
    if fa.metadata()?.len() != fb.metadata()?.len() {
        return Ok(Some(false));
    }
    same_reader(&mut fa, &mut fb, progress, cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, size: u64, modified_ms: i64) -> Item<'_> {
        Item {
            name,
            dir: false,
            size,
            modified_ms,
        }
    }

    fn dir(name: &str) -> Item<'_> {
        Item {
            name,
            dir: true,
            size: 0,
            modified_ms: 1_000_000,
        }
    }

    const T: i64 = 1_700_000_000_000;

    #[test]
    fn what_one_side_lacks_is_unique_on_the_other() {
        let left = [file("a.txt", 1, T), dir("photos")];
        let right = [file("b.txt", 1, T)];
        let c = compare(&left, &right, &ContentChecks::new());
        assert_eq!(c.left.get("a.txt"), Some(Mark::Unique));
        assert_eq!(c.left.get("photos"), Some(Mark::Unique));
        assert_eq!(c.right.get("b.txt"), Some(Mark::Unique));
        assert_eq!(
            c.left.summary,
            Summary {
                unique: 2,
                ..Summary::default()
            }
        );
        assert_eq!(
            c.right.summary,
            Summary {
                unique: 1,
                ..Summary::default()
            }
        );
    }

    #[test]
    fn the_newer_file_is_newer_and_the_other_older() {
        let c = compare(
            &[file("a.txt", 1, T + 60_000)],
            &[file("a.txt", 1, T)],
            &ContentChecks::new(),
        );
        assert_eq!(c.left.get("a.txt"), Some(Mark::Newer));
        assert_eq!(c.right.get("a.txt"), Some(Mark::Older));
        assert!(Mark::Newer.worth_copying());
        assert!(!Mark::Older.worth_copying());
    }

    #[test]
    fn times_two_seconds_apart_are_the_same_time() {
        // a copy on a FAT stick keeps its time to two seconds
        let c = compare(
            &[file("a.txt", 5, T + 1_999)],
            &[file("a.txt", 5, T)],
            &ContentChecks::new(),
        );
        assert_eq!(c.left.summary.total(), 0);
        assert_eq!(c.right.summary.total(), 0);
        let c = compare(
            &[file("a.txt", 5, T)],
            &[file("a.txt", 5, T + 2_001)],
            &ContentChecks::new(),
        );
        assert_eq!(c.left.get("a.txt"), Some(Mark::Older));
    }

    #[test]
    fn same_time_and_another_size_differ_on_both_sides() {
        let c = compare(
            &[file("a.txt", 5, T)],
            &[file("a.txt", 6, T)],
            &ContentChecks::new(),
        );
        assert_eq!(c.left.get("a.txt"), Some(Mark::Differs));
        assert_eq!(c.right.get("a.txt"), Some(Mark::Differs));
    }

    #[test]
    fn a_file_against_a_folder_differs_in_kind_and_two_folders_are_equal() {
        let c = compare(
            &[file("x", 5, T), dir("d")],
            &[dir("x"), dir("d")],
            &ContentChecks::new(),
        );
        assert_eq!(c.left.get("x"), Some(Mark::KindDiffers));
        assert_eq!(c.right.get("x"), Some(Mark::KindDiffers));
        assert_eq!(c.left.get("d"), None);
        assert_eq!(c.left.summary.differs, 1);
        // a file cannot replace a folder, nor a folder a file: neither side is one to select for copying
        assert!(!Mark::KindDiffers.worth_copying());
        assert!(Mark::Differs.worth_copying());
    }

    #[test]
    fn an_unknown_time_compares_by_size_only() {
        let c = compare(
            &[file("a.txt", 5, 0)],
            &[file("a.txt", 5, T)],
            &ContentChecks::new(),
        );
        assert_eq!(c.left.summary.total(), 0);
        let c = compare(
            &[file("a.txt", 5, 0)],
            &[file("a.txt", 7, T)],
            &ContentChecks::new(),
        );
        assert_eq!(c.left.get("a.txt"), Some(Mark::Differs));
    }

    #[test]
    fn names_meet_whatever_their_case() {
        let c = compare(
            &[file("Résumé.PDF", 5, T)],
            &[file("rÉsumÉ.pdf", 5, T)],
            &ContentChecks::new(),
        );
        assert_eq!(c.left.summary.total(), 0, "{:?}", c.left);
        assert_eq!(c.right.summary.total(), 0, "{:?}", c.right);
    }

    #[test]
    fn a_composed_and_a_decomposed_name_are_two_files() {
        // NTFS keeps both in one folder: "é" composed on one side, decomposed (as a Mac writes it) on the other
        let c = compare(
            &[file("résumé.pdf", 5, T)],
            &[file("re\u{301}sume\u{301}.pdf", 5, T)],
            &ContentChecks::new(),
        );
        assert_eq!(c.left.get("résumé.pdf"), Some(Mark::Unique));
        assert_eq!(c.right.get("re\u{301}sume\u{301}.pdf"), Some(Mark::Unique));
    }

    #[test]
    fn dotless_i_is_another_letter() {
        let c = compare(
            &[file("kır.txt", 5, T)],
            &[file("kir.txt", 5, T)],
            &ContentChecks::new(),
        );
        assert_eq!(c.left.get("kır.txt"), Some(Mark::Unique));
        assert_eq!(c.right.get("kir.txt"), Some(Mark::Unique));
    }

    #[test]
    fn a_contents_check_marks_files_that_differ_until_one_changes() {
        let left = [file("a.bin", 5, T), file("b.bin", 5, T)];
        let right = [file("a.bin", 5, T), file("b.bin", 5, T)];
        let pairs = content_pairs(&left, &right, &ContentChecks::new());
        assert_eq!(pairs.len(), 2);
        let mut checks = ContentChecks::new();
        checks.insert(pairs[0].key.clone(), pairs[0].checked(false));
        checks.insert(pairs[1].key.clone(), pairs[1].checked(true));
        let c = compare(&left, &right, &checks);
        assert_eq!(c.left.get("a.bin"), Some(Mark::ContentDiffers));
        assert_eq!(c.right.get("a.bin"), Some(Mark::ContentDiffers));
        assert_eq!(c.left.get("b.bin"), None);
        assert_eq!(c.left.summary.differs, 1);
        // checked pairs are not read again
        assert!(content_pairs(&left, &right, &checks).is_empty());
        // the file changed (same size, another time within the slack): the old answer no longer counts, and it is read again
        let left = [file("a.bin", 5, T + 1_000), file("b.bin", 5, T)];
        assert_eq!(compare(&left, &right, &checks).left.get("a.bin"), None);
        assert_eq!(content_pairs(&left, &right, &checks).len(), 1);
    }

    #[test]
    fn only_files_nothing_else_tells_apart_are_read() {
        let left = [
            file("newer", 5, T + 60_000),
            file("size", 5, T),
            file("empty", 0, T),
            dir("d"),
            file("alone", 5, T),
            file("same", 9, T),
        ];
        let right = [
            file("newer", 5, T),
            file("size", 6, T),
            file("empty", 0, T),
            dir("d"),
            file("same", 9, T),
        ];
        let pairs = content_pairs(&left, &right, &ContentChecks::new());
        assert_eq!(
            pairs
                .iter()
                .map(|p| p.left_name.as_str())
                .collect::<Vec<_>>(),
            ["same"]
        );
    }

    #[test]
    fn readers_compare_by_their_bytes_across_chunks() {
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let mut other = big.clone();
        let never = || false;
        let mut read = 0u64;
        assert_eq!(
            same_reader(&mut &big[..], &mut &other[..], &mut |n| read += n, &never).unwrap(),
            Some(true)
        );
        assert_eq!(read, big.len() as u64);
        other[2_500_000] ^= 1;
        assert_eq!(
            same_reader(&mut &big[..], &mut &other[..], &mut |_| {}, &never).unwrap(),
            Some(false)
        );
        assert_eq!(
            same_reader(&mut &big[..10], &mut &big[..11], &mut |_| {}, &never).unwrap(),
            Some(false)
        );
        assert_eq!(
            same_reader(&mut &big[..], &mut &big[..], &mut |_| {}, &|| true).unwrap(),
            None
        );
    }

    /// A reader that gives at most a few bytes at a time, as a network file can.
    struct Trickle<'a>(&'a [u8]);
    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(7).min(self.0.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    #[test]
    fn short_reads_do_not_make_equal_files_differ() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 97) as u8).collect();
        assert_eq!(
            same_reader(&mut Trickle(&data), &mut &data[..], &mut |_| {}, &|| false).unwrap(),
            Some(true)
        );
    }

    #[test]
    fn files_on_disk_are_compared() {
        let dir = std::env::temp_dir().join(format!("rf-panecompare-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, c) = (dir.join("a"), dir.join("b"), dir.join("c"));
        std::fs::write(&a, b"hello").unwrap();
        std::fs::write(&b, b"hello").unwrap();
        std::fs::write(&c, b"hellO").unwrap();
        let never = || false;
        assert_eq!(
            same_content(&a, &b, &mut |_| {}, &never).unwrap(),
            Some(true)
        );
        assert_eq!(
            same_content(&a, &c, &mut |_| {}, &never).unwrap(),
            Some(false)
        );
        std::fs::write(&c, b"hello!").unwrap();
        assert_eq!(
            same_content(&a, &c, &mut |_| {}, &never).unwrap(),
            Some(false)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
