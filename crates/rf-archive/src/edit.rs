//! Editing archives: [`add`] files / folders under an inner directory and [`delete`] entries.
//!
//! Every edit rewrites the archive into `<archive>.part` next to it and atomically renames that
//! over the original on success. Errors and cancellation remove the `.part` file and leave the
//! original untouched.
//!
//! * zip: untouched entries are raw-copied (no recompression, encrypted entries stay as they
//!   are, no password needed); new entries are deflated, AES-256 encrypted when the archive
//!   already holds encrypted entries and a password was given.
//! * 7z: untouched blocks are copied as they are encoded (solid ones stay solid); a solid block
//!   that loses entries to a delete is encoded again with LZMA2, new entries too. An encrypted
//!   archive stays encrypted with the same password.
//! * tar, tar.gz, tar.zst, tar.xz: streamed through and re-compressed with the same codec.
//!
//! The password in [`Options`] is only used to *read* encrypted content and to keep an already
//! protected archive protected; an unprotected archive is never encrypted by an edit.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use anyhow::{Context, Result, bail};

use super::{
    CHUNK, Cancelled, CompressCtx, Item, Kind, Options, PasswordError, Progress, collect, kind_of,
    names, open_7z_archive, open_source, open_stream, sanitize, split_name, sz_content_methods,
    sz_content_methods_mt, sz_is_encrypted, sz_password, sz_put, tar_put, volume, zip_put,
    zstd_level,
};
use volume::ReadSeek;

/// What an edit did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EditStats {
    /// Files added.
    pub added_files: u64,
    /// Folders added (including the ones inside added folders).
    pub added_dirs: u64,
    /// Top-level added items that were auto-renamed (`name (2).ext`) because the name existed.
    pub renamed: u64,
    /// Archive entries removed (a deleted folder counts all of its entries).
    pub removed: u64,
    /// Size of the archive after the edit.
    pub archive_bytes: u64,
}

/// Whether [`add`] / [`delete`] can modify this archive: zip, 7z, tar, tar.gz, tar.zst, tar.xz
/// (not RAR, ISO, single-file gz / xz / zst, or split volumes).
pub fn is_editable(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if volume::split_number(&name).is_some() {
        return false;
    }
    matches!(
        kind_of(path),
        Some(
            Kind::Zip
                | Kind::SevenZ
                | Kind::Tar
                | Kind::TarGz
                | Kind::TarZst
                | Kind::TarXz
                | Kind::TarBz2
        )
    )
}

