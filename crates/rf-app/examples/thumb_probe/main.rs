//! Measures the ways a thumbnail can be made, on the files of real folders:
//! `cargo run --profile fast -p rf-app --example thumb_probe -- <size px> <files per folder> <folder>...`
//!
//! For each file, in this order:
//! - `cache`: Windows' thumbnail cache only (IThumbnailCache, WTS_INCACHEONLY): a hit or a miss, and its time;
//! - `forced`: Windows makes it afresh (WTS_FORCEEXTRACTION), as on a first visit with no cache;
//! - `factory`: what rustyfiles asks today (IShellItemImageFactory), now that the cache holds it;
//! - `embedded`: the smallest JPEG preview kept inside the file that is still big enough (a RAW's previews, a camera JPEG's EXIF
//!   thumbnail or its MPF preview), reading only the file's head and that preview;
//! - `wic`: Windows' codec called directly, decoding at a smaller scale (IWICBitmapSourceTransform);
//! - `full`: the whole picture decoded by the image crate, then shrunk;
//! - `video`: rustdecoder's first frame on the GPU (open + decode + read back, a new GPU device each time);
//! - `stream`: a PNG read row by row and shrunk as it is read; `inflate`: only the PNG's inflating (the one-thread floor);
//! - `psd`: rustyfiles' own Photoshop reader;
//! - `dc-1`, `dc-16`, `dc-skip`: a JPEG from its blocks' averages alone (rf-core's dcjpeg.rs), on 1 or 16 threads, and skipping the
//!   restart intervals the thumbnail needs no row from.
//! Env: PROBE_ONLY=jpeg|png|raw|video|psd, PROBE_MIN_MB, PROBE_BATCH=<workers> (a whole folder, Windows against ours),
//! PROBE_CACHE (ways to keep made thumbnails on disk: size, store and read time), PROBE_PHASES (where the time goes), PROBE_DEBUG (+ PROBE_SAVE=<dir>: the DC thumbnail beside Windows' codec's).
//! Windows' thumbnail cache is only read and added to (as by any Explorer visit), never deleted.

#[cfg(windows)]
use image::ImageEncoder;

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: thumb_probe <size px> <files per folder> <folder>...");
        std::process::exit(2);
    }
    let size: u32 = args[0].parse().expect("size");
    let per: usize = args[1].parse().expect("count");
    // the video maker starts rustyfiles.exe as its helper: this example is not that exe, so the one beside it is named (or PROBE_HELPER_EXE)
    if let Some(p) = std::env::var_os("PROBE_HELPER_EXE")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()?
                .parent()?
                .parent()
                .map(|d| d.join("rustyfiles.exe"))
        })
    {
        rf_app::video_thumb::set_helper_exe(p);
    }
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
        );
    }
    for dir in &args[2..] {
        // the shell takes no forward slashes in a path
        probe_folder(std::path::Path::new(&dir.replace('/', "\\")), size, per);
    }
}

#[cfg(windows)]
const KINDS: [&str; 16] = [
    "cache",
    "forced",
    "factory",
    "embedded",
    "wic",
    "full",
    "video",
    "stream",
    "psd",
    "dc-1",
    "dc-16",
    "dc-skip",
    "inflate",
    "video-gpu",
    "dc-real",
    "video-real",
];

