//! Archive into archive (the converter's step 1e): the members go from the source's reader straight into the new archive's writer.
//! ISO, a single `.gz` or `.xz` file and archives only the `zip` or `sevenz-rust2` crate reads still go through a folder.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};

use super::{
    CHUNK, Cancelled, CompressCtx, CompressOptions, Format, Kind, Options, Part, PasswordError,
    Progress, SOLID_BLOCK, compress_with, create_part, extract, is_tar, kind_of, open_stream, own,
    own_archive, sanitize, source_len, split_name, sz_content_methods_mt, tar_mtime, unique_path,
    zipwrite, zstd_encoder,
};

/// One member as the new archive gets it: its name made safe as an extraction makes it, `/` between the parts.
pub(crate) struct Member {
    pub(crate) name: String,
    pub(crate) is_dir: bool,
    pub(crate) size: u64,
    pub(crate) mtime: Option<SystemTime>,
}

enum Msg {
    Member(Member),
    Data(Vec<u8>),
    End,
}

/// Chunks on their way from the source to the writer at most (of [`CHUNK`] bytes each).
const AHEAD: usize = 64;

pub(crate) fn convert(
    archive: &Path,
    format: Format,
    level: u32,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf> {
    let Some(src) = Source::open(archive)? else {
        return through_folder(archive, format, level, progress, cancelled);
    };
    let level = level.min(9);
    let dir = archive.parent().unwrap_or(Path::new("."));
    let name = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, _) = split_name(&name);
    let stem = if stem.is_empty() { "Arşiv" } else { stem };
    let dest = unique_path(&dir.join(format!("{stem}.{}", format.extension())), true);
    let part_path = {
        let mut s = dest.clone().into_os_string();
        s.push(".part");
        PathBuf::from(s)
    };
    // listed first, so names are checked before anything is written; a 7z needs the list too (a tar is read twice for it)
    let (list, total, base) = match &src {
        Source::Own(a) => {
            let list = a
                .entries()
                .iter()
                .map(own_member)
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            let total = list.iter().map(|m| m.size).sum();
            (list, total, 0)
        }
        Source::Tar(kind) if format == Format::SevenZ => {
            let len = source_len(archive)?;
            (
                tar_list(*kind, archive, len * 2, progress, cancelled)?,
                len * 2,
                len,
            )
        }
        Source::Tar(_) => (Vec::new(), source_len(archive)?, 0),
    };
    let file = create_part(&part_path).with_context(|| {
        crate::tr::tr("Oluşturulamadı: {path}").replace("{path}", &part_path.display().to_string())
    })?;
    let mut part = Part::One(file, part_path.clone());
    let packed = AtomicU64::new(0);
    let (tx, rx) = sync_channel::<Msg>(AHEAD);
    let mut s = Stream {
        rx: Some(rx),
        chunk: Vec::new(),
        at: 0,
        left: 0,
        ended: true,
        name: String::new(),
        progress,
        cancelled,
        base,
        done: 0,
        total,
        packed: matches!(src, Source::Tar(_)).then_some(&packed),
        last_emit: 0,
        was_cancelled: false,
        error: None,
    };
    let mut quiet = |_: Progress| {};
    let mut ctx = CompressCtx {
        progress: &mut quiet,
        cancelled,
        done: 0,
        total: 0,
        last_emit: 0,
        was_cancelled: false,
        current: String::new(),
    };
    let (src, packed) = (&src, &packed);
    let res = std::thread::scope(|sc| {
        let source = sc.spawn(move || src.send(archive, tx, packed));
        let written = match format {
            Format::Zip => zipwrite::write_stream(&mut s, &mut part, level, &mut ctx),
            Format::SevenZ => write_7z(&list, &mut s, &mut part, level),
            Format::TarZst | Format::Tar | Format::TarGz => {
                write_tar(format, &mut s, &mut part, level)
            }
        };
        // a writer that stopped early lets the source stop too
        s.rx = None;
        let sent = source.join().unwrap_or_else(|_| {
            Err(anyhow!(
                crate::tr::tr("Arşiv girdisi okunamadı: {name}").replace("{name}", &s.name)
            ))
        });
        match (written, sent) {
            (Ok(()), Ok(())) => Ok(()),
            // the source's own failure first: the writer's is what it caused
            (_, Err(e)) => Err(e),
            (Err(e), Ok(())) => Err(s.error.take().unwrap_or(e)),
        }
    });
    drop(part);
    let res = res.and_then(|()| {
        fs::rename(&part_path, &dest).with_context(|| {
            crate::tr::tr("Arşiv kaydedilemedi: {path}")
                .replace("{path}", &dest.display().to_string())
        })
    });
    match res {
        Ok(()) => {
            s.done = s.total.saturating_sub(s.base);
            s.packed = None;
            s.emit(true);
            Ok(dest)
        }
        Err(e) => {
            let _ = fs::remove_file(&part_path);
            if s.was_cancelled || ctx.was_cancelled || cancelled() {
                Err(Cancelled.into())
            } else {
                Err(e)
            }
        }
    }
}