/// Canonical form of an inner path: `/` separated, no empty / `.` components, no edge slashes.
fn norm(name: &str) -> String {
    name.replace('\\', "/")
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect::<Vec<_>>()
        .join("/")
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// Adds files / folders from disk under `inner_dir` (`/` separated path inside the archive,
/// `""` = root). A top-level name that already exists inside `inner_dir` becomes `name (2).ext`
/// (folders: `name (2)`); the archive itself is never added to itself. Symlinks / junctions are
/// skipped like in [`crate::compress`]. See the module docs for the per-format behaviour.
pub fn add(
    archive: &Path,
    sources: &[PathBuf],
    inner_dir: &str,
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<EditStats> {
    ensure_editable(archive)?;
    if sources.is_empty() {
        bail!(crate::tr::tr("Eklenecek öğe yok"));
    }
    let inner = norm(inner_dir);
    if !inner.is_empty() {
        sanitize(&inner)?;
    }
    let part = part_path(archive);
    let mut items = collect(sources, &[archive.to_path_buf(), part])?;

    // Names that already exist in the archive (files, folders and the folders they imply).
    let mut taken: HashSet<String> = HashSet::new();
    for e in super::list_with(archive, opts)? {
        let n = norm(&e.path);
        let mut acc = String::new();
        for comp in n.split('/') {
            acc = join(&acc, comp);
            taken.insert(acc.to_lowercase());
        }
    }

    // Resolve top-level collisions, then move everything under `inner`.
    let mut tops: Vec<(String, String)> = Vec::new(); // (old top, new top)
    let mut renamed = 0u64;
    for it in &items {
        let top = it.name.split('/').next().unwrap_or("").to_string();
        if tops.iter().any(|(o, _)| *o == top) {
            continue;
        }
        let is_dir = it.is_dir && !it.name.contains('/');
        let mut new = top.clone();
        let mut n = 2;
        while taken.contains(&join(&inner, &new).to_lowercase()) {
            let (stem, ext) = if is_dir {
                (top.as_str(), "")
            } else {
                split_name(&top)
            };
            new = format!("{stem} ({n}){ext}");
            n += 1;
        }
        if new != top {
            renamed += 1;
        }
        taken.insert(join(&inner, &new).to_lowercase());
        tops.push((top, new));
    }
    for it in &mut items {
        let (top, rest) = match it.name.split_once('/') {
            Some((t, r)) => (t.to_string(), Some(r.to_string())),
            None => (it.name.clone(), None),
        };
        let new = &tops
            .iter()
            .find(|(o, _)| *o == top)
            .expect("top registered above")
            .1;
        let name = match rest {
            Some(r) => format!("{new}/{r}"),
            None => new.clone(),
        };
        it.name = join(&inner, &name);
    }

    let added_files = items.iter().filter(|i| !i.is_dir).count() as u64;
    let added_dirs = items.iter().filter(|i| i.is_dir).count() as u64;
    let info = rewrite(
        archive,
        opts,
        &|_| false,
        &|_| None,
        items,
        progress,
        cancelled,
    )?;
    Ok(EditStats {
        added_files,
        added_dirs,
        renamed,
        removed: info.removed,
        archive_bytes: info.archive_bytes,
    })
}

/// Removes entries from the archive. A folder path removes the folder entry and everything
/// below it. Paths use `/` and match exactly (case-sensitive, like the stored names). If nothing
/// matches, the archive is left untouched and `removed` is 0.
pub fn delete(
    archive: &Path,
    inner_paths: &[String],
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<EditStats> {
    ensure_editable(archive)?;
    let paths: Vec<String> = inner_paths
        .iter()
        .map(|p| norm(p))
        .filter(|p| !p.is_empty())
        .collect();
    if paths.is_empty() {
        bail!(crate::tr::tr("Silinecek öğe yok"));
    }
    let prefixes: Vec<String> = paths.iter().map(|p| format!("{p}/")).collect();
    let removed = |name: &str| {
        let n = norm(name);
        paths
            .iter()
            .zip(&prefixes)
            .any(|(p, pre)| n == *p || n.starts_with(pre.as_str()))
    };
    let info = rewrite(
        archive,
        opts,
        &removed,
        &|_| None,
        Vec::new(),
        progress,
        cancelled,
    )?;
    Ok(EditStats {
        removed: info.removed,
        archive_bytes: info.archive_bytes,
        ..Default::default()
    })
}

/// Validates a single path component typed by the user (rename / new folder).
fn valid_name(name: &str) -> Result<()> {
    let bad = name.is_empty()
        || name == "."
        || name == ".."
        || name.chars().any(|c| {
            matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control()
        });
    if bad {
        bail!(crate::tr::tr("Geçersiz ad"));
    }
    Ok(())
}

/// Every name that exists in the archive (lower-cased), including the folders entries imply.
fn existing_names(archive: &Path, opts: &Options) -> Result<(HashSet<String>, Vec<String>)> {
    let mut taken = HashSet::new();
    let mut raw = Vec::new();
    for e in super::list_with(archive, opts)? {
        let n = norm(&e.path);
        let mut acc = String::new();
        for comp in n.split('/') {
            acc = join(&acc, comp);
            taken.insert(acc.to_lowercase());
        }
        raw.push(n);
    }
    Ok((taken, raw))
}

/// Renames the file or folder `from` (`/` separated inner path) to `to_name` (new last
/// component only). A folder rename moves every entry below it. Errors: "Geçersiz ad",
/// "Öğe bulunamadı", "Bu adda bir öğe zaten var" (case-insensitive; a case-only change of the
/// same item is allowed). `EditStats::renamed` counts the renamed entries. Same formats and
/// encryption behaviour as [`add`] / [`delete`].
pub fn rename(
    archive: &Path,
    from: &str,
    to_name: &str,
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<EditStats> {
    ensure_editable(archive)?;
    valid_name(to_name)?;
    let from = norm(from);
    if from.is_empty() {
        bail!(crate::tr::tr("Öğe bulunamadı"));
    }
    let prefix = format!("{from}/");
    let (taken, raw) = existing_names(archive, opts)?;
    if !raw.iter().any(|n| *n == from || n.starts_with(&prefix)) {
        bail!(crate::tr::tr("Öğe bulunamadı"));
    }
    let parent = from.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
    let new_from = join(parent, to_name);
    if new_from == from {
        return Ok(EditStats {
            archive_bytes: fs::metadata(archive).map(|m| m.len()).unwrap_or(0),
            ..Default::default()
        });
    }
    if new_from.to_lowercase() != from.to_lowercase() && taken.contains(&new_from.to_lowercase()) {
        bail!(crate::tr::tr("Bu adda bir öğe zaten var"));
    }
    let mapper = |name: &str| -> Option<String> {
        let n = norm(name);
        let slash = if name.ends_with('/') { "/" } else { "" };
        if n == from {
            Some(format!("{new_from}{slash}"))
        } else {
            n.strip_prefix(&prefix)
                .map(|rest| format!("{new_from}/{rest}{slash}"))
        }
    };
    let info = rewrite(
        archive,
        opts,
        &|_| false,
        &mapper,
        Vec::new(),
        progress,
        cancelled,
    )?;
    Ok(EditStats {
        renamed: info.mapped,
        archive_bytes: info.archive_bytes,
        ..Default::default()
    })
}

/// Adds an empty folder entry `inner_dir/name/`. Errors: "Geçersiz ad", "Bu adda bir öğe zaten
/// var" (case-insensitive). `EditStats::added_dirs` is 1 on success. Missing parent folders in
/// `inner_dir` are only implied (no extra entries are written).
pub fn create_dir(
    archive: &Path,
    inner_dir: &str,
    name: &str,
    opts: &Options,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<EditStats> {
    ensure_editable(archive)?;
    valid_name(name)?;
    let inner = norm(inner_dir);
    if !inner.is_empty() {
        sanitize(&inner)?;
    }
    let full = join(&inner, name);
    let (taken, _) = existing_names(archive, opts)?;
    if taken.contains(&full.to_lowercase()) {
        bail!(crate::tr::tr("Bu adda bir öğe zaten var"));
    }
    // The shared writers take an on-disk source for the metadata; use a scratch directory.
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let scratch = std::env::temp_dir().join(format!(
        "rf-archive-mkdir-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir_all(&scratch)?;
    let mtime = fs::metadata(&scratch).and_then(|m| m.modified()).ok();
    let item = Item {
        path: scratch.clone(),
        name: full,
        is_dir: true,
        size: 0,
        mtime,
    };
    let res = rewrite(
        archive,
        opts,
        &|_| false,
        &|_| None,
        vec![item],
        progress,
        cancelled,
    );
    let _ = fs::remove_dir(&scratch);
    let info = res?;
    Ok(EditStats {
        added_dirs: 1,
        archive_bytes: info.archive_bytes,
        ..Default::default()
    })
}

fn ensure_editable(archive: &Path) -> Result<()> {
    if !is_editable(archive) {
        bail!(crate::tr::tr("Bu arşiv biçimi düzenlenemez"));
    }
    Ok(())
}

fn part_path(archive: &Path) -> PathBuf {
    let mut s = archive.to_path_buf().into_os_string();
    s.push(".part");
    PathBuf::from(s)
}

struct Info {
    removed: u64,
    mapped: u64,
    archive_bytes: u64,
}

fn check(ctx: &mut CompressCtx) -> Result<()> {
    if (ctx.cancelled)() {
        ctx.was_cancelled = true;
        bail!("iptal");
    }
    Ok(())
}

/// Rewrites `archive` without the entries `removed` selects and with `items` appended.
fn rewrite(
    archive: &Path,
    opts: &Options,
    removed: &dyn Fn(&str) -> bool,
    mapper: &dyn Fn(&str) -> Option<String>,
    items: Vec<Item>,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<Info> {
    let kind = kind_of(archive).context(crate::tr::tr("Desteklenmeyen arşiv türü"))?;
    let part = part_path(archive);
    let _ = fs::remove_file(&part); // stale leftover of a crashed edit
    let new_total: u64 = items.iter().map(|i| i.size).sum();
    let mut ctx = CompressCtx {
        progress,
        cancelled,
        done: 0,
        total: new_total,
        last_emit: 0,
        was_cancelled: false,
        current: String::new(),
    };
    // Counts the entries `mapper` actually renamed.
    let mapped = Cell::new(0u64);
    let map = |n: &str| {
        let r = mapper(n);
        if r.is_some() {
            mapped.set(mapped.get() + 1);
        }
        r
    };
    let res = match kind {
        Kind::Zip => rewrite_zip(archive, &part, opts, removed, &map, &items, &mut ctx),
        Kind::SevenZ => rewrite_7z(archive, &part, opts, removed, &map, &items, &mut ctx),
        _ => rewrite_tar(kind, archive, &part, removed, &map, &items, &mut ctx),
    };
    match res {
        Ok(n) if n == 0 && items.is_empty() && mapped.get() == 0 => {
            let _ = fs::remove_file(&part);
            Ok(Info {
                removed: 0,
                mapped: 0,
                archive_bytes: fs::metadata(archive).map(|m| m.len()).unwrap_or(0),
            })
        }
        Ok(n) => {
            if let Err(e) = fs::rename(&part, archive) {
                let _ = fs::remove_file(&part);
                return Err(anyhow::Error::new(e).context(
                    crate::tr::tr("Arşiv güncellenemedi: {path}")
                        .replace("{path}", &archive.display().to_string()),
                ));
            }
            ctx.emit(true);
            Ok(Info {
                removed: n,
                mapped: mapped.get(),
                archive_bytes: fs::metadata(archive).map(|m| m.len()).unwrap_or(0),
            })
        }
        Err(e) => {
            let _ = fs::remove_file(&part);
            if ctx.was_cancelled || (ctx.cancelled)() {
                Err(Cancelled.into())
            } else {
                Err(e)
            }
        }
    }
}

fn rewrite_zip(
    archive: &Path,
    part: &Path,
    opts: &Options,
    removed: &dyn Fn(&str) -> bool,
    map: &dyn Fn(&str) -> Option<String>,
    items: &[Item],
    ctx: &mut CompressCtx,
) -> Result<u64> {
    let mut za = zip::ZipArchive::new(BufReader::new(open_source(archive)?))
        .context(crate::tr::tr("Zip dosyası okunamadı"))?;
    let mut encrypted = false;
    let mut keep_bytes = 0u64;
    for i in 0..za.len() {
        let f = za
            .by_index_raw(i)
            .context(crate::tr::tr("Zip girdisi okunamadı"))?;
        encrypted |= f.encrypted();
        let name = names::entry_name(
            f.name_raw(),
            f.name()
                .context(crate::tr::tr("Zip girdi adı çözülemedi"))?,
        )
        .into_owned();
        if !removed(&name) {
            keep_bytes += f.compressed_size();
        }
    }
    ctx.total += keep_bytes;
    let pw = if encrypted { opts.pw() } else { None };
    let mut zw = zip::ZipWriter::new(BufWriter::with_capacity(CHUNK, crate::create_part(part)?));
    let mut n_removed = 0u64;
    for i in 0..za.len() {
        check(ctx)?;
        let f = za
            .by_index_raw(i)
            .context(crate::tr::tr("Zip girdisi okunamadı"))?;
        let name = names::entry_name(
            f.name_raw(),
            f.name()
                .context(crate::tr::tr("Zip girdi adı çözülemedi"))?,
        )
        .into_owned();
        if removed(&name) {
            n_removed += 1;
            continue;
        }
        let csize = f.compressed_size();
        match map(&name) {
            Some(new) => zw
                .raw_copy_file_rename(f, new.as_str())
                .context(crate::tr::tr("Zip girdisi kopyalanamadı"))?,
            None => zw
                .raw_copy_file(f)
                .context(crate::tr::tr("Zip girdisi kopyalanamadı"))?,
        }
        ctx.current = name;
        ctx.done += csize;
        ctx.emit(false);
    }
    for item in items {
        zip_put(&mut zw, item, 5, pw, ctx)?;
    }
    zw.finish()?.flush()?;
    Ok(n_removed)
}

/// The old archive for raw block copies: a seek to where it already is keeps the read buffer.
struct Packed {
    r: BufReader<Box<dyn ReadSeek>>,
    at: Option<u64>,
}

/// [`Packed`] reporting the bytes copied and honouring cancel.
struct Copying<'a, 'b> {
    src: &'a mut Packed,
    ctx: &'a mut CompressCtx<'b>,
}

impl Read for Copying<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if (self.ctx.cancelled)() {
            self.ctx.was_cancelled = true;
            return Err(io::Error::other("iptal"));
        }
        let n = self.src.r.read(buf)?;
        self.src.at = self.src.at.map(|p| p + n as u64);
        self.ctx.done += n as u64;
        self.ctx.emit(false);
        Ok(n)
    }
}

impl Seek for Copying<'_, '_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        if let SeekFrom::Start(p) = to {
            if self.src.at == Some(p) {
                return Ok(p);
            }
        }
        let p = self.src.r.seek(to)?;
        self.src.at = Some(p);
        Ok(p)
    }
}

/// What the thread decoding a block sends: one kept entry's data in pieces, then `End`.
enum Piece {
    Data(Vec<u8>),
    End,
    Failed(sevenz_rust2::Error),
}

/// One kept entry's data from the decoding thread, as the encoder reads it.
struct Piped<'a, 'b> {
    rx: &'a mpsc::Receiver<Piece>,
    ctx: &'a RefCell<&'a mut CompressCtx<'b>>,
    buf: Vec<u8>,
    at: usize,
    end: bool,
}

impl Read for Piped<'_, '_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.end {
            return Ok(0);
        }
        {
            let mut c = self.ctx.borrow_mut();
            if (c.cancelled)() {
                c.was_cancelled = true;
                return Err(io::Error::other("iptal"));
            }
        }
        if self.at == self.buf.len() {
            match self.rx.recv() {
                Ok(Piece::Data(v)) => (self.buf, self.at) = (v, 0),
                Ok(Piece::End) => {
                    self.end = true;
                    return Ok(0);
                }
                Ok(Piece::Failed(e)) => return Err(io::Error::other(e)),
                Err(_) => return Err(io::Error::other("7z block decoder stopped")),
            }
        }
        let n = out.len().min(self.buf.len() - self.at);
        out[..n].copy_from_slice(&self.buf[self.at..self.at + n]);
        self.at += n;
        let mut c = self.ctx.borrow_mut();
        c.done += n as u64;
        c.emit(false);
        Ok(n)
    }
}

/// The decoding thread's source: fails once the encoder no longer wants its data.
struct Stoppable<'a> {
    r: BufReader<Box<dyn ReadSeek>>,
    stop: &'a AtomicBool,
}

impl Read for Stoppable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("iptal"));
        }
        self.r.read(buf)
    }
}

