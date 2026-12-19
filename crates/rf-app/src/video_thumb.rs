//! A video's thumbnail from its first picture, decoded on the graphics card by our own engine (rustdecoder) instead of the shell,
//! in a helper process of its own.
//!
//! WHY. Measured 2026-12-01 on `thumb_probe` (256 px): a 4K HEVC clip 24 ms against Windows' ~400 ms; a folder of 40 videos 0.67 s
//! against 15.7 s. The shell starts Media Foundation for each file; here the file's index is read, one picture is decoded by
//! the video engine, converted and averaged down on the GPU, and only the thumbnail's pixels come back.
//!
//! WHY A PROCESS. The release profile is `panic = "abort"`: a panic in rustdecoder (a damaged or hostile file) or a graphics driver
//! that crashes ends the whole process, and a thread with `catch_unwind` cannot hold that. A thumbnail is made while a folder is
//! merely browsed, so the file manager must not be what dies. The decoding therefore runs in this same exe started as
//! `rustyfiles.exe --thumb-helper` (see `video_thumb_helper`); this file is the side of the file manager.
//!
//! PROTOCOL (the child's stdin and stdout, which no other process can reach; little endian, one request at a time per helper):
//!   request: `RFT1`, size u32, n u32 (UTF-16 units of the path), n x u16
//!   answer:  `RFA1`, status u8 (0 a picture, 1 nothing), and for 0: width u32, height u32, width x height x 4 bytes of BGRA
//! Anything that does not fit (bad magic, a length over the limits, a cut) is an error on the reading side, never a panic.
//!
//! LIFETIME AND LIMITS. A helper is started when the first video needs one (never for other files) and kept: it holds one GPU device
//! and the compiled shaders. Two helpers at most (two pictures decoded at once: the video engine is one piece of hardware and a 4K
//! clip holds a dozen big surfaces), each used by one request at a time. A helper idle for `RECYCLE_AFTER` is closed from here, one
//! idle for `IDLE_EXIT` ends by itself, and one whose stdin closes (this process gone) ends at once.
//!
//! FALLBACK. Every case below leaves that file's thumbnail to the shell, as before this module: a helper that cannot be started, dies,
//! answers garbage or takes over `LIMIT` (it is killed then), and an answer of "nothing" (not a video it can do, a black first
//! picture: that is a normal answer, not a failure). The next request starts a new helper. After `GIVE_UP_AFTER` failures in a row
//! the video path is off for the rest of the run (logged), and a file that took a helper down is not tried again in this run.
//!
//! BLACK FIRST PICTURES. Many clips start with a fade or a black frame; a thumbnail of it is useless and Windows picks a frame
//! further in. Frame 0 is what is made; if the whole thumbnail is nearly black the answer is "nothing" and the shell's choice is
//! shown. Picking a later frame ourselves would be: seek to the sync sample nearest a tenth of the clip and decode from there.

use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rf_win::thumbs::Bgra;

/// How long a caller waits for a helper's answer; a clip on a slow share or a hung driver ends here and the helper is killed.
const LIMIT: Duration = Duration::from_secs(5);
/// How many helpers (so how many pictures at once). One: each picture opens the card's video decoder with a set of large frames, and
/// two at once made the whole PC stutter on a folder of 4K clips the first time (the user, 2026-12-06). Measured on 207 and 159 cold
/// clips scrolled through: with two, the file manager's window stopped answering for about a second 10 to 13 times; with one, never
/// over 7 ms, and one was also the faster (4.1 s against 14.3 s for 159 clips: two decoders at once fought over the card).
const PERMITS: usize = 1;
/// After this many failures in a row the video path stops until the program is started again.
const GIVE_UP_AFTER: u32 = 3;
/// A helper not used for this long is closed from here (the helper's own `IDLE_EXIT` is longer: only a backstop). The GPU memory
/// of an idle helper goes back, and a helper that ended by itself is never written to.
const RECYCLE_AFTER: Duration = Duration::from_secs(4 * 60);
/// Files taken for the shell after a helper died on them, at most this many remembered.
const BAD_FILES: usize = 256;