/// For what does not stream: unpacked into a hidden folder next to the archive, packed again, the folder removed however it ends.
fn through_folder(
    archive: &Path,
    format: Format,
    level: u32,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf> {
    struct Gone(PathBuf);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let dir = archive.parent().unwrap_or(Path::new("."));
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let work = Gone(dir.join(format!(".rf-convert-{}-{stamp}", std::process::id())));
    let mut half = |p: Progress, second: bool| {
        let total = p.total_bytes.max(1);
        progress(Progress {
            done_bytes: if second {
                total + p.done_bytes
            } else {
                p.done_bytes
            },
            total_bytes: total * 2,
            current: p.current,
        });
    };
    extract(archive, &work.0, &mut |p| half(p, false), cancelled)?;
    let sources: Vec<PathBuf> = fs::read_dir(&work.0)?.flatten().map(|e| e.path()).collect();
    let name = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, _) = split_name(&name);
    let stem = if stem.is_empty() { "Arşiv" } else { stem };
    let dest = unique_path(&dir.join(format!("{stem}.{}", format.extension())), true);
    compress_with(
        &sources,
        &dest,
        format,
        level,
        &CompressOptions::default(),
        &mut |p| half(p, true),
        cancelled,
    )?;
    Ok(dest)
}

/// What the members are read from.
enum Source {
    /// ZIP, 7z or RAR through our own reader: decoded in order, every checksum verified.
    Own(rarchive::Archive),
    Tar(Kind),
}

impl Source {
    /// `None` when only the folder way reads the archive.
    fn open(archive: &Path) -> Result<Option<Source>> {
        let kind = kind_of(archive).with_context(|| {
            crate::tr::tr("Desteklenmeyen arşiv türü: {path}")
                .replace("{path}", &archive.display().to_string())
        })?;
        match kind {
            Kind::Zip | Kind::SevenZ | Kind::Rar => {
                let Some(a) = own_archive(archive, &Options::default())? else {
                    return Ok(None);
                };
                // no password is ever given here: such an archive fails as its extraction does, before anything is written
                if a.needs_password() {
                    return Err(PasswordError::Required.into());
                }
                Ok(Some(Source::Own(a)))
            }
            k if is_tar(k) => Ok(Some(Source::Tar(k))),
            _ => Ok(None),
        }
    }