#[cfg(windows)]
fn probe_folder(dir: &std::path::Path, size: u32, per: usize) {
    use std::time::Instant;
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .expect("folder")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && kind_of(p).is_some())
        .filter(|p| {
            std::env::var("PROBE_MIN_MB")
                .ok()
                .and_then(|m| m.parse::<u64>().ok())
                .is_none_or(|m| std::fs::metadata(p).map_or(0, |x| x.len()) >= m << 20)
        })
        .filter(|p| std::env::var("PROBE_ONLY").map_or(true, |o| kind_name(p) == Some(o.as_str())))
        .filter(|p| {
            std::env::var("PROBE_ONLY_OLD")
                .map_or(true, |o| o != "video" || kind_of(p) == Some(Kind::Video))
        })
        .collect();
    files.sort();
    files.truncate(per);
    if std::env::var("PROBE_CACHE").is_ok() {
        cache_bench(&files, size);
        return;
    }
    let mut times: Vec<Vec<f64>> = vec![Vec::new(); KINDS.len()];
    let mut hits = 0usize;
    let mut fails = vec![0usize; KINDS.len()];
    let mut bytes = 0u64;
    for p in &files {
        let k = kind_of(p).unwrap();
        let len = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        bytes += len;
        // the file's bytes into the system's file cache first, so that each way pays for its work and not for the disk
        if len < 200 << 20 {
            let _ = std::fs::read(p);
        } else {
            let _ = video(p);
        }
        let mut time = |i: usize, f: &mut dyn FnMut() -> bool| {
            let t = Instant::now();
            let ok = f();
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            if ok { times[i].push(ms) } else { fails[i] += 1 }
        };
        let mut hit = false;
        time(0, &mut || {
            hit = shell_cache(p, size, false);
            true
        });
        hits += hit as usize;
        time(1, &mut || shell_cache(p, size, true));
        time(2, &mut || match rf_win::thumbs::get_image(
            p,
            size,
            rf_win::thumbs::Kind::ThumbnailOnly,
        ) {
            Ok(_) => true,
            Err(e) => {
                if std::env::var("PROBE_DEBUG").is_ok() {
                    eprintln!("factory {}: {e}", p.display());
                }
                false
            }
        });
        if k == Kind::Video {
            time(6, &mut || video(p));
            time(13, &mut || video_gpu(p, size));
            time(15, &mut || {
                rf_app::video_thumb::thumbnail(p, size).is_some()
            });
        } else if k == Kind::Psd {
            time(8, &mut || rf_win::psd_thumb::thumbnail(p, size).is_some());
        } else {
            if k == Kind::Png {
                time(7, &mut || png_stream(p, size));
            }
            if k != Kind::Png {
                time(3, &mut || embedded(p, size));
            }
            if k == Kind::Jpeg {
                time(9, &mut || dc_thumb(p, size, 1, false));
                time(10, &mut || dc_thumb(p, size, 16, false));
                time(11, &mut || dc_thumb(p, size, 16, true));
                time(14, &mut || rf_win::dc_thumb::thumbnail(p, size).is_some());
                if std::env::var("PROBE_DEBUG").is_ok() {
                    dc_check(p, size);
                }
            }
            if k == Kind::Png {
                time(12, &mut || inflate_only(p));
            }
            time(4, &mut || wic_scaled(p, size));
            if k != Kind::Raw {
                time(5, &mut || full(p, size));
            }
        }
    }
    println!(
        "\n{} — {} files, {:.0} MB, {size}px; already in Windows' cache: {hits}/{}",
        dir.display(),
        files.len(),
        bytes as f64 / 1e6,
        files.len()
    );
    println!(
        "  {:<9} {:>8} {:>8} {:>8} {:>6}",
        "way", "median", "p90", "max", "fail"
    );
    for (i, name) in KINDS.iter().enumerate() {
        let t = &mut times[i];
        if t.is_empty() && fails[i] == 0 {
            continue;
        }
        t.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let at = |q: f64| {
            if t.is_empty() {
                f64::NAN
            } else {
                t[((t.len() - 1) as f64 * q).round() as usize]
            }
        };
        if name == &"cache" {
            println!(
                "  {:<9} {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>6}   (hit or miss)",
                name,
                at(0.5),
                at(0.9),
                at(1.0),
                fails[i]
            );
        } else {
            println!(
                "  {:<9} {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>6}",
                name,
                at(0.5),
                at(0.9),
                at(1.0),
                fails[i]
            );
        }
    }
    // the whole folder as the app would make it: PROBE_BATCH workers, each taking the next file (Windows afresh, then ours)
    if let Some(workers) = std::env::var("PROBE_BATCH")
        .ok()
        .and_then(|w| w.parse::<usize>().ok())
    {
        let batch = |ours: bool| {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let t = Instant::now();
            std::thread::scope(|sc| {
                for _ in 0..workers {
                    sc.spawn(|| {
                        unsafe {
                            let _ = windows::Win32::System::Com::CoInitializeEx(
                                None,
                                windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
                            );
                        }
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(p) = files.get(i) else { break };
                            if !ours {
                                shell_cache(p, size, true);
                                continue;
                            }
                            let _ = match kind_of(p).unwrap() {
                                Kind::Jpeg => {
                                    embedded(p, size)
                                        || rf_win::dc_thumb::thumbnail(p, size).is_some()
                                        || wic_scaled(p, size)
                                }
                                Kind::Raw => embedded(p, size),
                                Kind::Png => png_stream(p, size),
                                Kind::Psd => rf_win::psd_thumb::thumbnail(p, size).is_some(),
                                Kind::Video => rf_app::video_thumb::thumbnail(p, size).is_some(),
                            };
                        }
                    });
                }
            });
            t.elapsed().as_secs_f64() * 1000.0
        };
        let (w, o) = (batch(false), batch(true));
        println!(
            "  whole folder with {workers} workers: Windows afresh {w:.0} ms, ours {o:.0} ms ({:.1}x)",
            w / o
        );
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Jpeg,
    Png,
    Raw,
    Video,
    Psd,
}

