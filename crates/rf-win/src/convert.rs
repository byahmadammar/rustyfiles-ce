//! The converter's work on this system: a picture file is decoded here (the image crate, then Windows' own codecs for HEIC, AVIF
//! and the like: `look::decode`) and written by `rf_convert` next to the original. Nothing is ever replaced, and the shell's
//! thumbnail is never taken for the picture (`decode_whole`).
//!
//! Many files run side by side on a few threads of their own: a decoded 24-megapixel photo is about 100 MB, and one thread a core
//! would ask for gigabytes at once.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use rayon::prelude::*;
use rf_convert::{Picture, PictureFormat, PictureOptions};

/// The source's EXIF note as the result is to carry it, when `options` ask for it and `format` holds one (JPEG, PNG, WebP).
fn exif_for(source: &Path, format: PictureFormat, options: &PictureOptions) -> Option<Vec<u8>> {
    if options.metadata == rf_convert::Metadata::Remove
        || !matches!(
            format,
            PictureFormat::Jpeg | PictureFormat::Png | PictureFormat::Webp
        )
    {
        return None;
    }
    rf_convert::read_exif(source).and_then(|raw| rf_convert::prepare_exif(&raw, options.metadata))
}

/// One picture: `source` decoded, written as `format` into the folder it is in. Gives the new file.
///
/// Three ways in, by what the source is: a 16-bit PNG or TIFF going to PNG or TIFF stays 16-bit (the decoders below give 8 bits); an
/// animation going to GIF, PNG or WebP keeps its frames; anything else is its first frame as 8-bit RGBA.
pub fn picture(
    source: &Path,
    format: PictureFormat,
    options: &PictureOptions,
) -> anyhow::Result<PathBuf> {
    crate::shell::ensure_com();
    let dir = source
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no folder", source.display()))?;
    let name = rf_convert::target_name(source, format.ext());
    let exif = exif_for(source, format, options);
    if matches!(format, PictureFormat::Png | PictureFormat::Tiff)
        && let Some(deep) = rf_convert::read_deep(source)
    {
        let bytes = rf_convert::encode_deep(&deep, format, options, exif.as_deref())?;
        drop(deep);
        return Ok(rf_convert::write_new(dir, &name, &bytes)?);
    }
    // a camera RAW file whole, through Windows' codec, never from the preview inside it
    let ext = rf_convert::ext_of(source);
    let decoded = if rf_convert::is_camera_raw(&ext) {
        crate::look::decode::decode_raw_whole(source)?
    } else if matches!(ext.as_str(), "svg" | "svgz") {
        // (a drawing has no size of its own in pixels: it is drawn at the size asked for, not made big and then small)
        crate::look::decode::decode_svg_whole(source, options.max_side.unwrap_or(u32::MAX))?
    } else {
        crate::look::decode::decode_whole(source)?
    };
    // (the decoders here give BGRA)
    let rgba_of = |mut data: Vec<u8>| {
        for px in data.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        data
    };
    let bytes = if decoded.frames.len() > 1
        && !options.first_frame_only
        && rf_convert::holds_animation(format)
    {
        let frames: Vec<rf_convert::Frame> = decoded
            .frames
            .into_iter()
            .map(|(f, delay_ms)| rf_convert::Frame {
                width: f.width,
                height: f.height,
                rgba: rgba_of(f.data),
                delay_ms,
            })
            .collect();
        rf_convert::encode_animation(&frames, format, options)?
    } else {
        let (frame, _) = decoded
            .frames
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("the picture has no frame"))?;
        let rgba = rgba_of(frame.data);
        rf_convert::encode_picture_with(
            Picture {
                width: frame.width,
                height: frame.height,
                rgba: &rgba,
            },
            format,
            options,
            exif.as_deref(),
        )?
    };
    Ok(rf_convert::write_new(dir, &name, &bytes)?)
}

/// What became of one file of a batch.
pub struct Outcome {
    pub source: PathBuf,
    /// The new file, or why there is none.
    pub result: anyhow::Result<PathBuf>,
}