    /// Sends the members and their data in order, until the end or until the writer is gone.
    fn send(&self, archive: &Path, tx: SyncSender<Msg>, packed: &AtomicU64) -> Result<()> {
        match self {
            Source::Own(a) => {
                let mut sink = ChanSink {
                    tx,
                    buf: Vec::new(),
                    open: false,
                    gone: false,
                    error: None,
                };
                let r = a.extract(&mut sink);
                if sink.gone {
                    return Ok(());
                }
                if let Some(e) = sink.error {
                    return Err(e);
                }
                r.map_err(own::map_err)
            }
            Source::Tar(kind) => {
                let gone = Cell::new(false);
                let put = |m: Msg| {
                    tx.send(m).map_err(|_| {
                        gone.set(true);
                        anyhow!("gone")
                    })
                };
                let r = tar_walk(*kind, archive, &mut |m, data, read| {
                    let is_dir = m.is_dir;
                    put(Msg::Member(m))?;
                    while !is_dir {
                        let mut chunk = Vec::with_capacity(CHUNK);
                        let n = (&mut *data)
                            .take(CHUNK as u64)
                            .read_to_end(&mut chunk)
                            .context(crate::tr::tr("Tar girdisi okunamadı"))?;
                        packed.store(read.get(), Ordering::Relaxed);
                        if n == 0 {
                            break;
                        }
                        put(Msg::Data(chunk))?;
                    }
                    put(Msg::End)
                });
                if gone.get() { Ok(()) } else { r }
            }
        }
    }
}

/// A rarchive member as the new archive gets it; `None` for the archive's root and for links, which extraction skips too.
fn own_member(e: &rarchive::Entry) -> Result<Option<Member>> {
    let Some(rel) = sanitize(&own::display_name(e))? else {
        return Ok(None);
    };
    if e.is_link {
        return Ok(None);
    }
    Ok(Some(Member {
        name: path_name(&rel),
        is_dir: e.is_dir,
        size: if e.is_dir { 0 } else { e.size },
        mtime: own::mtime(e),
    }))
}

/// The name the new archive stores for a path `sanitize` made.
fn path_name(rel: &Path) -> String {
    rel.iter()
        .map(|c| c.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Hands what rarchive decodes to the channel, in chunks of [`CHUNK`].
struct ChanSink {
    tx: SyncSender<Msg>,
    buf: Vec<u8>,
    /// A member was sent and its end is still to come.
    open: bool,
    gone: bool,
    error: Option<anyhow::Error>,
}

impl ChanSink {
    fn put(&mut self, m: Msg) -> io::Result<()> {
        self.tx.send(m).map_err(|_| {
            self.gone = true;
            io::Error::other("gone")
        })
    }
}

impl rarchive::Sink for ChanSink {
    fn begin(&mut self, e: &rarchive::Entry) -> io::Result<bool> {
        let m = match own_member(e) {
            Ok(Some(m)) => m,
            Ok(None) => return Ok(false),
            Err(x) => {
                self.error = Some(x);
                return Err(io::Error::other("stopped"));
            }
        };
        self.put(Msg::Member(m))?;
        self.open = true;
        Ok(true)
    }

    fn data(&mut self, b: &[u8]) -> io::Result<()> {
        self.buf.extend_from_slice(b);
        if self.buf.len() >= CHUNK {
            let full = std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK));
            self.put(Msg::Data(full))?;
        }
        Ok(())
    }

    fn end(&mut self, _: &rarchive::Entry) -> io::Result<()> {
        if !std::mem::take(&mut self.open) {
            return Ok(());
        }
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            self.put(Msg::Data(rest))?;
        }
        self.put(Msg::End)
    }
}

/// A tar's folders and files as its extraction takes them (links left out, their names checked), with the compressed bytes read.
fn tar_walk(
    kind: Kind,
    archive: &Path,
    each: &mut dyn FnMut(Member, &mut dyn Read, &Cell<u64>) -> Result<()>,
) -> Result<()> {
    let read = std::rc::Rc::new(Cell::new(0u64));
    let mut ar = tar::Archive::new(open_stream(kind, archive, read.clone())?);
    for e in ar.entries().context(crate::tr::tr("Tar okunamadı"))? {
        let mut e = e.context(crate::tr::tr("Tar girdisi okunamadı"))?;
        let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
        let t = e.header().entry_type();
        if t.is_dir() || t.is_file() || t.is_contiguous() {
            let Some(rel) = sanitize(&name)? else {
                continue;
            };
            let mtime = e.header().mtime().ok().and_then(tar_mtime);
            let m = Member {
                name: path_name(&rel),
                is_dir: t.is_dir(),
                size: if t.is_dir() { 0 } else { e.size() },
                mtime,
            };
            each(m, &mut e, &read)?;
        } else if t.is_symlink() || t.is_hard_link() {
            sanitize(&name)?;
        }
    }
    Ok(())
}