#[cfg(windows)]
fn kind_name(p: &std::path::Path) -> Option<&'static str> {
    Some(match kind_of(p)? {
        Kind::Jpeg => "jpeg",
        Kind::Png => "png",
        Kind::Raw => "raw",
        Kind::Video => "video",
        Kind::Psd => "psd",
    })
}

#[cfg(windows)]
fn kind_of(p: &std::path::Path) -> Option<Kind> {
    match p.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => Some(Kind::Jpeg),
        "png" => Some(Kind::Png),
        "arw" | "cr2" | "cr3" | "nef" | "dng" => Some(Kind::Raw),
        "mp4" | "mov" | "mkv" => Some(Kind::Video),
        "psd" | "psb" => Some(Kind::Psd),
        _ => None,
    }
}

/// Windows' thumbnail cache: `forced` makes it afresh, else only a cached one is taken. Whether one came back.
#[cfg(windows)]
fn shell_cache(p: &std::path::Path, size: u32, forced: bool) -> bool {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Shell::*;
    use windows::core::PCWSTR;
    let w: Vec<u16> = p.as_os_str().encode_wide_z();
    unsafe {
        let Ok(cache) = CoCreateInstance::<_, IThumbnailCache>(
            &LocalThumbnailCache,
            None,
            CLSCTX_INPROC_SERVER,
        ) else {
            return false;
        };
        let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(w.as_ptr()), None)
        else {
            return false;
        };
        let mut bmp: Option<ISharedBitmap> = None;
        let flags = if forced {
            WTS_FORCEEXTRACTION
        } else {
            WTS_INCACHEONLY
        };
        if let Err(e) = cache.GetThumbnail(&item, size, flags, Some(&mut bmp), None, None) {
            if forced && std::env::var("PROBE_DEBUG").is_ok() {
                eprintln!("forced {}: {e}", p.display());
            }
            return false;
        }
        bmp.is_some_and(|b| b.GetSharedBitmap().is_ok())
    }
}

#[cfg(windows)]
trait WideZ {
    fn encode_wide_z(&self) -> Vec<u16>;
}
#[cfg(windows)]
impl WideZ for std::ffi::OsStr {
    fn encode_wide_z(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(Some(0)).collect()
    }
}

/// The biggest JPEG kept in the file's TIFF directories (a RAW's own, or the EXIF block of a JPEG), when its long side reaches
/// `size`: decoded and shrunk. False when there is none that big.
#[cfg(windows)]
fn embedded(p: &std::path::Path, size: u32) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    // only the head of the file (where the directories are) and then the preview's own bytes are read
    let Ok(mut file) = std::fs::File::open(p) else {
        return false;
    };
    let mut head = vec![0u8; 256 * 1024];
    let Ok(got) = file.read(&mut head) else {
        return false;
    };
    head.truncate(got);
    // a camera JPEG's other pictures (Multi-Picture Format, APP2 "MPF "): usually a 1616x1080-ish preview after the main one
    let mut mpf: Vec<(usize, usize)> = Vec::new();
    let (tiff_at, tiff): (usize, &[u8]) = if head.starts_with(&[0xFF, 0xD8]) {
        // the EXIF block: APP1 "Exif  " then a TIFF header
        let mut i = 2;
        let mut found = None;
        while i + 4 < head.len() && head[i] == 0xFF {
            let marker = head[i + 1];
            let len = u16::from_be_bytes([head[i + 2], head[i + 3]]) as usize;
            if marker == 0xE2 && head.get(i + 4..i + 8) == Some(b"MPF ") {
                let base = i + 8;
                if let Some(t) = head.get(base..(i + 2 + len).min(head.len())) {
                    mpf = mp_entries(t)
                        .into_iter()
                        .map(|(o, l)| (base + o, l))
                        .collect();
                }
            }
            if marker == 0xE1 && found.is_none() && head.get(i + 4..i + 10) == Some(b"Exif  ") {
                found = head
                    .get(i + 10..(i + 2 + len).min(head.len()))
                    .map(|t| (i + 10, t));
            }
            if marker == 0xDA {
                break;
            }
            i += 2 + len;
        }
        match found {
            Some(t) => t,
            None => return false,
        }
    } else {
        (0, &head[..])
    };
    // the JPEGs named: each one's size read from its own first bytes
    let mut best: Option<(u32, usize, usize)> = None;
    let named: Vec<(usize, usize)> = tiff_jpegs(tiff)
        .into_iter()
        .map(|(o, l)| (tiff_at + o, l))
        .chain(mpf)
        .collect();
    for (at, len) in named {
        let mut start = vec![0u8; len.min(64 * 1024)];
        if file.seek(SeekFrom::Start(at as u64)).is_err() || file.read_exact(&mut start).is_err() {
            continue;
        }
        let Ok((w, h)) =
            image::ImageReader::with_format(std::io::Cursor::new(&start), image::ImageFormat::Jpeg)
                .into_dimensions()
        else {
            continue;
        };
        let side = w.max(h);
        if std::env::var("PROBE_DEBUG").is_ok() {
            eprintln!("embedded {}: {w}x{h} at {at}, {len} bytes", p.display());
        }
        // the smallest one that is still big enough
        if side >= size && best.is_none_or(|(b, _, _)| side < b) {
            best = Some((side, at, len));
        }
    }
    let Some((side, at, len)) = best else {
        return false;
    };
    if side < size {
        return false;
    }
    let mut j = vec![0u8; len];
    if file.seek(SeekFrom::Start(at as u64)).is_err() || file.read_exact(&mut j).is_err() {
        return false;
    }
    image::load_from_memory_with_format(&j, image::ImageFormat::Jpeg)
        .map(|i| i.thumbnail(size, size))
        .is_ok()
}

