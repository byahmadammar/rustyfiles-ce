//! Thumbnails on Linux (issue 2: `thumbs` was a stub, so no picture ever showed in the list or the preview).
//!
//! A thumbnail comes, fastest first, from:
//! 1. the freedesktop.org thumbnail cache (`~/.cache/thumbnails/{normal,large,x-large,xx-large}/<md5 of the URI>.png`), which
//!    every Linux file manager shares: a folder another program has shown already is there at once, and ours are there for them;
//! 2. our own decoders (`image`: PNG, JPEG, GIF, WebP, BMP, ICO, TIFF, QOI, with the EXIF orientation applied), written back to
//!    that cache;
//! 3. the system's thumbnailers (`<data dir>/thumbnailers/*.thumbnailer`: videos, PDF, office files, fonts, HEIF, whatever is
//!    installed), also written back.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::thumbs::Bgra;

// ---------------------------------------------------------------------------------------------------------------------
// Pictures
// ---------------------------------------------------------------------------------------------------------------------

pub const DECODABLE: &[&str] = &[
    "png", "jpg", "jpeg", "jpe", "jfif", "gif", "webp", "bmp", "ico", "tif", "tiff", "qoi",
];

pub fn decodable(path: &Path) -> bool {
    ext_of(path).is_some_and(|e| DECODABLE.contains(&e.as_str()))
}

fn ext_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

/// The picture, turned the way its EXIF says, as RGBA.
pub fn open_oriented(path: &Path) -> anyhow::Result<image::RgbaImage> {
    use image::ImageDecoder;
    let mut decoder = image::ImageReader::open(path)?
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    Ok(img.into_rgba8())
}

/// Fits within `max_side` (never made larger); a fast filter for big steps, a good one for the last.
pub fn fit(img: image::RgbaImage, max_side: u32) -> image::RgbaImage {
    let (w, h) = img.dimensions();
    let longest = w.max(h);
    if max_side == 0 || longest <= max_side {
        return img;
    }
    let scale = max_side as f64 / longest as f64;
    let (nw, nh) = (
        ((w as f64 * scale).round() as u32).max(1),
        ((h as f64 * scale).round() as u32).max(1),
    );
    // `thumbnail` is image's fast box-filter resize, made for exactly this
    image::imageops::thumbnail(&img, nw, nh)
}