/// A tar's members, for a 7z: the first half of the progress, `total` being both halves.
fn tar_list(
    kind: Kind,
    archive: &Path,
    total: u64,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<Member>> {
    let mut list = Vec::new();
    let mut buf = vec![0u8; CHUNK];
    let mut last = 0u64;
    tar_walk(kind, archive, &mut |m, data, read| {
        // read through the data here (not skipped by the tar reader), so that a cancel is seen inside a big member too
        loop {
            if cancelled() {
                return Err(Cancelled.into());
            }
            if read.get().saturating_sub(last) >= 128 * 1024 {
                last = read.get();
                progress(Progress {
                    done_bytes: last,
                    total_bytes: total,
                    current: m.name.clone(),
                });
            }
            if data
                .read(&mut buf)
                .context(crate::tr::tr("Tar girdisi okunamadı"))?
                == 0
            {
                break;
            }
        }
        list.push(m);
        Ok(())
    })?;
    Ok(list)
}

/// The writer's end of the channel: the members in order, each one's data through `Read`, exactly as long as the member said.
pub(crate) struct Stream<'a> {
    rx: Option<Receiver<Msg>>,
    chunk: Vec<u8>,
    at: usize,
    /// Data of the current member still to come, and whether its end was seen.
    left: u64,
    ended: bool,
    name: String,
    progress: &'a mut dyn FnMut(Progress),
    cancelled: &'a dyn Fn() -> bool,
    /// Progress: `base` plus the bytes read here, or plus the compressed bytes the source has read (`packed`, a tar).
    base: u64,
    done: u64,
    total: u64,
    packed: Option<&'a AtomicU64>,
    last_emit: u64,
    was_cancelled: bool,
    /// What went wrong on this side (a member of another length than it said).
    error: Option<anyhow::Error>,
}

impl Stream<'_> {
    /// The next member, past whatever of the current one was not read.
    pub(crate) fn next_member(&mut self) -> Result<Option<Member>> {
        let mut skip = vec![0u8; if self.left > 0 { CHUNK } else { 0 }];
        while self.left > 0 || !self.ended {
            if self.read(&mut skip)? == 0 && self.left > 0 {
                return Err(self.fail().into());
            }
        }
        match self.recv()? {
            None => Ok(None),
            Some(Msg::Member(m)) => {
                self.name.clone_from(&m.name);
                (self.left, self.ended) = (m.size, false);
                self.emit(false);
                Ok(Some(m))
            }
            Some(_) => Err(self.fail().into()),
        }
    }

    fn recv(&mut self) -> io::Result<Option<Msg>> {
        loop {
            let Some(rx) = &self.rx else { return Ok(None) };
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(m) => return Ok(Some(m)),
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
                Err(RecvTimeoutError::Timeout) => {
                    if (self.cancelled)() {
                        self.was_cancelled = true;
                        return Err(io::Error::other("iptal"));
                    }
                    self.emit(false);
                }
            }
        }
    }

    /// The current member's data does not add up: the source's error, if it has one, is what the user sees.
    fn fail(&mut self) -> io::Error {
        let e =
            anyhow!(crate::tr::tr("Arşiv girdisi okunamadı: {name}").replace("{name}", &self.name));
        let text = e.to_string();
        self.error.get_or_insert(e);
        io::Error::other(text)
    }

    fn emit(&mut self, force: bool) {
        let done = self.base + self.packed.map_or(self.done, |p| p.load(Ordering::Relaxed));
        if force || done.saturating_sub(self.last_emit) >= 128 * 1024 {
            self.last_emit = done;
            (self.progress)(Progress {
                done_bytes: done.min(self.total),
                total_bytes: self.total,
                current: self.name.clone(),
            });
        }
    }
}