/// (offset, length) of each picture but the first in an MPF block's MP Entry list (tag 0xB002), offsets from its TIFF header.
#[cfg(windows)]
fn mp_entries(t: &[u8]) -> Vec<(usize, usize)> {
    let le = match t.get(0..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return Vec::new(),
    };
    let u16_at = |o: usize| {
        t.get(o..o + 2).map(|b| {
            if le {
                u16::from_le_bytes([b[0], b[1]])
            } else {
                u16::from_be_bytes([b[0], b[1]])
            }
        })
    };
    let u32_at = |o: usize| {
        t.get(o..o + 4).map(|b| {
            if le {
                u32::from_le_bytes([b[0], b[1], b[2], b[3]])
            } else {
                u32::from_be_bytes([b[0], b[1], b[2], b[3]])
            }
        })
    };
    let Some(ifd) = u32_at(4).map(|v| v as usize) else {
        return Vec::new();
    };
    let Some(n) = u16_at(ifd) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in 0..n as usize {
        let at = ifd + 2 + e * 12;
        if u16_at(at) == Some(0xB002) {
            let (count, off) = (
                u32_at(at + 4).unwrap_or(0) as usize,
                u32_at(at + 8).unwrap_or(0) as usize,
            );
            for k in 0..count / 16 {
                let (size, offset) = (
                    u32_at(off + k * 16 + 4).unwrap_or(0) as usize,
                    u32_at(off + k * 16 + 8).unwrap_or(0) as usize,
                );
                if offset != 0 && size != 0 {
                    out.push((offset, size));
                }
            }
        }
    }
    out
}

/// (offset, length) of each JPEG named by a TIFF directory chain (tags 0x201/0x202), offsets from the TIFF header.
#[cfg(windows)]
fn tiff_jpegs(t: &[u8]) -> Vec<(usize, usize)> {
    let le = match t.get(0..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return Vec::new(),
    };
    let u16_at = |o: usize| {
        t.get(o..o + 2).map(|b| {
            if le {
                u16::from_le_bytes([b[0], b[1]])
            } else {
                u16::from_be_bytes([b[0], b[1]])
            }
        })
    };
    let u32_at = |o: usize| {
        t.get(o..o + 4).map(|b| {
            if le {
                u32::from_le_bytes([b[0], b[1], b[2], b[3]])
            } else {
                u32::from_be_bytes([b[0], b[1], b[2], b[3]])
            }
        })
    };
    let mut out = Vec::new();
    let mut ifd = u32_at(4).unwrap_or(0) as usize;
    let mut seen = 0;
    while ifd != 0 && seen < 8 {
        seen += 1;
        let Some(n) = u16_at(ifd) else { break };
        let (mut off, mut len) = (None, None);
        for e in 0..n as usize {
            let at = ifd + 2 + e * 12;
            match u16_at(at) {
                Some(0x201) => off = u32_at(at + 8),
                Some(0x202) => len = u32_at(at + 8),
                _ => {}
            }
        }
        if let (Some(o), Some(l)) = (off, len) {
            out.push((o as usize, l as usize));
        }
        ifd = u32_at(ifd + 2 + n as usize * 12).unwrap_or(0) as usize;
    }
    out
}