pub fn to_bgra(img: &image::RgbaImage) -> Bgra {
    let mut data = img.as_raw().clone();
    for px in data.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Bgra {
        width: img.width(),
        height: img.height(),
        data,
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The freedesktop thumbnail cache
// ---------------------------------------------------------------------------------------------------------------------

/// `$XDG_CACHE_HOME/thumbnails`, or `~/.cache/thumbnails`.
fn cache_root() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .map(|c| c.join("thumbnails"))
}

/// The cache's size folder for a wanted size, and its pixel size.
fn bucket(size: u32) -> (&'static str, u32) {
    match size {
        0..=128 => ("normal", 128),
        129..=256 => ("large", 256),
        257..=512 => ("x-large", 512),
        _ => ("xx-large", 1024),
    }
}

fn md5_hex(s: &str) -> String {
    use md5::Digest;
    let d = md5::Md5::digest(s.as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn mtime_secs(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

fn cache_file(root: &Path, path: &Path, size: u32) -> Option<(PathBuf, String)> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let uri = uri_of(&abs);
    let (dir, _) = bucket(size);
    Some((root.join(dir).join(format!("{}.png", md5_hex(&uri))), uri))
}

/// A cached thumbnail that is still the file's (its Thumb::MTime is the file's modification time).
fn read_cached(root: &Path, path: &Path, size: u32) -> Option<image::RgbaImage> {
    let want = mtime_secs(path)?;
    // a bigger bucket serves a smaller size too (scaled down)
    let (_, px) = bucket(size);
    for s in [px, 256, 512, 1024].into_iter().filter(|s| *s >= px) {
        let (file, _) = cache_file(root, path, s)?;
        let Ok(f) = std::fs::File::open(&file) else {
            continue;
        };
        let decoder = png::Decoder::new(std::io::BufReader::new(f));
        let Ok(mut reader) = decoder.read_info() else {
            continue;
        };
        let mtime = reader
            .info()
            .uncompressed_latin1_text
            .iter()
            .find(|t| t.keyword == "Thumb::MTime")
            .and_then(|t| t.text.parse::<u64>().ok());
        if mtime != Some(want) {
            continue;
        }
        let Some(buf_size) = reader.output_buffer_size() else {
            continue;
        };
        let mut buf = vec![0; buf_size];
        let Ok(info) = reader.next_frame(&mut buf) else {
            continue;
        };
        buf.truncate(info.buffer_size());
        let rgba: Vec<u8> = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::Rgb => buf
                .chunks_exact(3)
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect(),
            png::ColorType::GrayscaleAlpha => buf
                .chunks_exact(2)
                .flat_map(|p| [p[0], p[0], p[0], p[1]])
                .collect(),
            png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
            _ => continue,
        };
        if info.bit_depth != png::BitDepth::Eight {
            continue;
        }
        return image::RgbaImage::from_raw(info.width, info.height, rgba);
    }
    None
}

/// Writes the thumbnail the way the spec asks (a temporary file renamed over, mode 0600, with its URI and mtime).
fn write_cached(root: &Path, path: &Path, size: u32, img: &image::RgbaImage) {
    let (Some((file, uri)), Some(mtime)) = (cache_file(root, path, size), mtime_secs(path)) else {
        return;
    };
    // the cache's own folder holds nothing worth a thumbnail of a thumbnail
    if path.starts_with(root) {
        return;
    }
    let Some(dir) = file.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        file.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let ok = (|| -> anyhow::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        let mut enc = png::Encoder::new(std::io::BufWriter::new(f), img.width(), img.height());
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.add_text_chunk("Thumb::URI".into(), uri.clone())?;
        enc.add_text_chunk("Thumb::MTime".into(), mtime.to_string())?;
        enc.add_text_chunk("Software".into(), "rustyfiles".into())?;
        let mut w = enc.write_header()?;
        w.write_image_data(img.as_raw())?;
        w.finish()?;
        Ok(())
    })()
    .is_ok();
    if ok {
        let _ = std::fs::rename(&tmp, &file);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// System thumbnailers
// ---------------------------------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------------------------------
// System thumbnailers
// ---------------------------------------------------------------------------------------------------------------------

/// A folder only this user can enter, for the thumbnailers' output: a name in the shared temp folder could be taken over first
/// (a link put there by another user) and a thumbnailer would then write through it.
fn private_dir() -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("rf-thumbs-{}", unsafe { libc::getuid() }));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let m = std::fs::symlink_metadata(&dir).ok()?;
    (m.is_dir() && m.uid() == unsafe { libc::getuid() } && m.mode() & 0o077 == 0).then_some(dir)
}

struct Thumbnailer {
    exec: String,
    mimes: Vec<String>,
}

fn data_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(d) = dirs::data_dir() {
        v.push(d);
    }
    let sys =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    v.extend(sys.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
    v
}

fn thumbnailers() -> &'static [Thumbnailer] {
    static T: std::sync::OnceLock<Vec<Thumbnailer>> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut out = Vec::new();
        for d in data_dirs() {
            let Ok(rd) = std::fs::read_dir(d.join("thumbnailers")) else {
                continue;
            };
            for e in rd.flatten() {
                let Ok(text) = std::fs::read_to_string(e.path()) else {
                    continue;
                };
                let (mut exec, mut mimes) = (String::new(), Vec::new());
                for line in text.lines() {
                    if let Some(v) = line.strip_prefix("Exec=") {
                        exec = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("MimeType=") {
                        mimes = v
                            .split(';')
                            .filter(|m| !m.is_empty())
                            .map(str::to_string)
                            .collect();
                    }
                }
                if !exec.is_empty() && !mimes.is_empty() {
                    out.push(Thumbnailer { exec, mimes });
                }
            }
        }
        out
    })
}

/// Extension to MIME type, from the shared MIME database's glob list (read once).
pub fn mime_of(path: &Path) -> Option<&'static str> {
    static GLOBS: std::sync::OnceLock<std::collections::HashMap<String, String>> =
        std::sync::OnceLock::new();
    let map = GLOBS.get_or_init(|| {
        let mut m = std::collections::HashMap::new();
        for d in data_dirs().into_iter().rev() {
            let Ok(text) = std::fs::read_to_string(d.join("mime/globs2")) else {
                continue;
            };
            for line in text.lines().filter(|l| !l.starts_with('#')) {
                let mut parts = line.splitn(3, ':');
                let (_, mime, glob) = (parts.next(), parts.next(), parts.next());
                if let (Some(mime), Some(glob)) = (mime, glob) {
                    if let Some(ext) = glob.split(':').next().and_then(|g| g.strip_prefix("*.")) {
                        if !ext.contains(['*', '[', '?']) {
                            m.entry(ext.to_ascii_lowercase())
                                .or_insert_with(|| mime.to_string());
                        }
                    }
                }
            }
        }
        m
    });
    map.get(&ext_of(path)?).map(String::as_str)
}

pub fn has_system_thumbnailer(path: &Path) -> bool {
    mime_of(path).is_some_and(|m| {
        thumbnailers()
            .iter()
            .any(|t| t.mimes.iter().any(|x| x == m))
    })
}