impl Read for Stream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if (self.cancelled)() {
            self.was_cancelled = true;
            return Err(io::Error::other("iptal"));
        }
        if self.left == 0 {
            if !self.ended {
                match self.recv()? {
                    Some(Msg::End) => self.ended = true,
                    _ => return Err(self.fail()),
                }
            }
            return Ok(0);
        }
        while self.at >= self.chunk.len() {
            match self.recv()? {
                Some(Msg::Data(d)) if d.len() as u64 <= self.left => (self.chunk, self.at) = (d, 0),
                _ => return Err(self.fail()),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.at);
        buf[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        self.left -= n as u64;
        self.done += n as u64;
        self.emit(false);
        Ok(n)
    }
}

/// tar, tar.gz or tar.zst, with the headers `compress` writes for files and folders on disk.
fn write_tar(format: Format, s: &mut Stream, part: &mut Part, level: u32) -> Result<()> {
    let out = BufWriter::with_capacity(CHUNK, part);
    match format {
        Format::TarZst => tar_members(zstd_encoder(out, level)?, s)?
            .finish()?
            .flush()?,
        Format::TarGz => tar_members(crate::pardeflate::ParGz::new(out, level)?, s)?
            .finish()?
            .flush()?,
        _ => tar_members(out, s)?.flush()?,
    }
    Ok(())
}

fn tar_members<W: Write>(w: W, s: &mut Stream) -> Result<W> {
    let mut tb = tar::Builder::new(w);
    while let Some(m) = s.next_member()? {
        let mut h = tar::Header::new_gnu();
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(
            m.mtime
                .unwrap_or_else(SystemTime::now)
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        );
        if m.is_dir {
            h.set_mode(0o755);
            h.set_entry_type(tar::EntryType::Directory);
            h.set_size(0);
            tb.append_data(&mut h, format!("{}/", m.name), io::empty())?;
        } else {
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(m.size);
            tb.append_data(&mut h, &m.name, &mut *s)?;
        }
    }
    Ok(tb.into_inner()?)
}

/// 7z as `compress` writes it: folders and empty files first, the rest solid in blocks, LZMA2 on several threads.
fn write_7z(list: &[Member], s: &mut Stream, part: &mut Part, level: u32) -> Result<()> {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, NtTime, SourceReader};
    let entry = |m: &Member| {
        let mut e = if m.is_dir {
            ArchiveEntry::new_directory(&m.name)
        } else {
            ArchiveEntry::new_file(&m.name)
        };
        if let Ok(t) = NtTime::try_from(m.mtime.unwrap_or_else(SystemTime::now)) {
            e.last_modified_date = t;
            e.has_last_modified_date = true;
        }
        e
    };
    let mut sw = ArchiveWriter::new(part)
        .map_err(|e| anyhow::Error::new(e).context(crate::tr::tr("7z oluşturulamadı")))?;
    sw.set_content_methods(sz_content_methods_mt(level, None, true, None));
    for m in list.iter().filter(|m| m.is_dir || m.size == 0) {
        sw.push_archive_entry::<&[u8]>(entry(m), None)
            .map_err(|e| anyhow::Error::new(e).context("7z'ye eklenemedi"))?;
    }
    let files: Vec<&Member> = list.iter().filter(|m| !m.is_dir && m.size > 0).collect();
    let cell = RefCell::new(&mut *s);
    let mut start = 0;
    while start < files.len() {
        let mut end = start;
        let mut bytes = 0u64;
        while end < files.len() && (end == start || bytes + files[end].size <= SOLID_BLOCK) {
            bytes += files[end].size;
            end += 1;
        }
        let block = &files[start..end];
        let entries: Vec<ArchiveEntry> = block.iter().map(|m| entry(m)).collect();
        let readers: Vec<SourceReader<Next>> = block
            .iter()
            .map(|m| {
                SourceReader::new(Next {
                    s: &cell,
                    m,
                    started: false,
                })
            })
            .collect();
        sw.push_archive_entries(entries, readers)
            .map_err(|e| anyhow::Error::new(e).context("7z'ye eklenemedi"))?;
        start = end;
    }
    // the folders and empty files after the last member with data are in already
    let mut s = cell.borrow_mut();
    while let Some(m) = s.next_member()? {
        if !m.is_dir && m.size > 0 {
            return Err(s.fail().into());
        }
    }
    sw.finish()?.flush()?;
    Ok(())
}