/// The longest path the protocol carries (UTF-16 units; the system's own limit is 32767).
pub const MAX_PATH_UNITS: usize = 32_768;
/// The largest side of a picture the protocol carries; thumbnails are a few hundred pixels.
pub const MAX_SIDE: u32 = 2048;
const REQUEST_MAGIC: &[u8; 4] = b"RFT1";
const REPLY_MAGIC: &[u8; 4] = b"RFA1";

/// Whether a file of this name may be made here (by its extension only: nothing is opened).
///
/// Every container the engine reads, which is what this used to refuse: 10 cold clips of the ones left to the shell (`.ts`,
/// `.m2ts`, `.mts`, `.avi`, `.mpg`, `.vob`, `.m2v`, `.mxf`, `.3gp`) took 326 to 983 ms a picture there, drawn only 5 times, and
/// 18 to 30 ms here, all 10 (issue 1342).
pub fn handles(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        rustdecoder::container::EXTENSIONS
            .iter()
            .any(|k| e.eq_ignore_ascii_case(k))
    })
}

/// [`handles`], and for `.ts` and `.mts`, which are TypeScript sources at least as often as MPEG transport streams, the file's first
/// bytes must show the stream's packet sync (DirectLook's `is_transport_stream`): a folder of TypeScript code starts no helper. Reads
/// the file's head, so only from a worker.
pub fn is_video_file(path: &Path) -> bool {
    if !handles(path) {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ext != "ts" && ext != "mts" {
        return true;
    }
    use std::io::Read;
    let mut head = [0u8; 600];
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let n = f.read(&mut head).unwrap_or(0);
    crate::look::viewers::video::is_transport_stream(&head[..n])
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

pub fn write_request(w: &mut impl Write, path: &Path, size: u32) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.is_empty() || wide.len() > MAX_PATH_UNITS {
        return Err(bad("path length"));
    }
    let mut buf = Vec::with_capacity(12 + wide.len() * 2);
    buf.extend_from_slice(REQUEST_MAGIC);
    buf.extend_from_slice(&size.to_le_bytes());
    buf.extend_from_slice(&(wide.len() as u32).to_le_bytes());
    for u in &wide {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    // (one write: a request is never seen half sent by a reader that looks at the pipe in between)
    w.write_all(&buf)?;
    w.flush()
}

/// Reads one request; `Ok(None)` when the input ended cleanly before a request began.
pub fn read_request(r: &mut impl Read) -> io::Result<Option<(PathBuf, u32)>> {
    use std::os::windows::ffi::OsStringExt;
    let mut magic = [0u8; 4];
    // (a clean end is no byte at all; a cut inside the magic is an error)
    let mut got = 0;
    while got < 4 {
        match r.read(&mut magic[got..])? {
            0 if got == 0 => return Ok(None),
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => got += n,
        }
    }
    if &magic != REQUEST_MAGIC {
        return Err(bad("request magic"));
    }
    let size = read_u32(r)?;
    let n = read_u32(r)? as usize;
    if n == 0 || n > MAX_PATH_UNITS {
        return Err(bad("path length"));
    }
    let mut raw = Vec::new();
    r.take(n as u64 * 2).read_to_end(&mut raw)?;
    if raw.len() != n * 2 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let wide: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Ok(Some((
        PathBuf::from(std::ffi::OsString::from_wide(&wide)),
        size,
    )))
}

pub fn write_reply(w: &mut impl Write, pic: Option<&Bgra>) -> io::Result<()> {
    let mut buf = Vec::with_capacity(5 + pic.map_or(0, |p| 8 + p.data.len()));
    buf.extend_from_slice(REPLY_MAGIC);
    match pic {
        None => buf.push(1),
        Some(p) => {
            if p.width == 0
                || p.height == 0
                || p.width > MAX_SIDE
                || p.height > MAX_SIDE
                || p.data.len() != p.width as usize * p.height as usize * 4
            {
                return Err(bad("picture"));
            }
            buf.push(0);
            buf.extend_from_slice(&p.width.to_le_bytes());
            buf.extend_from_slice(&p.height.to_le_bytes());
            buf.extend_from_slice(&p.data);
        }
    }
    w.write_all(&buf)?;
    w.flush()
}

/// Reads one answer; a cut or a wrong one is an error.
pub fn read_reply(r: &mut impl Read) -> io::Result<Option<Bgra>> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != REPLY_MAGIC {
        return Err(bad("answer magic"));
    }
    let mut status = [0u8; 1];
    r.read_exact(&mut status)?;
    match status[0] {
        1 => Ok(None),
        0 => {
            let (width, height) = (read_u32(r)?, read_u32(r)?);
            if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
                return Err(bad("picture size"));
            }
            let want = width as usize * height as usize * 4;
            let mut data = Vec::new();
            r.take(want as u64).read_to_end(&mut data)?;
            if data.len() != want {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            Ok(Some(Bgra {
                width,
                height,
                data,
            }))
        }
        _ => Err(bad("answer status")),
    }
}

/// One live helper as the pool sees it: where requests go, where answers arrive (from a thread that reads the helper's output and
/// ends with it), and how to end it.
struct Conn {
    tx: Box<dyn Write + Send>,
    rx: Receiver<io::Result<Option<Bgra>>>,
    kill: Box<dyn FnMut() + Send>,
    last_used: Instant,
}

impl Conn {
    fn end(mut self) {
        (self.kill)();
    }
}

type Spawner = dyn Fn() -> io::Result<Conn> + Send + Sync;

/// The helpers and the rules for them. Generic over how a helper is started so that the fallbacks can be tried against fakes.
struct Pool {
    spawn: Box<Spawner>,
    /// One entry per permit: a helper, or `None` when none is running in that place. A taken entry is out of the list.
    free: Mutex<Vec<Option<Conn>>>,
    turn: Condvar,
    failures: AtomicU32,
    limit: Duration,
    recycle_after: Duration,
    bad_files: Mutex<HashSet<PathBuf>>,
}

impl Pool {
    fn new(spawn: Box<Spawner>, permits: usize, limit: Duration, recycle_after: Duration) -> Pool {
        Pool {
            spawn,
            free: Mutex::new((0..permits).map(|_| None).collect()),
            turn: Condvar::new(),
            failures: AtomicU32::new(0),
            limit,
            recycle_after,
            bad_files: Mutex::new(HashSet::new()),
        }
    }

    fn off(&self) -> bool {
        self.failures.load(Ordering::Relaxed) >= GIVE_UP_AFTER
    }

    /// Waits up to the limit for a place.
    fn take(&self) -> Option<Option<Conn>> {
        let list = self.free.lock().unwrap_or_else(|e| e.into_inner());
        let (mut list, t) = self
            .turn
            .wait_timeout_while(list, self.limit, |l| l.is_empty())
            .unwrap_or_else(|e| e.into_inner());
        if t.timed_out() && list.is_empty() {
            return None;
        }
        list.pop()
    }

    fn give_back(&self, c: Option<Conn>) {
        self.free.lock().unwrap_or_else(|e| e.into_inner()).push(c);
        self.turn.notify_one();
    }

    fn fail(&self, path: &Path, why: &str, file_at_fault: bool) {
        let n = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
        log::warn!(
            "video thumbnail helper: {why} on {} ({n} in a row)",
            path.display()
        );
        if n == GIVE_UP_AFTER {
            log::warn!(
                "video thumbnail helper: {GIVE_UP_AFTER} failures in a row, our own video thumbnails are off until the next start (the shell makes them)"
            );
        }
        if file_at_fault {
            let mut bad = self.bad_files.lock().unwrap_or_else(|e| e.into_inner());
            if bad.len() < BAD_FILES {
                bad.insert(path.to_path_buf());
            }
        }
    }

    /// The thumbnail of a video, or `None` when the shell is to make it (see the notes at the top).
    fn make(&self, path: &Path, size: u32) -> Option<Bgra> {
        if !handles(path)
            || self.off()
            || self
                .bad_files
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(path)
        {
            return None;
        }
        let mut conn = match self.take()? {
            Some(c) if c.last_used.elapsed() < self.recycle_after => Some(c),
            Some(c) => {
                c.end();
                None
            }
            None => None,
        };
        if conn.is_none() {
            match (self.spawn)() {
                Ok(c) => conn = Some(c),
                Err(e) => {
                    self.fail(path, &format!("could not be started ({e})"), false);
                    self.give_back(None);
                    return None;
                }
            }
        }
        let mut c = conn?;
        if let Err(e) = write_request(&mut c.tx, path, size.max(16)) {
            c.end();
            self.fail(path, &format!("could not be written to ({e})"), false);
            self.give_back(None);
            return None;
        }
        match c.rx.recv_timeout(self.limit) {
            Ok(Ok(answer)) => {
                self.failures.store(0, Ordering::Relaxed);
                c.last_used = Instant::now();
                self.give_back(Some(c));
                answer
            }
            Ok(Err(e)) => {
                c.end();
                self.fail(path, &format!("died or answered wrongly ({e})"), true);
                self.give_back(None);
                None
            }
            Err(RecvTimeoutError::Timeout) => {
                c.end();
                self.fail(path, &format!("took over {:?}", self.limit), true);
                self.give_back(None);
                None
            }
            Err(RecvTimeoutError::Disconnected) => {
                c.end();
                self.fail(path, "ended without an answer", true);
                self.give_back(None);
                None
            }
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        for c in self
            .free
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .flatten()
        {
            c.end();
        }
    }
}

/// The exe that is started as the helper: this program's own, unless a tool (the thumbnail probe) names the real one.
static HELPER_EXE: OnceLock<PathBuf> = OnceLock::new();

/// For a program that is not rustyfiles.exe itself (an example): the rustyfiles.exe to start as the helper.
pub fn set_helper_exe(path: PathBuf) {
    let _ = HELPER_EXE.set(path);
}

/// Starts `rustyfiles.exe --thumb-helper` with its input and output piped to us.
fn spawn_helper() -> io::Result<Conn> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let exe = match HELPER_EXE.get() {
        Some(p) => p.clone(),
        None => std::env::current_exe()?,
    };
    let mut child = Command::new(exe)
        .arg(crate::video_thumb_helper::ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let (stdin, stdout) = match (child.stdin.take(), child.stdout.take()) {
        (Some(i), Some(o)) => (i, o),
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("no pipes"));
        }
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("rf-video-thumb-reader".into())
        .spawn(move || {
            // ends with the helper: a read error or its end is the last thing sent
            let mut out = io::BufReader::new(stdout);
            loop {
                let r = read_reply(&mut out);
                let stop = r.is_err();
                if tx.send(r).is_err() || stop {
                    break;
                }
            }
        })?;
    Ok(Conn {
        tx: Box::new(stdin),
        rx,
        kill: Box::new(move || {
            let _ = child.kill();
            let _ = child.wait();
        }),
        last_used: Instant::now(),
    })
}

fn pool() -> &'static Pool {
    static P: OnceLock<Pool> = OnceLock::new();
    P.get_or_init(|| Pool::new(Box::new(spawn_helper), helpers(), LIMIT, RECYCLE_AFTER))
}