impl Seek for Stoppable<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.r.seek(to)
    }
}

/// 7z has no password check value: the smallest encrypted entry with a CRC is decoded to test it.
fn sz_check_password(archive: &Path, ar: &sevenz_rust2::Archive, opts: &Options) -> Result<()> {
    let aes = |b: &sevenz_rust2::Block| {
        b.coders
            .iter()
            .any(|c| c.encoder_method_id() == sevenz_rust2::EncoderMethod::ID_AES256_SHA256)
    };
    let pick = (0..ar.blocks.len())
        .filter(|&b| aes(&ar.blocks[b]))
        .map(|b| {
            let block = &ar.blocks[b];
            let first = ar.stream_map.block_first_file_index.get(b).copied();
            let first = first
                .filter(|&i| ar.stream_map.file_block_index.get(i) == Some(&Some(b)))
                .and_then(|i| ar.files.get(i));
            match first {
                Some(e)
                    if e.size > 0
                        && (e.has_crc || block.has_crc && e.size == block.get_unpack_size()) =>
                {
                    (false, e.size, b)
                }
                _ => (true, block.get_unpack_size(), b),
            }
        })
        .min();
    let Some((whole, _, b)) = pick else {
        return Ok(());
    };
    let pw = sz_password(opts);
    let mut src = BufReader::with_capacity(CHUNK, open_source(archive)?);
    let (mut want, mut read) = (0, 0);
    sevenz_rust2::BlockDecoder::new(1, b, ar, &pw, &mut src)
        .for_each_entries(&mut |e, r| {
            want += e.size;
            read += io::copy(r, &mut io::sink())?;
            Ok(whole)
        })
        .map_err(|e| super::map_7z_pw(e, opts))?;
    if read != want {
        return Err(PasswordError::Wrong.into());
    }
    Ok(())
}