fn run_thumbnailer(path: &Path, px: u32) -> Option<image::RgbaImage> {
    let mime = mime_of(path)?;
    let t = thumbnailers()
        .iter()
        .find(|t| t.mimes.iter().any(|x| x == mime))?;
    let out = private_dir()?.join(format!("{}-{:x}.png", std::process::id(), {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut h);
        h.finish()
    }));
    let uri = uri_of(path);
    let args: Vec<String> = split_args(&t.exec)
        .into_iter()
        .map(|a| {
            a.replace("%i", &path.to_string_lossy())
                .replace("%u", &uri)
                .replace("%o", &out.to_string_lossy())
                .replace("%s", &px.to_string())
                .replace("%%", "%")
        })
        .collect();
    let (prog, rest) = args.split_first()?;
    let mut child = Command::new(prog)
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // a thumbnailer that hangs (a broken file) is given up on: the worker is not held for longer
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(15))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&out);
                return None;
            }
        }
    }
    let img = image::open(&out).ok().map(|i| i.into_rgba8());
    let _ = std::fs::remove_file(&out);
    img
}

// ---------------------------------------------------------------------------------------------------------------------
// URIs and command lines
// ---------------------------------------------------------------------------------------------------------------------

/// `file://` URI of a path, escaped as GLib does (`g_filename_to_uri`): the thumbnail cache is keyed by the md5 of this exact
/// text, so a different escape would miss the thumbnails other programs made.
fn uri_of(p: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut s = String::from("file://");
    for &b in p.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~!$&'()*+,;=:@".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// A thumbnailer's `Exec=` line split into words, with its quotes.
pub(crate) fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for ch in s.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(ch);
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------------
// The thumbnail of a file
// ---------------------------------------------------------------------------------------------------------------------

/// The file's own picture at about `size` px (the longest side), or `None` when it has none we can make.
pub fn thumbnail(path: &Path, size: u32) -> Option<Bgra> {
    thumbnail_in(&cache_root()?, path, size)
}

fn thumbnail_in(root: &Path, path: &Path, size: u32) -> Option<Bgra> {
    let size = size.max(16);
    if let Some(img) = read_cached(root, path, size) {
        return Some(to_bgra(&fit(img, size)));
    }
    let (_, px) = bucket(size);
    let made = if decodable(path) {
        open_oriented(path).ok().map(|i| fit(i, px))
    } else if has_system_thumbnailer(path) {
        run_thumbnailer(path, px)
            .map(|i| fit(i, px))
            .filter(|i| i.width() > 0)
    } else {
        None
    }?;
    write_cached(root, path, size, &made);
    Some(to_bgra(&fit(made, size)))
}

/// Whether a file with this extension can get a thumbnail.
pub fn has_provider(ext: &str) -> bool {
    let p = Path::new("x").with_extension(ext);
    decodable(&p) || has_system_thumbnailer(&p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-thumbnails-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_thumbnail_is_made_then_read_back_from_the_cache() {
        let d = scratch("cache");
        let cache = d.join("cache");
        let p = d.join("pic.png");
        image::RgbaImage::from_fn(400, 200, |x, _| image::Rgba([(x % 256) as u8, 0, 0, 255]))
            .save(&p)
            .unwrap();
        let t = thumbnail_in(&cache, &p, 96).unwrap();
        assert_eq!((t.width, t.height, t.data.len()), (96, 48, 96 * 48 * 4));
        // written where the spec says, with its URI and the file's time
        let (file, uri) = cache_file(&cache, &p, 96).unwrap();
        assert!(file.starts_with(cache.join("normal")));
        let cached = read_cached(&cache, &p, 96).unwrap();
        assert_eq!(cached.dimensions(), (128, 64));
        assert!(uri.starts_with("file:///"));
        // the file changed: the cached one is not used any more
        let later = std::time::SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(read_cached(&cache, &p, 96).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn cache_names_follow_the_spec() {
        assert_eq!(bucket(96), ("normal", 128));
        assert_eq!(bucket(200), ("large", 256));
        assert_eq!(bucket(1000), ("xx-large", 1024));
        // the example of the thumbnail managing standard
        assert_eq!(
            md5_hex("file:///home/jens/photos/me.png"),
            "c6ee772d9e49320e97ec29a7eb5b1697"
        );
        assert_eq!(
            uri_of(Path::new("/tmp/a b/ç (1).txt")),
            "file:///tmp/a%20b/%C3%A7%20(1).txt"
        );
    }

    #[test]
    fn exec_lines_split_like_a_shell() {
        assert_eq!(
            split_args(r#"thumb -s %s "%i" '%o'"#),
            vec!["thumb", "-s", "%s", "%i", "%o"]
        );
    }
}