/// How many helpers: `PERMITS`, or `RUSTYFILES_VIDEO_HELPERS` (1 to 4) for measuring the choice (see `notes/tools`).
fn helpers() -> usize {
    std::env::var("RUSTYFILES_VIDEO_HELPERS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(PERMITS, |n| n.clamp(1, 4))
}

/// `RUSTYFILES_VIDEO_TRACE=1`: each video thumbnail made says on stderr when it was ready, for measuring a folder's time.
fn trace(ok: bool) {
    static ON: OnceLock<bool> = OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("RUSTYFILES_VIDEO_TRACE").is_some()) {
        eprintln!(
            "vthumb {} at {} ms",
            if ok { "made" } else { "none" },
            rf_win::process_age_ms()
        );
    }
}

/// Hands the maker to rf-win (once).
pub fn register() {
    rf_win::thumbs::set_video_thumbnail(thumbnail);
}

/// The video's first picture as a thumbnail, its long side at most `size`; `None` when this is not for the file (see the notes above).
/// Called from the thumbnail workers, never from the interface thread; it waits for a helper's turn and its answer, at most `LIMIT` each.
pub fn thumbnail(path: &Path, size: u32) -> Option<Bgra> {
    if !is_video_file(path) {
        // (before the pool exists: no helper is ever started for another kind of file)
        return None;
    }
    let r = pool().make(path, size);
    trace(r.is_some());
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typescript_file_is_not_sent_to_the_video_helper() {
        let dir = std::env::temp_dir().join(format!("rf-ts-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let code = dir.join("app.ts");
        std::fs::write(&code, b"export const answer: number = 42;\n").unwrap();
        let stream = dir.join("clip.ts");
        let mut packets = vec![0u8; 188 * 3];
        for k in 0..3 {
            packets[k * 188] = 0x47;
        }
        std::fs::write(&stream, &packets).unwrap();
        assert!(!is_video_file(&code), "TypeScript source");
        assert!(is_video_file(&stream), "MPEG transport stream");
        assert!(
            is_video_file(Path::new(r"C:\nowhere\clip.mp4")),
            "other containers by their extension only"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{Sender, channel};

    fn pic(w: u32, h: u32) -> Bgra {
        Bgra {
            width: w,
            height: h,
            data: (0..w * h * 4).map(|i| i as u8).collect(),
        }
    }

    /// Every container the engine reads is taken, and nothing else.
    #[test]
    fn only_the_containers_of_the_engine_are_taken() {
        for name in [
            "a.mp4", "A.MOV", "a.mkv", "a.webm", "a.m4v", "a.ts", "a.m2ts", "a.mts", "a.avi",
            "a.mpg", "a.mpeg", "a.vob", "a.m2v", "a.mxf", "a.3gp",
        ] {
            assert!(handles(Path::new(name)), "{name}");
        }
        for name in ["a.wmv", "a.flv", "a.png", "mp4", "a.mp4.txt", "a.tsx"] {
            assert!(!handles(Path::new(name)), "{name}");
        }
        // (a container the reader takes and this list lacks is a file never given a picture)
        for ext in rustdecoder::container::EXTENSIONS {
            assert!(handles(Path::new(&format!("a.{ext}"))), "{ext}");
        }
    }

    #[test]
    fn a_request_and_an_answer_make_the_round_trip() {
        let mut buf = Vec::new();
        let p = PathBuf::from("C:\\Videos\\clip \u{1F3AC} 1.mp4");
        write_request(&mut buf, &p, 256).unwrap();
        let mut r = &buf[..];
        assert_eq!(read_request(&mut r).unwrap(), Some((p, 256)));
        assert_eq!(read_request(&mut r).unwrap(), None, "a clean end");

        let mut buf = Vec::new();
        write_reply(&mut buf, Some(&pic(5, 3))).unwrap();
        write_reply(&mut buf, None).unwrap();
        let mut r = &buf[..];
        let got = read_reply(&mut r).unwrap().unwrap();
        assert_eq!((got.width, got.height, got.data), (5, 3, pic(5, 3).data));
        assert!(read_reply(&mut r).unwrap().is_none());
    }

    /// Every cut of a good message and a heap of bad ones are errors: never a panic, never a huge allocation that is believed.
    #[test]
    fn cut_and_garbage_input_is_an_error() {
        let mut req = Vec::new();
        write_request(&mut req, Path::new("C:\\a\\b.mp4"), 128).unwrap();
        for n in 1..req.len() {
            assert!(read_request(&mut &req[..n]).is_err(), "request cut at {n}");
        }
        let mut rep = Vec::new();
        write_reply(&mut rep, Some(&pic(4, 4))).unwrap();
        for n in 0..rep.len() {
            assert!(read_reply(&mut &rep[..n]).is_err(), "answer cut at {n}");
        }
        // a wrong magic, a zero or oversized length, an unknown status, an oversized picture
        assert!(read_request(&mut &b"XXXX\0\0\0\0\0\0\0\0"[..]).is_err());
        let mut z = REQUEST_MAGIC.to_vec();
        z.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
        assert!(read_request(&mut &z[..]).is_err(), "no path");
        let mut huge = REQUEST_MAGIC.to_vec();
        huge.extend_from_slice(&256u32.to_le_bytes());
        huge.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(read_request(&mut &huge[..]).is_err(), "path too long");
        assert!(read_reply(&mut &b"RFA1\x07"[..]).is_err());
        let mut big = REPLY_MAGIC.to_vec();
        big.push(0);
        big.extend_from_slice(&u32::MAX.to_le_bytes());
        big.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(read_reply(&mut &big[..]).is_err(), "picture too big");
        let mut zero = REPLY_MAGIC.to_vec();
        zero.push(0);
        zero.extend_from_slice(&[0; 8]);
        assert!(read_reply(&mut &zero[..]).is_err(), "empty picture");
        // pseudo-random bytes
        let mut x = 0x2545F491u32;
        for _ in 0..500 {
            let junk: Vec<u8> = (0..64)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect();
            let _ = read_request(&mut &junk[..]);
            let _ = read_reply(&mut &junk[..]);
        }
        // and a writer refuses what a reader would
        assert!(
            write_reply(
                &mut Vec::new(),
                Some(&Bgra {
                    width: 2,
                    height: 2,
                    data: vec![0; 3]
                })
            )
            .is_err()
        );
        assert!(write_request(&mut Vec::new(), Path::new(""), 1).is_err());
    }

    #[derive(Clone, Copy)]
    enum Does {
        Picture,
        Nothing,
        Die,
        Hang,
    }

    /// A pretend helper: it answers each request as `does` says.
    struct Fake {
        does: Arc<Mutex<Does>>,
        answers: Sender<io::Result<Option<Bgra>>>,
    }

    impl Write for Fake {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            let d = *self.does.lock().unwrap();
            match d {
                Does::Picture => self.answers.send(Ok(Some(pic(2, 2)))).ok(),
                Does::Nothing => self.answers.send(Ok(None)).ok(),
                Does::Die => self
                    .answers
                    .send(Err(io::ErrorKind::UnexpectedEof.into()))
                    .ok(),
                Does::Hang => None,
            };
            Ok(())
        }
    }

    struct Rig {
        pool: Pool,
        does: Arc<Mutex<Does>>,
        spawned: Arc<AtomicUsize>,
        killed: Arc<AtomicUsize>,
        cannot_start: Arc<Mutex<bool>>,
    }

    fn rig(limit_ms: u64, recycle_ms: u64) -> Rig {
        let does = Arc::new(Mutex::new(Does::Picture));
        let (spawned, killed) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let cannot_start = Arc::new(Mutex::new(false));
        let (d, s, k, c) = (
            does.clone(),
            spawned.clone(),
            killed.clone(),
            cannot_start.clone(),
        );
        let spawn = move || {
            if *c.lock().unwrap() {
                return Err(io::Error::other("no such exe"));
            }
            s.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = channel();
            let k = k.clone();
            Ok(Conn {
                tx: Box::new(Fake {
                    does: d.clone(),
                    answers: tx,
                }),
                rx,
                kill: Box::new(move || {
                    k.fetch_add(1, Ordering::Relaxed);
                }),
                last_used: Instant::now(),
            })
        };
        Rig {
            pool: Pool::new(
                Box::new(spawn),
                2,
                Duration::from_millis(limit_ms),
                Duration::from_millis(recycle_ms),
            ),
            does,
            spawned,
            killed,
            cannot_start,
        }
    }

    fn set(r: &Rig, d: Does) {
        *r.does.lock().unwrap() = d;
    }

    #[test]
    fn a_helper_is_started_once_and_kept() {
        let r = rig(500, 60_000);
        for _ in 0..4 {
            assert!(r.pool.make(Path::new("C:\\v\\a.mp4"), 256).is_some());
        }
        assert_eq!(r.spawned.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn no_helper_is_started_for_a_file_that_is_no_video() {
        let r = rig(500, 60_000);
        assert!(r.pool.make(Path::new("C:\\v\\a.png"), 256).is_none());
        assert!(r.pool.make(Path::new("C:\\v\\a.wmv"), 256).is_none());
        assert_eq!(r.spawned.load(Ordering::Relaxed), 0);
        assert!(thumbnail(Path::new("C:\\v\\a.png"), 256).is_none());
    }

    #[test]
    fn nothing_as_the_answer_is_no_failure() {
        let r = rig(500, 60_000);
        set(&r, Does::Nothing);
        for i in 0..10 {
            assert!(
                r.pool
                    .make(Path::new(&format!("C:\\v\\{i}.mp4")), 256)
                    .is_none()
            );
        }
        assert!(!r.pool.off());
        set(&r, Does::Picture);
        assert!(
            r.pool.make(Path::new("C:\\v\\x.mp4"), 256).is_some(),
            "still working after ten no's"
        );
        assert_eq!(r.spawned.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_dying_helper_costs_that_file_and_the_next_one_starts_afresh() {
        let r = rig(500, 60_000);
        assert!(r.pool.make(Path::new("C:\\v\\a.mp4"), 256).is_some());
        set(&r, Does::Die);
        assert!(r.pool.make(Path::new("C:\\v\\b.mp4"), 256).is_none());
        assert_eq!(r.killed.load(Ordering::Relaxed), 1);
        set(&r, Does::Picture);
        assert!(r.pool.make(Path::new("C:\\v\\c.mp4"), 256).is_some());
        assert_eq!(r.spawned.load(Ordering::Relaxed), 2);
        assert!(
            r.pool.make(Path::new("C:\\v\\b.mp4"), 256).is_none(),
            "the file that took a helper down is left to the shell"
        );
    }

    #[test]
    fn three_failures_in_a_row_switch_the_video_path_off_but_a_success_in_between_does_not() {
        let r = rig(500, 60_000);
        set(&r, Does::Die);
        assert!(r.pool.make(Path::new("C:\\v\\1.mp4"), 256).is_none());
        assert!(r.pool.make(Path::new("C:\\v\\2.mp4"), 256).is_none());
        set(&r, Does::Picture);
        assert!(r.pool.make(Path::new("C:\\v\\3.mp4"), 256).is_some());
        set(&r, Does::Die);
        assert!(r.pool.make(Path::new("C:\\v\\4.mp4"), 256).is_none());
        assert!(r.pool.make(Path::new("C:\\v\\5.mp4"), 256).is_none());
        assert!(!r.pool.off(), "the success reset the count");
        assert!(r.pool.make(Path::new("C:\\v\\6.mp4"), 256).is_none());
        assert!(r.pool.off());
        let spawned = r.spawned.load(Ordering::Relaxed);
        set(&r, Does::Picture);
        assert!(
            r.pool.make(Path::new("C:\\v\\7.mp4"), 256).is_none(),
            "off for the run"
        );
        assert_eq!(
            r.spawned.load(Ordering::Relaxed),
            spawned,
            "and no helper is started for it"
        );
    }

    #[test]
    fn a_hanging_helper_is_killed_at_the_limit() {
        let r = rig(80, 60_000);
        set(&r, Does::Hang);
        let t = Instant::now();
        assert!(r.pool.make(Path::new("C:\\v\\a.mp4"), 256).is_none());
        assert!(t.elapsed() < Duration::from_millis(1500));
        assert_eq!(r.killed.load(Ordering::Relaxed), 1);
        set(&r, Does::Picture);
        assert!(r.pool.make(Path::new("C:\\v\\b.mp4"), 256).is_some());
    }

    #[test]
    fn a_helper_that_cannot_be_started_is_a_failure_too() {
        let r = rig(500, 60_000);
        *r.cannot_start.lock().unwrap() = true;
        for i in 0..3 {
            assert!(
                r.pool
                    .make(Path::new(&format!("C:\\v\\{i}.mp4")), 256)
                    .is_none()
            );
        }
        assert!(r.pool.off());
    }

    #[test]
    fn a_helper_idle_for_long_is_closed_and_replaced() {
        let r = rig(500, 30);
        assert!(r.pool.make(Path::new("C:\\v\\a.mp4"), 256).is_some());
        std::thread::sleep(Duration::from_millis(80));
        assert!(r.pool.make(Path::new("C:\\v\\b.mp4"), 256).is_some());
        assert_eq!(r.spawned.load(Ordering::Relaxed), 2);
        assert_eq!(r.killed.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn two_run_at_once_and_the_others_wait_for_their_turn() {
        let r = Arc::new(rig(2000, 60_000));
        let hs: Vec<_> = (0..6)
            .map(|i| {
                let r = r.clone();
                std::thread::spawn(move || {
                    r.pool
                        .make(Path::new(&format!("C:\\v\\{i}.mp4")), 256)
                        .is_some()
                })
            })
            .collect();
        for h in hs {
            assert!(h.join().unwrap());
        }
        assert!(r.spawned.load(Ordering::Relaxed) <= 2);
    }
}