/// Encodes block `b` again without the removed entries, decoded on a helper thread.
#[allow(clippy::too_many_arguments)]
fn sz_reencode<W: Write + Seek>(
    sw: &mut sevenz_rust2::ArchiveWriter<W>,
    archive: &Path,
    ar: &sevenz_rust2::Archive,
    b: usize,
    removed: &dyn Fn(&str) -> bool,
    map: &dyn Fn(&str) -> Option<String>,
    opts: &Options,
    ctx: &mut CompressCtx,
) -> std::result::Result<(), sevenz_rust2::Error> {
    let first = ar.stream_map.block_first_file_index[b];
    let span = ar.stream_map.file_block_index[first..]
        .iter()
        .take_while(|x| **x == Some(b))
        .count();
    let members = &ar.files[first..first + span];
    let keep: Vec<bool> = members
        .iter()
        .map(|e| e.has_stream && !removed(&e.name))
        .collect();
    let mut entries = Vec::new();
    for e in members
        .iter()
        .zip(&keep)
        .filter(|(_, k)| **k)
        .map(|(e, _)| e)
    {
        let mut entry = e.clone();
        if let Some(new) = map(&e.name) {
            entry.name = new;
        }
        entries.push(entry);
    }
    let pw = sz_password(opts);
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::sync_channel::<Piece>(4);
        let stop = &stop;
        s.spawn(move || {
            let mut k = 0;
            let res = open_source(archive)
                .map_err(sevenz_rust2::Error::from)
                .and_then(|f| {
                    let mut src = Stoppable {
                        r: BufReader::with_capacity(CHUNK, f),
                        stop,
                    };
                    // one thread decodes far faster than the encoder takes it in, and spares its memory
                    sevenz_rust2::BlockDecoder::new(1, b, ar, &pw, &mut src).for_each_entries(
                        &mut |e, r| {
                            // the decoder hands over the block's entries in order, one call each
                            let i = k;
                            k += 1;
                            if members.get(i).is_none_or(|m| !std::ptr::eq(e, m)) {
                                return Err(sevenz_rust2::Error::Other(
                                    "7z block entries out of order".into(),
                                ));
                            }
                            if !keep[i] {
                                return Ok(true);
                            }
                            let mut left = e.size;
                            while left > 0 {
                                let mut buf = vec![0u8; left.min(CHUNK as u64) as usize];
                                let n = r.read(&mut buf)?;
                                if n == 0 {
                                    return Err(
                                        io::Error::from(io::ErrorKind::UnexpectedEof).into()
                                    );
                                }
                                buf.truncate(n);
                                left -= n as u64;
                                if tx.send(Piece::Data(buf)).is_err() {
                                    return Ok(false);
                                }
                            }
                            Ok(tx.send(Piece::End).is_ok())
                        },
                    )
                });
            if let Err(e) = res {
                let _ = tx.send(Piece::Failed(e));
            }
        });
        let cell = RefCell::new(&mut *ctx);
        let readers = (0..entries.len())
            .map(|_| {
                sevenz_rust2::SourceReader::new(Piped {
                    rx: &rx,
                    ctx: &cell,
                    buf: Vec::new(),
                    at: 0,
                    end: false,
                })
            })
            .collect();
        let res = sw.push_archive_entries(entries, readers).map(|_| ());
        stop.store(true, Ordering::Relaxed);
        drop(rx);
        res
    })
}

/// Copies untouched blocks as they are, so a rename writes only a new header.
fn rewrite_7z(
    archive: &Path,
    part: &Path,
    opts: &Options,
    removed: &dyn Fn(&str) -> bool,
    map: &dyn Fn(&str) -> Option<String>,
    items: &[Item],
    ctx: &mut CompressCtx,
) -> Result<u64> {
    // Header-encrypted archives only open with the password; otherwise look at the coders.
    let (ar, header_encrypted) = match open_7z_archive(archive, &Options::default()) {
        Ok(a) => (a, false),
        Err(e) if e.downcast_ref::<PasswordError>() == Some(&PasswordError::Required) => {
            (open_7z_archive(archive, opts)?, true)
        }
        Err(e) => return Err(e),
    };
    let encrypted = header_encrypted || sz_is_encrypted(&ar);
    if encrypted && opts.pw().is_none() {
        return Err(PasswordError::Required.into());
    }
    // The new header is encrypted with this password, and copied blocks are never decoded.
    if encrypted && !header_encrypted {
        sz_check_password(archive, &ar, opts)?;
    }
    let pw = if encrypted { opts.pw() } else { None };

    let blocks = ar.blocks.len();
    let (mut files, mut gone, mut crcs, mut kept) = (
        vec![0usize; blocks],
        vec![0usize; blocks],
        vec![true; blocks],
        vec![0u64; blocks],
    );
    for (e, b) in ar.files.iter().zip(&ar.stream_map.file_block_index) {
        let Some(b) = b.filter(|_| e.has_stream) else {
            continue;
        };
        files[b] += 1;
        crcs[b] &= e.has_crc;
        if removed(&e.name) {
            gone[b] += 1;
        } else {
            kept[b] += e.size;
        }
    }
    // A raw copy needs every entry's CRC (a lone entry may keep it on the block).
    let raw: Vec<bool> = (0..blocks)
        .map(|b| gone[b] == 0 && (crcs[b] || files[b] == 1 && ar.blocks[b].has_crc))
        .collect();
    let (firsts, sizes) = (
        ar.stream_map.block_first_pack_stream_index(),
        ar.pack_sizes(),
    );
    for b in (0..blocks).filter(|&b| files[b] > 0) {
        ctx.total += if raw[b] {
            let end = firsts.get(b + 1).copied().unwrap_or(sizes.len());
            sizes.get(firsts[b]..end).map_or(0, |s| s.iter().sum())
        } else {
            kept[b]
        };
    }

    let file = crate::create_part(part).with_context(|| crate::tr::tr("7z oluşturulamadı"))?;
    let mut sw = sevenz_rust2::ArchiveWriter::new(BufWriter::with_capacity(CHUNK, file))
        .map_err(|e| anyhow::Error::new(e).context(crate::tr::tr("7z oluşturulamadı")))?;
    sw.set_content_methods(sz_content_methods_mt(5, pw, true, None));
    let mut src = Packed {
        r: BufReader::with_capacity(CHUNK, open_source(archive)?),
        at: None,
    };
    let mut n_removed = 0u64;
    let mut written = vec![false; blocks];
    for (e, b) in ar.files.iter().zip(&ar.stream_map.file_block_index) {
        if e.is_anti_item {
            continue;
        }
        if removed(&e.name) {
            n_removed += 1;
            continue;
        }
        check(ctx)?;
        let failed = |err: sevenz_rust2::Error| {
            anyhow::Error::new(err)
                .context(crate::tr::tr("7z'ye yazılamadı: {name}").replace("{name}", &e.name))
        };
        let Some(b) = b.filter(|_| e.has_stream) else {
            let mut entry = e.clone();
            if let Some(new) = map(&e.name) {
                entry.name = new;
            }
            sw.push_archive_entry::<&[u8]>(entry, None)
                .map_err(failed)?;
            continue;
        };
        // a block goes out whole, at its first kept entry
        if std::mem::replace(&mut written[b], true) {
            continue;
        }
        ctx.current = e.name.clone();
        if raw[b] {
            let mut from = Copying {
                src: &mut src,
                ctx: &mut *ctx,
            };
            sw.push_raw_block(&ar, b, &mut from, |e| {
                map(&e.name).unwrap_or_else(|| e.name.clone())
            })
            .map_err(failed)?;
        } else {
            sz_reencode(&mut sw, archive, &ar, b, removed, map, opts, ctx).map_err(failed)?;
        }
    }
    sw.set_content_methods(sz_content_methods(5, pw));
    for item in items {
        sz_put(&mut sw, item, ctx)?;
    }
    sw.finish()?.flush()?;
    Ok(n_removed)
}