/// How many pictures are worked on at once (see the top of this file).
fn workers() -> usize {
    (std::thread::available_parallelism().map_or(2, |n| n.get()) / 2).clamp(1, 6)
}

/// Converts `sources` to `format`, a few at a time. `progress(done, total, name)` is called from the workers as each file ends.
/// `cancel` stops the files not yet begun (one in work is finished: a half-written file is never left). The outcomes come in the
/// order of `sources`; a file that was not begun is not among them.
pub fn pictures(
    sources: &[PathBuf],
    format: PictureFormat,
    options: &PictureOptions,
    cancel: &AtomicBool,
    progress: &(dyn Fn(u32, u32, &str) + Sync),
) -> Vec<Outcome> {
    pictures_with(sources, cancel, progress, &|source| {
        picture(source, format, options)
    })
}

/// Run a picture batch with the caller's choice of how to convert each file.
pub fn pictures_with(
    sources: &[PathBuf],
    cancel: &AtomicBool,
    progress: &(dyn Fn(u32, u32, &str) + Sync),
    convert: &(dyn Fn(&Path) -> anyhow::Result<PathBuf> + Sync + std::panic::RefUnwindSafe),
) -> Vec<Outcome> {
    let total = sources.len() as u32;
    let done = AtomicU32::new(0);
    let run = || {
        sources
            .par_iter()
            .filter_map(|source| {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                // (a decoder that panics on a broken file ends this file, not the batch. Only where panics unwind: the released
                // build aborts on a panic, here as for every picture decoder in the app; the lasting answer is a helper process)
                let result = std::panic::catch_unwind(|| convert(source)).unwrap_or_else(|_| {
                    Err(anyhow::anyhow!("the file could not be read as a picture"))
                });
                let name = source
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                progress(done.fetch_add(1, Ordering::Relaxed) + 1, total, &name);
                Some(Outcome {
                    source: source.clone(),
                    result,
                })
            })
            .collect()
    };
    match rayon::ThreadPoolBuilder::new()
        .num_threads(workers().min(sources.len().max(1)))
        .thread_name(|i| format!("convert-{i}"))
        .build()
    {
        Ok(pool) => pool.install(run),
        // (no threads to be had: one after the other on this one)
        Err(_) => run(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(name: &str) -> PathBuf {
        std::env::var_os("RUSTYFILES_TEST_REPO_ROOT")
            .map(|r| PathBuf::from(r).join("crates/rf-win/tests/data").join(name))
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/data")
                    .join(name)
            })
    }

    /// A folder of this test's own with copies of the sample pictures.
    fn folder(name: &str, files: &[&str]) -> (PathBuf, Vec<PathBuf>) {
        let dir =
            std::env::temp_dir().join(format!("rf-convert-win-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let copies = files
            .iter()
            .map(|f| {
                let to = dir.join(Path::new(f).file_name().unwrap());
                std::fs::copy(data(f), &to).unwrap();
                to
            })
            .collect();
        (dir, copies)
    }

    #[test]
    fn a_picture_is_written_next_to_its_original_and_the_original_stays() {
        let (dir, files) = folder("one", &["look/a.jpg"]);
        let before = std::fs::read(&files[0]).unwrap();
        let out = picture(&files[0], PictureFormat::Png, &PictureOptions::default()).unwrap();
        assert_eq!(out, dir.join("a.png"));
        assert_eq!(
            std::fs::read(&files[0]).unwrap(),
            before,
            "the original is not touched"
        );
        let (a, b) = (image::open(&files[0]).unwrap(), image::open(&out).unwrap());
        assert_eq!(
            (a.width(), a.height()),
            (b.width(), b.height()),
            "the whole picture, not a thumbnail of it"
        );
        // a second run keeps the first result
        let again = picture(&files[0], PictureFormat::Png, &PictureOptions::default()).unwrap();
        assert_eq!(again, dir.join("a (2).png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_batch_reports_every_file_and_a_broken_one_does_not_stop_the_rest() {
        let (dir, mut files) = folder(
            "batch",
            &["look/a.png", "look/a.jpg", "look/a.webp", "look/a.gif"],
        );
        let broken = dir.join("broken.png");
        std::fs::write(&broken, b"this is no picture").unwrap();
        files.push(broken.clone());
        let calls = AtomicU32::new(0);
        let out = pictures(
            &files,
            PictureFormat::Jpeg,
            &PictureOptions::default(),
            &AtomicBool::new(false),
            &|done, total, _| {
                assert!(done >= 1 && done <= total && total == 5);
                calls.fetch_add(1, Ordering::Relaxed);
            },
        );
        assert_eq!(calls.load(Ordering::Relaxed), 5);
        assert_eq!(out.len(), 5);
        for o in &out {
            if o.source == broken {
                assert!(
                    o.result.is_err(),
                    "a file that is no picture is an error, not a small thumbnail"
                );
            } else {
                let made = o
                    .result
                    .as_ref()
                    .unwrap_or_else(|e| panic!("{}: {e:#}", o.source.display()));
                assert!(image::open(made).is_ok(), "{}", made.display());
            }
        }
        // a.jpg was a JPEG already: its copy got a number, the original stayed
        assert!(dir.join("a (2).jpg").is_file() || dir.join("a (3).jpg").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The result carries no EXIF, so a photo taken with the camera turned has to be written the way it is seen.
    #[test]
    fn a_photo_the_camera_marked_as_turned_is_written_upright() {
        let (dir, files) = folder("turned", &["look/rot6.jpg"]);
        let stored = image::open(&files[0]).unwrap();
        let out = picture(&files[0], PictureFormat::Png, &PictureOptions::default()).unwrap();
        let made = image::open(&out).unwrap();
        assert_ne!(
            stored.width(),
            stored.height(),
            "the sample has to be oblong for this to say anything"
        );
        assert_eq!(
            (made.width(), made.height()),
            (stored.height(), stored.width()),
            "orientation 6 is a quarter turn"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_animated_gif_keeps_its_frames_into_png_and_webp_and_gives_one_when_asked() {
        use image::AnimationDecoder;
        let (dir, files) = folder("anim", &["look/anim.gif"]);
        let count = |path: &Path, format: PictureFormat| -> usize {
            let bytes = std::fs::read(path).unwrap();
            match format {
                PictureFormat::Png => {
                    image::codecs::png::PngDecoder::new(std::io::Cursor::new(bytes))
                        .unwrap()
                        .apng()
                        .unwrap()
                        .into_frames()
                        .count()
                }
                _ => image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(bytes))
                    .unwrap()
                    .into_frames()
                    .count(),
            }
        };
        for format in [PictureFormat::Png, PictureFormat::Webp] {
            let out = picture(&files[0], format, &PictureOptions::default()).unwrap();
            assert_eq!(count(&out, format), 3, "{}", format.label());
        }
        let still = picture(
            &files[0],
            PictureFormat::Png,
            &PictureOptions {
                first_frame_only: true,
                ..Default::default()
            },
        )
        .unwrap();
        let d = image::codecs::png::PngDecoder::new(std::io::Cursor::new(
            std::fs::read(&still).unwrap(),
        ))
        .unwrap();
        assert!(d.is_apng().is_ok_and(|a| !a), "one frame, no animation");
        // into a format with no frames: the first one
        let jpg = picture(&files[0], PictureFormat::Jpeg, &PictureOptions::default()).unwrap();
        assert!(image::open(&jpg).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_svg_becomes_a_picture_and_the_new_formats_are_written() {
        let (dir, files) = folder("svg", &["look/a.svg", "look/a.png"]);
        let out = picture(&files[0], PictureFormat::Png, &PictureOptions::default()).unwrap();
        // (80 x 60 in the file; a small drawing is drawn at 1024 pixels, and at the size asked for when one is)
        assert_eq!(
            (
                image::open(&out).unwrap().width(),
                image::open(&out).unwrap().height()
            ),
            (1024, 768)
        );
        let small = picture(
            &files[0],
            PictureFormat::Png,
            &PictureOptions {
                max_side: Some(200),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(image::open(&small).unwrap().width(), 200);
        // (and bigger than the usual 1024 when that is what was asked for)
        let big = picture(
            &files[0],
            PictureFormat::Png,
            &PictureOptions {
                max_side: Some(2000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(image::open(&big).unwrap().width(), 2000);
        let avif = picture(
            &files[1],
            PictureFormat::Avif,
            &PictureOptions {
                quality: 60,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(&std::fs::read(&avif).unwrap()[4..8], b"ftyp");
        let lossy = picture(&files[1], PictureFormat::Webp, &PictureOptions::default()).unwrap();
        assert!(image::open(&lossy).is_ok());
        let ico = picture(&files[1], PictureFormat::Ico, &PictureOptions::default()).unwrap();
        assert!(
            u16::from_le_bytes(std::fs::read(&ico).unwrap()[4..6].try_into().unwrap()) >= 2,
            "several sizes inside"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The camera's notes: left out as before, or carried over upright (the sample is marked as turned a quarter).
    #[test]
    fn exif_is_carried_over_only_when_asked_and_never_with_the_old_turn() {
        let (dir, files) = folder("exif", &["look/rot6.jpg"]);
        let plain = picture(&files[0], PictureFormat::Jpeg, &PictureOptions::default()).unwrap();
        assert!(
            rf_convert::read_exif(&plain).is_none(),
            "nothing carried over unless asked"
        );
        let kept = picture(
            &files[0],
            PictureFormat::Jpeg,
            &PictureOptions {
                metadata: rf_convert::Metadata::Keep,
                ..Default::default()
            },
        )
        .unwrap();
        let note = rf_convert::read_exif(&kept).expect("the note is in the result");
        assert_eq!(
            rf_convert::prepare_exif(&note, rf_convert::Metadata::Keep).unwrap(),
            note,
            "the turn already says 'not turned'"
        );
        let (a, b) = (image::open(&files[0]).unwrap(), image::open(&kept).unwrap());
        assert_eq!(
            (b.width(), b.height()),
            (a.height(), a.width()),
            "written upright"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_16_bit_tiff_stays_16_bit_into_png() {
        let dir = std::env::temp_dir().join(format!("rf-convert-win-deep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (w, h) = (8u32, 6u32);
        let words: Vec<u16> = (0..w * h)
            .flat_map(|i| [i as u16 * 1000, 40_000 + i as u16, 7, 65_535])
            .collect();
        let tif = rf_convert::encode_deep(
            &rf_convert::Deep {
                width: w,
                height: h,
                rgba16: words.clone(),
            },
            PictureFormat::Tiff,
            &PictureOptions::default(),
            None,
        )
        .unwrap();
        std::fs::write(dir.join("deep.tif"), tif).unwrap();
        let out = picture(
            &dir.join("deep.tif"),
            PictureFormat::Png,
            &PictureOptions::default(),
        )
        .unwrap();
        assert_eq!(
            rf_convert::read_deep(&out).expect("16 bits still").rgba16,
            words
        );
        // into a format of 8 bits it is the usual picture
        let jpg = picture(
            &dir.join("deep.tif"),
            PictureFormat::Jpeg,
            &PictureOptions::default(),
        )
        .unwrap();
        assert_eq!(image::open(&jpg).unwrap().width(), w);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_batch_begins_nothing() {
        let (dir, files) = folder("cancel", &["look/a.png", "look/a.jpg"]);
        let out = pictures(
            &files,
            PictureFormat::Bmp,
            &PictureOptions::default(),
            &AtomicBool::new(true),
            &|_, _, _| panic!("nothing was to run"),
        );
        assert!(out.is_empty());
        assert!(!dir.join("a.bmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