/// Windows' codec, asked for the picture at (about) the thumbnail's size: a JPEG decodes at 1/2, 1/4 or 1/8 of its size then.
#[cfg(windows)]
fn wic_scaled(p: &std::path::Path, size: u32) -> bool {
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::core::{Interface, PCWSTR};
    let w = p.as_os_str().encode_wide_z();
    unsafe {
        let run = || -> windows::core::Result<()> {
            let f: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let dec = f.CreateDecoderFromFilename(
                PCWSTR(w.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?;
            let frame = dec.GetFrame(0)?;
            let (mut fw, mut fh) = (0u32, 0u32);
            frame.GetSize(&mut fw, &mut fh)?;
            let k = size as f64 / fw.max(fh) as f64;
            let (mut tw, mut th) = (
                ((fw as f64 * k).round() as u32).max(1),
                ((fh as f64 * k).round() as u32).max(1),
            );
            let src: IWICBitmapSource = match frame.cast::<IWICBitmapSourceTransform>() {
                Ok(tr) => {
                    // the decoder's own nearest size at or above the wanted one, then a scaler for the rest
                    tr.GetClosestSize(&mut tw, &mut th)?;
                    if std::env::var("PROBE_DEBUG").is_ok() {
                        eprintln!("wic {}: {fw}x{fh} -> closest {tw}x{th}", p.display());
                    }
                    let mut fmt = GUID_WICPixelFormat32bppBGRA;
                    tr.GetClosestPixelFormat(&mut fmt)?;
                    let bpp = 4;
                    let mut buf = vec![0u8; (tw * th * bpp) as usize];
                    tr.CopyPixels(
                        std::ptr::null(),
                        tw,
                        th,
                        &fmt,
                        WICBitmapTransformRotate0,
                        tw * bpp,
                        &mut buf,
                    )?;
                    let bmp = f.CreateBitmapFromMemory(tw, th, &fmt, tw * bpp, &buf)?;
                    bmp.cast()?
                }
                Err(_) => frame.cast()?,
            };
            let sc = f.CreateBitmapScaler()?;
            let (nw, nh) = (
                ((fw as f64 * k).round() as u32).max(1),
                ((fh as f64 * k).round() as u32).max(1),
            );
            sc.Initialize(&src, nw, nh, WICBitmapInterpolationModeFant)?;
            let conv = f.CreateFormatConverter()?;
            conv.Initialize(
                &sc,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            let mut data = vec![0u8; (nw * nh * 4) as usize];
            conv.CopyPixels(std::ptr::null(), nw * 4, &mut data)?;
            Ok(())
        };
        run().is_ok()
    }
}

/// The whole picture decoded by the image crate, then shrunk.
#[cfg(windows)]
fn full(p: &std::path::Path, size: u32) -> bool {
    image::open(p).map(|i| i.thumbnail(size, size)).is_ok()
}

/// A PNG read row by row and shrunk as it is read (an area average into one output row at a time): the full-size picture
/// is never held, so a 15 000 px poster needs a few MB and not 700.
#[cfg(windows)]
fn png_stream(p: &std::path::Path, size: u32) -> bool {
    let run = || -> Option<()> {
        let file = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(p).ok()?);
        let mut dec = png::Decoder::new(file);
        dec.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = dec.read_info().ok()?;
        let (w, h) = (reader.info().width as usize, reader.info().height as usize);
        let ch = reader.output_color_type().0.samples();
        let k = w.max(h).div_ceil(size as usize).max(1);
        let (ow, oh) = (w.div_ceil(k), h.div_ceil(k));
        let mut acc = vec![0u32; ow * ch];
        let mut out = vec![0u8; ow * oh * ch];
        let mut rows_in = 0usize;
        let mut y = 0usize;
        while let Some(row) = reader.next_row().ok()? {
            let d = row.data();
            for (x, px) in d.chunks_exact(ch).enumerate() {
                let o = (x / k) * ch;
                for c in 0..ch {
                    acc[o + c] += px[c] as u32;
                }
            }
            rows_in += 1;
            y += 1;
            if rows_in == k || y == h {
                let oy = (y - 1) / k;
                for ox in 0..ow {
                    let cols = (w - ox * k).min(k) as u32;
                    let n = cols * rows_in as u32;
                    for c in 0..ch {
                        out[(oy * ow + ox) * ch + c] = (acc[ox * ch + c] / n) as u8;
                    }
                }
                acc.iter_mut().for_each(|a| *a = 0);
                rows_in = 0;
            }
        }
        std::hint::black_box(&out);
        Some(())
    };
    run().is_some()
}

/// The DC-only JPEG thumbnail (see rf-core's dcjpeg.rs), shrunk to its size from the block rows it decoded.
#[cfg(windows)]
fn dc_pixels(
    p: &std::path::Path,
    size: u32,
    threads: usize,
    skip: bool,
) -> Option<(usize, usize, Vec<u8>, usize, usize)> {
    let t = std::time::Instant::now();
    let bytes = std::fs::read(p).ok()?;
    if std::env::var("PROBE_PHASES").is_ok() {
        eprintln!("  read {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    }
    let d = rf_core::dcjpeg::decode(&bytes, size, threads, skip, &|| {})?;
    let (segments_decoded, segments_total) = (d.segments_decoded, d.segments_total);
    let (ow, oh, out) = rf_core::dcjpeg::to_rgb(&d);
    Some((ow, oh, out, segments_decoded, segments_total))
}

#[cfg(windows)]
fn dc_thumb(p: &std::path::Path, size: u32, threads: usize, skip: bool) -> bool {
    dc_pixels(p, size, threads, skip).is_some()
}

/// How far the DC thumbnail is from Windows' codec's picture of the same size (mean difference per channel, 0-255).
#[cfg(windows)]
fn dc_check(p: &std::path::Path, size: u32) {
    let Some((ow, oh, dc, used, total)) = dc_pixels(p, size, 16, true) else {
        eprintln!("dc {}: not decoded", p.display());
        return;
    };
    let Some(w) = wic_exact(p, ow as u32, oh as u32) else {
        return;
    };
    let diff: u64 = (0..ow * oh)
        .map(|i| {
            (0..3)
                .map(|c| (dc[i * 3 + c] as i32 - w[i * 4 + 2 - c] as i32).unsigned_abs() as u64)
                .sum::<u64>()
        })
        .sum();
    eprintln!(
        "dc {}: {ow}x{oh}, {used}/{total} intervals decoded, mean difference from WIC {:.2}",
        p.display(),
        diff as f64 / (ow * oh * 3) as f64
    );
    if let Ok(dir) = std::env::var("PROBE_SAVE") {
        let name = p.file_stem().unwrap().to_string_lossy().to_string();
        let _ = image::RgbImage::from_raw(ow as u32, oh as u32, dc)
            .map(|i| i.save(format!("{dir}/{name}-dc.png")));
        let rgb: Vec<u8> = w.chunks_exact(4).flat_map(|b| [b[2], b[1], b[0]]).collect();
        let _ = image::RgbImage::from_raw(ow as u32, oh as u32, rgb)
            .map(|i| i.save(format!("{dir}/{name}-wic.png")));
    }
}

/// Windows' codec's picture at exactly `w` x `h`, BGRA.
#[cfg(windows)]
fn wic_exact(p: &std::path::Path, w: u32, h: u32) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::core::PCWSTR;
    let wz = p.as_os_str().encode_wide_z();
    unsafe {
        let f: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let dec = f
            .CreateDecoderFromFilename(
                PCWSTR(wz.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let sc = f.CreateBitmapScaler().ok()?;
        sc.Initialize(&frame, w, h, WICBitmapInterpolationModeFant)
            .ok()?;
        let conv = f.CreateFormatConverter().ok()?;
        conv.Initialize(
            &sc,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let mut data = vec![0u8; (w * h * 4) as usize];
        conv.CopyPixels(std::ptr::null(), w * 4, &mut data).ok()?;
        Some(data)
    }
}

/// Only the inflating of a PNG's pixel data (no unfiltering): the floor of any one-thread PNG decoder.
#[cfg(windows)]
fn inflate_only(p: &std::path::Path) -> bool {
    let Ok(b) = std::fs::read(p) else {
        return false;
    };
    let mut z = Vec::new();
    let (mut i, mut raw) = (8usize, 0usize);
    while i + 8 <= b.len() {
        let l = u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
        let t = &b[i + 4..i + 8];
        if t == b"IHDR" {
            let w = u32::from_be_bytes([b[i + 8], b[i + 9], b[i + 10], b[i + 11]]) as usize;
            let h = u32::from_be_bytes([b[i + 12], b[i + 13], b[i + 14], b[i + 15]]) as usize;
            let bpp = match b[i + 17] {
                6 => 4,
                2 => 3,
                4 => 2,
                _ => 1,
            } * (b[i + 16] as usize / 8).max(1);
            raw = (w * bpp + 1) * h;
        }
        if t == b"IDAT" {
            z.extend_from_slice(&b[i + 8..i + 8 + l]);
        }
        i += 12 + l;
    }
    let mut out = Vec::with_capacity(raw);
    let mut d = flate2::Decompress::new(true);
    d.decompress_vec(&z, &mut out, flate2::FlushDecompress::Finish)
        .is_ok()
        && out.len() == raw
}

/// How the made thumbnails could be kept on disk: for each way of storing them, the bytes each takes, and the time to
/// store and to read back one (to BGRA pixels again).
#[cfg(windows)]
fn cache_bench(files: &[std::path::PathBuf], size: u32) {
    use std::time::Instant;
    // the thumbnails: Windows' codec at the size, BGRA (straight alpha)
    let thumbs: Vec<(u32, u32, Vec<u8>, bool)> = files
        .iter()
        .filter(|p| matches!(kind_of(p), Some(Kind::Jpeg | Kind::Png | Kind::Raw)))
        .filter_map(|p| {
            let (w, h) = wic_size(p)?;
            let k = size as f64 / w.max(h) as f64;
            let (tw, th) = (
                ((w as f64 * k).round() as u32).max(1),
                ((h as f64 * k).round() as u32).max(1),
            );
            let px = wic_exact(p, tw, th)?;
            let alpha = px.chunks_exact(4).any(|b| b[3] != 255);
            Some((tw, th, px, alpha))
        })
        .collect();
    let n = thumbs.len();
    let alpha_n = thumbs.iter().filter(|t| t.3).count();
    println!(
        "\n{} thumbnails of {size}px ({alpha_n} with transparency)",
        n
    );
    println!(
        "  {:<16} {:>9} {:>10} {:>10}",
        "kept as", "avg KB", "store ms", "read ms"
    );
    type Enc = fn(u32, u32, &[u8]) -> Vec<u8>;
    type Dec = fn(&[u8], u32, u32) -> Option<Vec<u8>>;
    let ways: Vec<(&str, Enc, Dec)> = vec![
        (
            "raw BGRA",
            |_, _, px| px.to_vec(),
            |b, _, _| Some(b.to_vec()),
        ),
        (
            "raw + zstd 1",
            |_, _, px| zstd::bulk::compress(px, 1).unwrap(),
            |b, w, h| zstd::bulk::decompress(b, (w * h * 4) as usize).ok(),
        ),
        (
            "raw + zstd 3",
            |_, _, px| zstd::bulk::compress(px, 3).unwrap(),
            |b, w, h| zstd::bulk::decompress(b, (w * h * 4) as usize).ok(),
        ),
        (
            "QOI",
            |w, h, px| {
                let mut out = Vec::new();
                image::codecs::qoi::QoiEncoder::new(&mut out)
                    .write_image(&to_rgba(px), w, h, image::ExtendedColorType::Rgba8)
                    .unwrap();
                out
            },
            |b, _, _| {
                image::load_from_memory_with_format(b, image::ImageFormat::Qoi)
                    .ok()
                    .map(|i| i.to_rgba8().into_raw())
            },
        ),
        (
            "PNG fast",
            |w, h, px| {
                let mut out = Vec::new();
                image::codecs::png::PngEncoder::new_with_quality(
                    &mut out,
                    image::codecs::png::CompressionType::Fast,
                    image::codecs::png::FilterType::Adaptive,
                )
                .write_image(&to_rgba(px), w, h, image::ExtendedColorType::Rgba8)
                .unwrap();
                out
            },
            |b, _, _| {
                image::load_from_memory_with_format(b, image::ImageFormat::Png)
                    .ok()
                    .map(|i| i.to_rgba8().into_raw())
            },
        ),
        (
            "WebP lossless",
            |w, h, px| {
                let mut out = Vec::new();
                image::codecs::webp::WebPEncoder::new_lossless(&mut out)
                    .write_image(&to_rgba(px), w, h, image::ExtendedColorType::Rgba8)
                    .unwrap();
                out
            },
            |b, _, _| {
                image::load_from_memory_with_format(b, image::ImageFormat::WebP)
                    .ok()
                    .map(|i| i.to_rgba8().into_raw())
            },
        ),
        (
            "JPEG q85",
            |w, h, px| {
                let mut out = Vec::new();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
                    .write_image(&to_rgb(px), w, h, image::ExtendedColorType::Rgb8)
                    .unwrap();
                out
            },
            |b, _, _| {
                image::load_from_memory_with_format(b, image::ImageFormat::Jpeg)
                    .ok()
                    .map(|i| i.to_rgba8().into_raw())
            },
        ),
        (
            "JPEG q75",
            |w, h, px| {
                let mut out = Vec::new();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 75)
                    .write_image(&to_rgb(px), w, h, image::ExtendedColorType::Rgb8)
                    .unwrap();
                out
            },
            |b, _, _| {
                image::load_from_memory_with_format(b, image::ImageFormat::Jpeg)
                    .ok()
                    .map(|i| i.to_rgba8().into_raw())
            },
        ),
    ];
    for (name, enc, dec) in ways {
        let mut bytes = 0usize;
        let mut kept = Vec::new();
        let t = Instant::now();
        for (w, h, px, _) in &thumbs {
            let e = enc(*w, *h, px);
            bytes += e.len();
            kept.push(e);
        }
        let store = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
        let t = Instant::now();
        let mut ok = 0;
        for ((w, h, _, _), e) in thumbs.iter().zip(&kept) {
            ok += dec(e, *w, *h).is_some() as usize;
        }
        let read = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
        println!(
            "  {:<16} {:>9.1} {:>10.2} {:>10.3}{}",
            name,
            bytes as f64 / n as f64 / 1024.0,
            store,
            read,
            if ok == n { "" } else { "  (failed some)" }
        );
    }
}

#[cfg(windows)]
fn to_rgba(px: &[u8]) -> Vec<u8> {
    px.chunks_exact(4)
        .flat_map(|b| [b[2], b[1], b[0], b[3]])
        .collect()
}

#[cfg(windows)]
fn to_rgb(px: &[u8]) -> Vec<u8> {
    px.chunks_exact(4)
        .flat_map(|b| [b[2], b[1], b[0]])
        .collect()
}

/// A picture's size as Windows' codec reads it.
#[cfg(windows)]
fn wic_size(p: &std::path::Path) -> Option<(u32, u32)> {
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::core::PCWSTR;
    let wz = p.as_os_str().encode_wide_z();
    unsafe {
        let f: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let dec = f
            .CreateDecoderFromFilename(
                PCWSTR(wz.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        Some((w, h))
    }
}

/// rustdecoder's first frame made a thumbnail on the GPU (converted, averaged down by mipmaps), only that read back. The
/// converter (its shaders compiled once) is kept per thread, as the app would keep one.
#[cfg(windows)]
fn video_gpu(p: &std::path::Path, size: u32) -> bool {
    use rustdecoder::present::{Colorimetry, Converter, Params, Source};
    thread_local! {
        static CONV: std::cell::RefCell<Option<(usize, Converter)>> = const { std::cell::RefCell::new(None) };
    }
    let t = std::time::Instant::now();
    let Ok(mut dec) = rustdecoder::VideoDecoder::open(p) else {
        return false;
    };
    let opened = t.elapsed().as_secs_f64() * 1000.0;
    let Ok(Some(frame)) = dec.next_frame() else {
        return false;
    };
    let decoded = t.elapsed().as_secs_f64() * 1000.0;
    let info = dec.info().clone();
    let params = Params {
        colour: Colorimetry::from_vui(&info.vui, info.width, info.height),
        rotation: info.rotation,
        flip: false,
    };
    let gpu = dec.gpu();
    let key = windows::core::Interface::as_raw(&gpu.device) as usize;
    let r = CONV.with(|c| {
        let mut c = c.borrow_mut();
        if c.as_ref().is_none_or(|(k, _)| *k != key) {
            *c = Converter::new(&gpu.device, &gpu.context)
                .ok()
                .map(|v| (key, v));
        }
        let conv = &mut c.as_mut()?.1;
        let made = t.elapsed().as_secs_f64() * 1000.0;
        let r = conv
            .thumbnail(&Source::from_frame(&frame), &params, size)
            .ok();
        Some((made, r))
    });
    let Some((made, Some((w, h, px)))) = r else {
        return false;
    };
    if std::env::var("PROBE_PHASES").is_ok() {
        eprintln!(
            "  video-gpu: open {opened:.1} ms, first frame {:.1} ms, converter {:.1} ms, thumbnail {:.1} ms ({w}x{h})",
            decoded - opened,
            made - decoded,
            t.elapsed().as_secs_f64() * 1000.0 - made
        );
    }
    if let Ok(dir) = std::env::var("PROBE_SAVE") {
        let rgb: Vec<u8> = px
            .chunks_exact(4)
            .flat_map(|b| [b[2], b[1], b[0]])
            .collect();
        let name = p.file_stem().unwrap().to_string_lossy().to_string();
        let _ =
            image::RgbImage::from_raw(w, h, rgb).map(|i| i.save(format!("{dir}/{name}-gpu.png")));
    }
    true
}

/// rustdecoder's first frame, read back from the GPU.
#[cfg(windows)]
fn video(p: &std::path::Path) -> bool {
    let t = std::time::Instant::now();
    let Ok(mut dec) = rustdecoder::VideoDecoder::open(p) else {
        return false;
    };
    let opened = t.elapsed().as_secs_f64() * 1000.0;
    let Ok(Some(frame)) = dec.next_frame() else {
        return false;
    };
    let decoded = t.elapsed().as_secs_f64() * 1000.0;
    let ok = dec.read_back(&frame).is_ok();
    if std::env::var("PROBE_PHASES").is_ok() {
        eprintln!(
            "  video: open {opened:.1} ms, first frame {:.1} ms, read back {:.1} ms",
            decoded - opened,
            t.elapsed().as_secs_f64() * 1000.0 - decoded
        );
    }
    ok
}

#[cfg(not(windows))]
fn main() {}