fn rewrite_tar(
    kind: Kind,
    archive: &Path,
    part: &Path,
    removed: &dyn Fn(&str) -> bool,
    map: &dyn Fn(&str) -> Option<String>,
    items: &[Item],
    ctx: &mut CompressCtx,
) -> Result<u64> {
    let old_len = super::source_len(archive)?;
    ctx.total += old_len;
    let counter = Rc::new(Cell::new(0u64));
    let mut ar = tar::Archive::new(open_stream(kind, archive, counter.clone())?);
    let out = BufWriter::with_capacity(CHUNK, crate::create_part(part)?);
    let n: u64;
    let finish: Box<dyn FnOnce() -> io::Result<()>>;
    match kind {
        Kind::Tar => {
            let (k, out) = tar_copy(out, &mut ar, &counter, old_len, removed, map, items, ctx)?;
            n = k;
            finish = Box::new(move || out.into_inner().map_err(|e| e.into_error())?.flush());
        }
        Kind::TarGz => {
            let enc = flate2::write::GzEncoder::new(out, flate2::Compression::new(6));
            let (k, enc) = tar_copy(enc, &mut ar, &counter, old_len, removed, map, items, ctx)?;
            n = k;
            finish = Box::new(move || enc.finish()?.flush());
        }
        Kind::TarZst => {
            let enc = zstd::Encoder::new(out, zstd_level(5))?;
            let (k, enc) = tar_copy(enc, &mut ar, &counter, old_len, removed, map, items, ctx)?;
            n = k;
            finish = Box::new(move || enc.finish()?.flush());
        }
        Kind::TarXz => {
            let enc = lzma_rust2::XzWriter::new(out, lzma_rust2::XzOptions::with_preset(5))?;
            let (k, enc) = tar_copy(enc, &mut ar, &counter, old_len, removed, map, items, ctx)?;
            n = k;
            finish = Box::new(move || enc.finish()?.flush());
        }
        Kind::TarBz2 => {
            let enc = bzip2::write::BzEncoder::new(out, bzip2::Compression::new(6));
            let (k, enc) = tar_copy(enc, &mut ar, &counter, old_len, removed, map, items, ctx)?;
            n = k;
            finish = Box::new(move || enc.finish()?.flush());
        }
        _ => bail!(crate::tr::tr("Bu arşiv biçimi düzenlenemez")),
    }
    finish().context(crate::tr::tr("Arşiv yazılamadı"))?;
    Ok(n)
}