/// One member of a 7z solid block: the stream's next member with data, which has to be `m`.
struct Next<'a, 'b> {
    s: &'a RefCell<&'a mut Stream<'b>>,
    m: &'a Member,
    started: bool,
}

impl Read for Next<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut s = self.s.borrow_mut();
        while !self.started {
            match s.next_member() {
                Ok(Some(m)) if !m.is_dir && m.size > 0 => {
                    if m.name != self.m.name || m.size != self.m.size {
                        return Err(s.fail());
                    }
                    self.started = true;
                }
                Ok(Some(_)) => {}
                Ok(None) => return Err(s.fail()),
                Err(e) => return Err(io::Error::other(e.to_string())),
            }
        }
        s.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Cancelled, CompressOptions, PasswordError, compress, compress_with, extract, list, rar,
    };
    use std::collections::BTreeMap;
    use std::fs::File;
    use std::sync::atomic::AtomicU32;
    use std::time::UNIX_EPOCH;

    static N: AtomicU32 = AtomicU32::new(0);

    /// A fresh folder, under the parent the crate's other tests use (they sweep what a run leaves there).
    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join("rf-archive-tests").join(format!(
            "convert-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// `base/proje`: nested, empty and Turkish-named folders, an empty file, one bigger than a chunk; times in even seconds (ZIP).
    fn tree(base: &Path) -> PathBuf {
        let root = base.join("proje");
        fs::create_dir_all(root.join("alt/derin")).unwrap();
        fs::create_dir_all(root.join("boş klasör")).unwrap();
        let big: Vec<u8> = (0..700_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let files: [(&str, &[u8]); 5] = [
            ("a.txt", b"merhaba dunya"),
            ("büyük.bin", &big),
            ("alt/b.txt", b"ikinci"),
            ("alt/boş.dat", b""),
            ("alt/derin/çğü.txt", "çğüşiö içerik".as_bytes()),
        ];
        for (i, (name, data)) in files.iter().enumerate() {
            let p = root.join(name);
            fs::write(&p, data).unwrap();
            let t = UNIX_EPOCH + Duration::from_secs(1_600_000_000 + 86_402 * i as u64);
            File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
        root
    }

    /// Everything under `root`: relative name -> (folder?, bytes, modified).
    fn snapshot(root: &Path) -> BTreeMap<String, (bool, Vec<u8>, SystemTime)> {
        fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, (bool, Vec<u8>, SystemTime)>) {
            for e in fs::read_dir(dir).unwrap().flatten() {
                let name = format!("{prefix}{}", e.file_name().to_string_lossy());
                let m = e.metadata().unwrap();
                if m.is_dir() {
                    out.insert(name.clone(), (true, Vec::new(), m.modified().unwrap()));
                    walk(&e.path(), &format!("{name}/"), out);
                } else {
                    out.insert(
                        name,
                        (false, fs::read(e.path()).unwrap(), m.modified().unwrap()),
                    );
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, "", &mut out);
        out
    }

    /// The folder holds only `keep`: no `.part`, no work folder, no half-written archive.
    fn only(dir: &Path, keep: &[&Path]) {
        let left: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| !keep.contains(&p.as_path()))
            .collect();
        assert!(left.is_empty(), "left behind: {left:?}");
    }

    /// Converts `src` and extracts both: the same files with the same bytes and times, the same folders (empty ones too).
    fn round_trip(src: &Path, format: Format) {
        let mut last = Progress::default();
        let made = convert(src, format, 5, &mut |p| last = p, &|| false).unwrap();
        let ext = format!(".{}", format.extension());
        assert!(made.to_string_lossy().ends_with(&ext), "{}", made.display());
        assert!(
            last.done_bytes == last.total_bytes && last.total_bytes > 0,
            "{last:?}"
        );
        let (want, got) = (tmp("want"), tmp("got"));
        extract(src, &want, &mut |_| {}, &|| false).unwrap();
        extract(&made, &got, &mut |_| {}, &|| false).unwrap();
        let (want_all, got_all) = (snapshot(&want), snapshot(&got));
        assert_eq!(
            want_all.keys().collect::<Vec<_>>(),
            got_all.keys().collect::<Vec<_>>(),
            "{} -> {ext}",
            src.display()
        );
        assert!(
            want_all.keys().any(|k| k.ends_with("boş klasör")),
            "{want_all:?}"
        );
        for (name, (dir, bytes, t)) in &want_all {
            let (got_dir, got_bytes, got_t) = &got_all[name];
            assert_eq!(dir, got_dir, "{name}");
            assert!(
                bytes == got_bytes,
                "{name}: the bytes differ ({} -> {ext})",
                src.display()
            );
            if !dir {
                let diff = t.duration_since(*got_t).unwrap_or_else(|e| e.duration());
                assert!(
                    diff <= Duration::from_secs(2),
                    "{name}: {diff:?} ({} -> {ext})",
                    src.display()
                );
            }
        }
        let _ = fs::remove_file(&made);
        let _ = fs::remove_dir_all(&want);
        let _ = fs::remove_dir_all(&got);
        only(
            src.parent().unwrap(),
            &[src, &src.parent().unwrap().join("proje")],
        );
    }

    fn source(base: &Path, format: Format, name: &str) -> PathBuf {
        let root = tree(base);
        let arch = base.join(name);
        compress(&[root], &arch, format, 5, &mut |_| {}, &|| false).unwrap();
        arch
    }

    #[test]
    fn a_zip_converts_into_every_format() {
        let base = tmp("zip");
        let zip = source(&base, Format::Zip, "kaynak.zip");
        for format in [
            Format::TarZst,
            Format::SevenZ,
            Format::Zip,
            Format::Tar,
            Format::TarGz,
        ] {
            round_trip(&zip, format);
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_7z_converts_into_zip_and_tar_zst() {
        let base = tmp("7z");
        let sz = source(&base, Format::SevenZ, "kaynak.7z");
        round_trip(&sz, Format::Zip);
        round_trip(&sz, Format::TarZst);
        let _ = fs::remove_dir_all(&base);
    }

    /// A tar is read through twice for a 7z (its members first): both ways give the same archive.
    #[test]
    fn a_tar_gz_converts_into_zip_and_7z() {
        let base = tmp("targz");
        let tgz = source(&base, Format::TarGz, "kaynak.tar.gz");
        round_trip(&tgz, Format::Zip);
        round_trip(&tgz, Format::SevenZ);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_rar_converts_into_tar_zst() {
        use rar::fixture::{Item, volume};
        let base = tmp("rar");
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
        let items = [
            Item::Dir("d"),
            Item::File("d/a.txt", b"bir"),
            Item::File("b.bin", &big),
            Item::Dir("bos"),
        ];
        let rar = base.join("kaynak.rar");
        fs::write(&rar, volume(&items, 0, false)).unwrap();
        let made = convert(&rar, Format::TarZst, 5, &mut |_| {}, &|| false).unwrap();
        let got = tmp("rar-got");
        extract(&made, &got, &mut |_| {}, &|| false).unwrap();
        assert_eq!(fs::read(got.join("d/a.txt")).unwrap(), b"bir");
        assert_eq!(fs::read(got.join("b.bin")).unwrap(), big);
        assert!(got.join("bos").is_dir());
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&got);
    }

    /// No password is asked here: a protected archive fails before anything is written, as its extraction does.
    #[test]
    fn a_password_source_fails_and_leaves_nothing() {
        let base = tmp("pw");
        let root = tree(&base);
        for (format, name, into) in [
            (Format::Zip, "gizli.zip", Format::TarZst),
            (Format::SevenZ, "gizli.7z", Format::Zip),
        ] {
            let arch = base.join(name);
            let opts = CompressOptions {
                password: Some("gizli-şifre".into()),
                ..Default::default()
            };
            compress_with(
                &[root.clone()],
                &arch,
                format,
                5,
                &opts,
                &mut |_| {},
                &|| false,
            )
            .unwrap();
            let e = convert(&arch, into, 5, &mut |_| {}, &|| false).unwrap_err();
            assert_eq!(
                e.downcast_ref::<PasswordError>(),
                Some(&PasswordError::Required),
                "{name}: {e:#}"
            );
            only(&base, &[&root, &arch, &base.join("gizli.zip")]);
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// A cancel while the new archive is being written stops the source and the writer and leaves no part of it.
    #[test]
    fn a_cancel_while_writing_leaves_nothing() {
        let base = tmp("cancel");
        let zip = source(&base, Format::Zip, "kaynak.zip");
        let tgz = base.join("kaynak.tar.gz");
        compress(
            &[base.join("proje")],
            &tgz,
            Format::TarGz,
            5,
            &mut |_| {},
            &|| false,
        )
        .unwrap();
        // from the first check after the new archive's `.part` appears (counting checks or progress depends on timing)
        let writing = || {
            fs::read_dir(&base)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".part"))
        };
        for (src, format) in [
            (&zip, Format::Zip),
            (&zip, Format::SevenZ),
            (&zip, Format::TarZst),
            (&tgz, Format::Zip),
            (&tgz, Format::SevenZ),
        ] {
            let e = convert(src, format, 5, &mut |_| {}, &writing).unwrap_err();
            assert!(
                e.downcast_ref::<Cancelled>().is_some(),
                "{} -> {format:?}: {e:#}",
                src.display()
            );
            only(&base, &[&zip, &tgz, &base.join("proje")]);
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// The names are checked as an extraction checks them: an archive with a name that climbs out writes nothing.
    #[test]
    fn a_name_that_climbs_out_stops_it_before_anything_is_written() {
        let base = tmp("slip");
        let arch = base.join("kotu.zip");
        {
            let mut zw = zip::ZipWriter::new(File::create(&arch).unwrap());
            let o = zip::write::SimpleFileOptions::default();
            zw.start_file("iyi.txt", o).unwrap();
            zw.write_all(b"ok").unwrap();
            zw.start_file("../evil.txt", o).unwrap();
            zw.write_all(b"pwn").unwrap();
            zw.finish().unwrap();
        }
        let e = convert(&arch, Format::TarZst, 5, &mut |_| {}, &|| false).unwrap_err();
        assert!(e.to_string().contains("Güvensiz"), "{e:#}");
        only(&base, &[&arch]);
        let _ = fs::remove_dir_all(&base);
    }

    /// The new archive lists the same names and folders as the source.
    #[test]
    fn the_members_are_listed_as_in_the_source() {
        let base = tmp("names");
        let zip = source(&base, Format::Zip, "kaynak.zip");
        let names = |p: &Path| {
            let mut v: Vec<(String, bool)> = list(p)
                .unwrap()
                .into_iter()
                .map(|e| (e.path.trim_end_matches('/').to_string(), e.is_dir))
                .collect();
            v.sort();
            v
        };
        for format in [Format::TarZst, Format::SevenZ] {
            let made = convert(&zip, format, 5, &mut |_| {}, &|| false).unwrap();
            assert_eq!(names(&made), names(&zip), "{format:?}");
            let _ = fs::remove_file(&made);
        }
        let _ = fs::remove_dir_all(&base);
    }
}