/// Copies the old tar entries (minus the removed ones) into a new builder, then the new items.
fn tar_copy<W: Write, R: Read>(
    w: W,
    ar: &mut tar::Archive<R>,
    counter: &Rc<Cell<u64>>,
    old_len: u64,
    removed: &dyn Fn(&str) -> bool,
    map: &dyn Fn(&str) -> Option<String>,
    items: &[Item],
    ctx: &mut CompressCtx,
) -> Result<(u64, W)> {
    let mut tb = tar::Builder::new(w);
    let mut n_removed = 0u64;
    for e in ar.entries().context(crate::tr::tr("Tar okunamadı"))? {
        check(ctx)?;
        let mut e = e.context(crate::tr::tr("Tar girdisi okunamadı"))?;
        let t = e.header().entry_type();
        if !(t.is_file() || t.is_dir() || t.is_contiguous() || t.is_symlink() || t.is_hard_link()) {
            continue; // pax / GNU metadata records are regenerated by the builder
        }
        let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
        if removed(&name) {
            n_removed += 1;
            continue;
        }
        let new_name = map(&name).unwrap_or_else(|| name.clone());
        let mut h = e.header().clone();
        if t.is_symlink() || t.is_hard_link() {
            let target = e
                .link_name()
                .context(crate::tr::tr("Tar bağlantısı okunamadı"))?
                .map(|l| l.into_owned());
            match target {
                Some(l) => tb.append_link(&mut h, &new_name, l)?,
                None => continue,
            }
        } else {
            tb.append_data(&mut h, &new_name, &mut e).with_context(|| {
                crate::tr::tr("Kopyalanamadı: {name}").replace("{name}", &name.to_string())
            })?;
        }
        ctx.current = name;
        ctx.done = counter.get();
        ctx.emit(false);
    }
    ctx.done = old_len;
    for item in items {
        tar_put(&mut tb, item, ctx)?;
    }
    Ok((n_removed, tb.into_inner()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompressOptions, Format, compress_with, extract_with, list_with};
    use std::fs::File;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "rf-edit2-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn opts(p: Option<&str>) -> Options {
        Options {
            password: p.map(String::from),
            ..Default::default()
        }
    }

    /// proje/{a.txt, sub/b.txt, sub/deep/c.txt, empty/}
    fn build(format: Option<Format>, name: &str, pw: Option<&str>) -> (PathBuf, PathBuf) {
        let out = tmp("b");
        let root = out.join("proje");
        fs::create_dir_all(root.join("sub/deep")).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::write(root.join("a.txt"), b"merhaba").unwrap();
        fs::write(root.join("sub/b.txt"), b"ikinci").unwrap();
        fs::write(root.join("sub/deep/c.txt"), b"ucuncu").unwrap();
        let arch = out.join(name);
        match format {
            Some(format) => {
                let co = CompressOptions {
                    password: pw.map(String::from),
                    ..Default::default()
                };
                compress_with(&[root], &arch, format, 5, &co, &mut |_| {}, &|| false).unwrap();
            }
            None => {
                // tar.gz has no writer in the public API; build it directly
                let enc = flate2::write::GzEncoder::new(
                    File::create(&arch).unwrap(),
                    flate2::Compression::new(6),
                );
                let mut tb = tar::Builder::new(enc);
                tb.append_dir_all("proje", &root).unwrap();
                tb.into_inner().unwrap().finish().unwrap();
            }
        }
        (out, arch)
    }

    fn names(arch: &Path, o: &Options) -> Vec<String> {
        let mut v: Vec<String> = list_with(arch, o)
            .unwrap()
            .iter()
            .map(|e| norm(&e.path))
            .collect();
        v.sort();
        v
    }

    fn run_rename(arch: &Path, from: &str, to: &str, o: &Options) -> Result<EditStats> {
        rename(arch, from, to, o, &mut |_| {}, &|| false)
    }

    fn err(r: Result<EditStats>) -> String {
        format!("{:#}", r.unwrap_err())
    }

    fn check_format(format: Option<Format>, name: &str) {
        let (out, arch) = build(format, name, None);
        let o = opts(None);
        // file
        let st = run_rename(&arch, "proje/a.txt", "z.txt", &o).unwrap();
        assert_eq!(st.renamed, 1);
        let n = names(&arch, &o);
        assert!(
            n.contains(&"proje/z.txt".to_string()) && !n.contains(&"proje/a.txt".to_string()),
            "{n:?}"
        );
        // folder (with explicit dir entry and children)
        let st = run_rename(&arch, "proje/sub", "yeni", &o).unwrap();
        assert!(st.renamed >= 3, "{st:?}");
        let n = names(&arch, &o);
        assert!(n.contains(&"proje/yeni/deep/c.txt".to_string()), "{n:?}");
        assert!(!n.iter().any(|x| x.starts_with("proje/sub")), "{n:?}");
        // content intact after extraction
        let dest = out.join("x");
        extract_with(&arch, &dest, &o, &mut |_| {}, &|| false).unwrap();
        assert_eq!(
            fs::read(dest.join("proje/yeni/deep/c.txt")).unwrap(),
            b"ucuncu"
        );
        assert_eq!(fs::read(dest.join("proje/z.txt")).unwrap(), b"merhaba");
        // errors
        assert!(err(run_rename(&arch, "proje/z.txt", "YENI", &o)).contains("zaten var"));
        assert!(err(run_rename(&arch, "proje/yok.txt", "q", &o)).contains("Öğe bulunamadı"));
        for bad in [
            "", ".", "..", "a/b", r"a\b", "a:b", "a*", "a?", "a\"", "a<", "a>", "a|",
        ] {
            assert!(
                err(run_rename(&arch, "proje/z.txt", bad, &o)).contains("Geçersiz ad"),
                "{bad}"
            );
        }
        // case-only change is allowed
        run_rename(&arch, "proje/z.txt", "Z.txt", &o).unwrap();
        assert!(names(&arch, &o).contains(&"proje/Z.txt".to_string()));
        assert!(!part_path(&arch).exists());

        // create_dir
        create_dir(&arch, "proje", "klasor", &o, &mut |_| {}, &|| false).unwrap();
        create_dir(&arch, "proje/klasor", "ic", &o, &mut |_| {}, &|| false).unwrap();
        let n = names(&arch, &o);
        assert!(
            n.contains(&"proje/klasor".to_string()) && n.contains(&"proje/klasor/ic".to_string()),
            "{n:?}"
        );
        let e = err(create_dir(
            &arch,
            "proje",
            "KLASOR",
            &o,
            &mut |_| {},
            &|| false,
        ));
        assert!(e.contains("zaten var"), "{e}");
        let e = err(create_dir(&arch, "proje", "a/b", &o, &mut |_| {}, &|| {
            false
        }));
        assert!(e.contains("Geçersiz ad"), "{e}");
        let dest = out.join("y");
        extract_with(&arch, &dest, &o, &mut |_| {}, &|| false).unwrap();
        assert!(dest.join("proje/klasor/ic").is_dir());
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn edit_zip() {
        check_format(Some(Format::Zip), "t.zip");
    }
    #[test]
    fn edit_7z() {
        check_format(Some(Format::SevenZ), "t.7z");
    }
    #[test]
    fn edit_tar_zst() {
        check_format(Some(Format::TarZst), "t.tar.zst");
    }
    #[test]
    fn edit_tar_gz() {
        check_format(None, "t.tar.gz");
    }

    fn check_encrypted(format: Option<Format>, name: &str) {
        let (out, arch) = build(format, name, Some("gizli"));
        let o = opts(Some("gizli"));
        run_rename(&arch, "proje/sub", "yeni", &o).unwrap();
        create_dir(&arch, "proje", "kl", &o, &mut |_| {}, &|| false).unwrap();
        assert!(crate::needs_password(&arch).unwrap());
        let dest = out.join("d");
        let e = extract_with(&arch, &dest, &opts(None), &mut |_| {}, &|| false).unwrap_err();
        assert_eq!(
            e.downcast_ref::<PasswordError>(),
            Some(&PasswordError::Required),
            "{e:?}"
        );
        extract_with(&arch, &dest, &o, &mut |_| {}, &|| false).unwrap();
        assert_eq!(fs::read(dest.join("proje/yeni/b.txt")).unwrap(), b"ikinci");
        assert!(dest.join("proje/kl").is_dir());
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn rename_keeps_zip_encryption() {
        check_encrypted(Some(Format::Zip), "e.zip");
    }
    #[test]
    fn rename_keeps_7z_encryption() {
        check_encrypted(Some(Format::SevenZ), "e.7z");
    }

    #[test]
    fn cancel_keeps_original() {
        let (out, arch) = build(Some(Format::Zip), "c.zip", None);
        let before = fs::read(&arch).unwrap();
        let e = rename(
            &arch,
            "proje/a.txt",
            "q.txt",
            &opts(None),
            &mut |_| {},
            &|| true,
        )
        .unwrap_err();
        assert!(e.downcast_ref::<Cancelled>().is_some());
        assert_eq!(fs::read(&arch).unwrap(), before);
        assert!(!part_path(&arch).exists());
        let _ = fs::remove_dir_all(&out);
    }

    use sevenz_rust2::{
        ArchiveEntry as SzEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod, SourceReader,
    };
    use std::collections::BTreeMap;

    #[derive(Clone, Copy, Debug)]
    enum Blocks {
        Solid,
        NonSolid,
        /// a.txt + sub/b.txt, then sub/deep/c.txt
        Two,
    }

    const SZ_FILES: [(&str, &str); 3] = [
        ("a.txt", "merhaba "),
        ("sub/b.txt", "ikinci "),
        ("sub/deep/c.txt", "ucuncu "),
    ];

    /// A `proje` tree in LZMA + BCJ (or AES + LZMA) blocks: coders an edit never writes itself.
    fn build_7z(blocks: Blocks, pw: Option<&str>, encrypt_header: bool) -> (PathBuf, PathBuf) {
        let out = tmp("sz");
        let root = out.join("proje");
        fs::create_dir_all(root.join("sub/deep")).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        for (n, text) in SZ_FILES {
            fs::write(root.join(n), text.repeat(300)).unwrap();
        }
        fs::write(root.join("bos.txt"), b"").unwrap();
        let arch = out.join("t.7z");
        let mut w = ArchiveWriter::create(&arch).unwrap();
        w.set_content_methods(match pw {
            Some(p) => vec![
                sevenz_rust2::encoder_options::AesEncoderOptions::new(p.into()).into(),
                EncoderConfiguration::new(EncoderMethod::LZMA),
            ],
            None => vec![
                EncoderConfiguration::new(EncoderMethod::LZMA),
                EncoderConfiguration::new(EncoderMethod::BCJ_X86_FILTER),
            ],
        });
        w.set_encrypt_header(encrypt_header);
        for n in ["", "/sub", "/sub/deep", "/empty", "/bos.txt"] {
            w.push_archive_entry::<&[u8]>(
                SzEntry::from_path(out.join(format!("proje{n}")), format!("proje{n}")),
                None,
            )
            .unwrap();
        }
        let entry = |n: &str| SzEntry::from_path(root.join(n), format!("proje/{n}"));
        let group = |r: std::ops::Range<usize>| -> (Vec<SzEntry>, Vec<SourceReader<File>>) {
            SZ_FILES[r]
                .iter()
                .map(|(n, _)| {
                    (
                        entry(n),
                        SourceReader::new(File::open(root.join(n)).unwrap()),
                    )
                })
                .unzip()
        };
        match blocks {
            Blocks::Solid => {
                let (e, r) = group(0..3);
                w.push_archive_entries(e, r).unwrap();
            }
            Blocks::Two => {
                for range in [0..2, 2..3] {
                    let (e, r) = group(range);
                    w.push_archive_entries(e, r).unwrap();
                }
            }
            Blocks::NonSolid => {
                for (n, _) in SZ_FILES {
                    w.push_archive_entry(entry(n), Some(File::open(root.join(n)).unwrap()))
                        .unwrap();
                }
            }
        }
        w.finish().unwrap();
        (out, arch)
    }

    fn sz_read(arch: &Path, pw: Option<&str>) -> sevenz_rust2::Archive {
        let pass = pw
            .map(sevenz_rust2::Password::from)
            .unwrap_or_else(sevenz_rust2::Password::empty);
        sevenz_rust2::Archive::read(&mut BufReader::new(File::open(arch).unwrap()), &pass).unwrap()
    }

    /// Each block's coders and packed bytes.
    fn blocks_of(arch: &Path, pw: Option<&str>) -> Vec<(Vec<Vec<u8>>, Vec<u8>)> {
        let ar = sz_read(arch, pw);
        let bytes = fs::read(arch).unwrap();
        let (firsts, sizes) = (
            ar.stream_map.block_first_pack_stream_index(),
            ar.pack_sizes(),
        );
        (0..ar.blocks.len())
            .map(|b| {
                let mut packed = Vec::new();
                for s in firsts[b]..firsts.get(b + 1).copied().unwrap_or(sizes.len()) {
                    let at = (32 + ar.pack_pos() + ar.stream_map.pack_stream_offsets()[s]) as usize;
                    packed.extend_from_slice(&bytes[at..at + sizes[s] as usize]);
                }
                (
                    ar.blocks[b]
                        .coders
                        .iter()
                        .map(|c| c.encoder_method_id().to_vec())
                        .collect(),
                    packed,
                )
            })
            .collect()
    }

    /// Every entry's metadata but the packed size.
    fn metas(arch: &Path, pw: Option<&str>) -> BTreeMap<String, String> {
        let t = |has: bool, v: sevenz_rust2::NtTime| has.then(|| u64::from(v));
        sz_read(arch, pw)
            .files
            .iter()
            .map(|e| {
                let crc = e.has_crc.then_some(e.crc);
                let attrs = e.has_windows_attributes.then_some(e.windows_attributes);
                let times = (
                    t(e.has_last_modified_date, e.last_modified_date),
                    t(e.has_creation_date, e.creation_date),
                    t(e.has_access_date, e.access_date),
                );
                (
                    e.name.clone(),
                    format!(
                        "data {} dir {} size {} crc {crc:?} attrs {attrs:?} times {times:?}",
                        e.has_stream, e.is_directory, e.size
                    ),
                )
            })
            .collect()
    }

    /// The files' contents through sevenz-rust2 and through rarchive; both must agree.
    fn contents(arch: &Path, pw: Option<&str>) -> BTreeMap<String, Vec<u8>> {
        let pass = pw
            .map(sevenz_rust2::Password::from)
            .unwrap_or_else(sevenz_rust2::Password::empty);
        let mut sz = BTreeMap::new();
        let mut r = sevenz_rust2::ArchiveReader::new(File::open(arch).unwrap(), pass).unwrap();
        r.for_each_entries(|e, rd| {
            if !e.is_directory {
                let mut v = Vec::new();
                rd.read_to_end(&mut v)?;
                sz.insert(e.name.clone(), v);
            }
            Ok(true)
        })
        .unwrap();
        let dest = tmp("szx");
        extract_with(arch, &dest, &opts(pw), &mut |_| {}, &|| false).unwrap();
        fn walk(d: &Path, base: &Path, m: &mut BTreeMap<String, Vec<u8>>) {
            for e in fs::read_dir(d).unwrap().flatten() {
                if e.path().is_dir() {
                    walk(&e.path(), base, m);
                } else {
                    m.insert(
                        e.path()
                            .strip_prefix(base)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/"),
                        fs::read(e.path()).unwrap(),
                    );
                }
            }
        }
        let mut app = BTreeMap::new();
        walk(&dest, &dest, &mut app);
        assert!(dest.join("proje/empty").is_dir(), "empty folder extracted");
        let _ = fs::remove_dir_all(&dest);
        assert_eq!(sz, app, "sevenz-rust2 and the app's reader agree");
        sz
    }

    fn renamed_keys<V: Clone>(
        m: &BTreeMap<String, V>,
        from: &str,
        to: &str,
    ) -> BTreeMap<String, V> {
        m.iter()
            .map(|(k, v)| {
                match k
                    .strip_prefix(from)
                    .filter(|r| r.is_empty() || r.starts_with('/'))
                {
                    Some(rest) => (format!("{to}{rest}"), v.clone()),
                    None => (k.clone(), v.clone()),
                }
            })
            .collect()
    }

    #[test]
    fn sz_rename_copies_every_block_as_it_is() {
        for blocks in [Blocks::Solid, Blocks::NonSolid, Blocks::Two] {
            let (out, arch) = build_7z(blocks, None, false);
            let (before, meta, data) = (
                blocks_of(&arch, None),
                metas(&arch, None),
                contents(&arch, None),
            );
            let st = run_rename(&arch, "proje/sub", "yeni", &opts(None)).unwrap();
            assert_eq!(st.renamed, 4, "{blocks:?}");
            assert_eq!(
                blocks_of(&arch, None),
                before,
                "{blocks:?}: blocks copied byte for byte, coders kept"
            );
            assert_eq!(
                metas(&arch, None),
                renamed_keys(&meta, "proje/sub", "proje/yeni"),
                "{blocks:?}"
            );
            assert_eq!(
                contents(&arch, None),
                renamed_keys(&data, "proje/sub", "proje/yeni"),
                "{blocks:?}"
            );
            assert_eq!(data["proje/bos.txt"], b"");
            let _ = fs::remove_dir_all(&out);
        }
    }

    #[test]
    fn sz_delete_encodes_again_only_the_blocks_it_cuts() {
        let lzma2 = vec![EncoderMethod::ID_LZMA2.to_vec()];
        let del = |arch: &Path, p: &[&str]| {
            delete(
                arch,
                &p.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &opts(None),
                &mut |_| {},
                &|| false,
            )
            .unwrap()
        };
        for (blocks, gone, kept_blocks) in [
            // one block per file: the file's block goes, the others are copied
            (Blocks::NonSolid, vec!["proje/sub/b.txt"], vec![0, 2]),
            // a.txt + b.txt lose b.txt and are encoded again; c.txt's block is copied
            (Blocks::Two, vec!["proje/sub/b.txt"], vec![1]),
            // a whole block's entries: the block goes, nothing is encoded again
            (Blocks::Two, vec!["proje/a.txt", "proje/sub/b.txt"], vec![1]),
            (Blocks::Solid, vec!["proje/sub/deep/c.txt"], vec![]),
        ] {
            let (out, arch) = build_7z(blocks, None, false);
            let (before, mut meta, mut data) = (
                blocks_of(&arch, None),
                metas(&arch, None),
                contents(&arch, None),
            );
            let st = del(&arch, &gone);
            assert_eq!(st.removed, gone.len() as u64);
            for g in &gone {
                meta.remove(*g);
                data.remove(*g);
            }
            let after = blocks_of(&arch, None);
            let copied: Vec<_> = after.iter().filter(|b| b.0 != lzma2).cloned().collect();
            assert_eq!(
                copied,
                kept_blocks
                    .iter()
                    .map(|&i| before[i].clone())
                    .collect::<Vec<_>>(),
                "{blocks:?} {gone:?}"
            );
            let encoded = after.len() - copied.len();
            assert_eq!(
                encoded,
                matches!((blocks, gone.len()), (Blocks::Two, 1) | (Blocks::Solid, _)) as usize,
                "{blocks:?} {gone:?}"
            );
            assert_eq!(metas(&arch, None), meta, "{blocks:?} {gone:?}");
            assert_eq!(contents(&arch, None), data, "{blocks:?} {gone:?}");
            let _ = fs::remove_dir_all(&out);
        }
        // the app's own solid archive stays one solid block
        let (out, arch) = build(Some(Format::SevenZ), "s.7z", None);
        del(&arch, &["proje/a.txt"]);
        let ar = sz_read(&arch, None);
        assert!(
            ar.blocks.len() == 1 && ar.is_solid,
            "{} blocks",
            ar.blocks.len()
        );
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn sz_add_appends_blocks_after_the_copied_ones() {
        for blocks in [Blocks::Solid, Blocks::NonSolid] {
            let (out, arch) = build_7z(blocks, None, false);
            let (before, meta, mut data) = (
                blocks_of(&arch, None),
                metas(&arch, None),
                contents(&arch, None),
            );
            let src = out.join("src");
            fs::create_dir_all(src.join("klasor")).unwrap();
            fs::write(src.join("yeni.txt"), b"yeni dosya").unwrap();
            fs::write(src.join("klasor/bos"), b"").unwrap();
            let st = add(
                &arch,
                &[src.join("yeni.txt"), src.join("klasor")],
                "proje/sub",
                &opts(None),
                &mut |_| {},
                &|| false,
            )
            .unwrap();
            assert_eq!((st.added_files, st.added_dirs), (2, 1));
            let after = blocks_of(&arch, None);
            assert_eq!(
                after[..before.len()],
                before[..],
                "{blocks:?}: old blocks copied first"
            );
            let meta_after = metas(&arch, None);
            assert!(
                meta.iter().all(|(k, v)| meta_after.get(k) == Some(v)),
                "{blocks:?}"
            );
            data.insert("proje/sub/yeni.txt".into(), b"yeni dosya".to_vec());
            data.insert("proje/sub/klasor/bos".into(), Vec::new());
            assert_eq!(contents(&arch, None), data, "{blocks:?}");
            let _ = fs::remove_dir_all(&out);
        }
    }

    #[test]
    fn sz_edits_keep_the_password() {
        let aes = EncoderMethod::ID_AES256_SHA256.to_vec();
        // hidden names (the app's own), then names in the clear (7-Zip's default)
        for (blocks, header) in [(Blocks::Solid, true), (Blocks::Two, false)] {
            let (out, arch) = build_7z(blocks, Some("gizli"), header);
            let o = opts(Some("gizli"));
            let bytes = fs::read(&arch).unwrap();
            let e = run_rename(&arch, "proje/a.txt", "z.txt", &opts(Some("yanlis"))).unwrap_err();
            assert_eq!(
                e.downcast_ref::<PasswordError>(),
                Some(&PasswordError::Wrong),
                "{blocks:?}: {e:#}"
            );
            assert_eq!(fs::read(&arch).unwrap(), bytes);
            assert!(!part_path(&arch).exists());

            let (before, mut data) = (
                blocks_of(&arch, Some("gizli")),
                contents(&arch, Some("gizli")),
            );
            run_rename(&arch, "proje/a.txt", "z.txt", &o).unwrap();
            assert_eq!(blocks_of(&arch, Some("gizli")), before, "{blocks:?}");
            let e = list_with(&arch, &opts(None)).unwrap_err();
            assert_eq!(
                e.downcast_ref::<PasswordError>(),
                Some(&PasswordError::Required),
                "{blocks:?}: {e:#}"
            );
            data = renamed_keys(&data, "proje/a.txt", "proje/z.txt");
            assert_eq!(contents(&arch, Some("gizli")), data, "{blocks:?}");

            // a cut block is encoded again, encrypted
            delete(
                &arch,
                &["proje/sub/b.txt".to_string()],
                &o,
                &mut |_| {},
                &|| false,
            )
            .unwrap();
            data.remove("proje/sub/b.txt");
            assert!(
                blocks_of(&arch, Some("gizli"))
                    .iter()
                    .all(|b| b.0.contains(&aes)),
                "{blocks:?}"
            );
            assert_eq!(contents(&arch, Some("gizli")), data, "{blocks:?}");
            assert!(crate::needs_password(&arch).unwrap());
            let _ = fs::remove_dir_all(&out);
        }
    }

    #[test]
    fn sz_cancel_keeps_original() {
        let (out, arch) = build_7z(Blocks::Two, None, false);
        let before = fs::read(&arch).unwrap();
        let e = rename(
            &arch,
            "proje/a.txt",
            "q.txt",
            &opts(None),
            &mut |_| {},
            &|| true,
        )
        .unwrap_err();
        assert!(e.downcast_ref::<Cancelled>().is_some());
        let e = delete(
            &arch,
            &["proje/a.txt".to_string()],
            &opts(None),
            &mut |_| {},
            &|| true,
        )
        .unwrap_err();
        assert!(e.downcast_ref::<Cancelled>().is_some());
        assert_eq!(fs::read(&arch).unwrap(), before);
        assert!(!part_path(&arch).exists());
        let _ = fs::remove_dir_all(&out);
    }
}
