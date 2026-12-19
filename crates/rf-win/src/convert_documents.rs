//! The document family's work that needs Windows: pictures into a PDF (decoded here, written by `rf_convert::PicturePdf`) and the
//! pages of a PDF into pictures (rendered by Windows' own PDF engine, `look::pdf`, then written by `rf_convert`). Nothing is ever
//! replaced (`rf_convert::write_new`). The rest of the family (Markdown, HTML, TXT, DOCX, EPUB, ODT) is pure and lives in `rf_convert`.
//!
//! Runs on a worker thread: decoding and WinRT calls block.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rf_convert::{Picture, PictureFormat, PictureOptions};

use crate::convert::Outcome;

/// Pictures a PDF keeps pixel for pixel: the formats that are lossless themselves. A photograph (JPEG, HEIC, AVIF, WebP, RAW…) is
/// stored as a JPEG of the quality asked for, as a viewer's "print to PDF" does, so a hundred photographs do not make a gigabyte.
fn kept_lossless(ext: &str) -> bool {
    !(matches!(
        ext,
        "jpg" | "jpeg" | "jpe" | "jfif" | "webp" | "heic" | "heif" | "avif" | "jxl"
    ) || rf_convert::is_camera_raw(ext))
}

/// One picture decoded, upright, as 8-bit RGBA.
fn decode_rgba(source: &Path) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    crate::shell::ensure_com();
    let decoded = if rf_convert::is_camera_raw(&rf_convert::ext_of(source)) {
        crate::look::decode::decode_raw_whole(source)?
    } else {
        crate::look::decode::decode_whole(source)?
    };
    let (frame, _) = decoded
        .frames
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("the picture has no frame"))?;
    let mut rgba = frame.data;
    // (the decoders here give BGRA)
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Ok((frame.width, frame.height, rgba))
}

/// What became of a set of pictures written into one PDF.
pub struct PdfMade {
    pub path: PathBuf,
    /// Pictures that could not be read and are not in the PDF, with why.
    pub skipped: Vec<(PathBuf, String)>,
    /// Pictures in the PDF.
    pub pages: usize,
}

/// `sources` (in the name order of the selection) written as the pages of ONE PDF next to the first picture's folder, named after
/// that folder (or the one picture). A picture that cannot be read is skipped and said in `skipped`; the PDF is made of the others.
/// `None` when cancelled before anything was written.
pub fn pictures_to_pdf(
    sources: &[PathBuf],
    options: &PictureOptions,
    cancel: &AtomicBool,
    progress: &(dyn Fn(u32, u32, &str) + Sync),
) -> anyhow::Result<Option<PdfMade>> {
    let mut ordered: Vec<&PathBuf> = sources.iter().collect();
    ordered.sort_by(|a, b| {
        rf_convert::natural_cmp(
            &a.file_name().unwrap_or_default().to_string_lossy(),
            &b.file_name().unwrap_or_default().to_string_lossy(),
        )
    });
    let first = ordered
        .first()
        .ok_or_else(|| anyhow::anyhow!("no pictures given"))?;
    let dir = first
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no folder", first.display()))?;
    let total = ordered.len() as u32;
    let mut pdf = rf_convert::PicturePdf::new();
    let mut skipped = Vec::new();
    for (i, source) in ordered.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let lossless = kept_lossless(&rf_convert::ext_of(source));
        // (a decoder that panics ends this picture; see `convert::pictures` for why that is all that can be done in the process)
        let added = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (w, h, rgba) = decode_rgba(source)?;
            // a see-through photograph is flattened by the JPEG path itself; a huge lossless one would make a huge file
            let lossless = lossless && (w as u64 * h as u64) <= 24_000_000;
            pdf.add(&rgba, w, h, lossless, options.quality)
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("the file could not be read as a picture")));
        if let Err(e) = added {
            skipped.push(((*source).clone(), format!("{e:#}")));
        }
        progress(i as u32 + 1, total, &name);
    }
    anyhow::ensure!(
        !pdf.is_empty(),
        "none of the pictures could be read{}",
        skipped
            .first()
            .map(|(_, why)| format!(" ({why})"))
            .unwrap_or_default()
    );
    let pages = pdf.len();
    // the name: the one picture's, else the folder's
    let stem = if sources.len() == 1 {
        first.file_stem().map(|s| s.to_string_lossy().into_owned())
    } else {
        dir.file_name().map(|s| s.to_string_lossy().into_owned())
    }
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| {
        first
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "pictures".into())
    });
    let bytes = pdf.finish(&stem);
    let path = rf_convert::write_new(dir, &format!("{stem}.pdf"), &bytes)?;
    Ok(Some(PdfMade {
        path,
        skipped,
        pages,
    }))
}

/// Each picture of `sources` as a PDF of its own next to it.
pub fn pictures_to_pdfs(
    sources: &[PathBuf],
    options: &PictureOptions,
    cancel: &AtomicBool,
    progress: &(dyn Fn(u32, u32, &str) + Sync),
) -> Vec<Outcome> {
    let total = sources.len() as u32;
    let mut out = Vec::new();
    for (i, source) in sources.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pictures_to_pdf(std::slice::from_ref(source), options, cancel, &|_, _, _| {})
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("the file could not be read as a picture")))
        .and_then(|made| {
            made.map(|m| m.path)
                .ok_or_else(|| anyhow::anyhow!("cancelled"))
        });
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.push(Outcome {
            source: source.clone(),
            result,
        });
        progress(i as u32 + 1, total, &name);
    }
    out
}

/// The most pixels wide a page is rendered, whatever the dots an inch asked for (Windows' engine's own limit is the same).
const MAX_PAGE_WIDTH: u32 = crate::look::pdf::MAX_WIDTH;

/// What became of one PDF turned into pictures.
pub struct PagesOutcome {
    pub source: PathBuf,
    /// The pictures, one a page, or why there are none.
    pub result: anyhow::Result<Vec<PathBuf>>,
}

/// The pages of each PDF of `sources` as pictures of `format`, one file a page, next to the PDF (`name-01.png`, `name-02.png`…).
/// `dpi` is the resolution the pages are drawn at (150 reads well on screen and in print); `options.max_side` can make them smaller
/// still. A PDF with a password, or one Windows cannot open, is an error for that file; the others go on.
pub fn pdf_pages(
    sources: &[PathBuf],
    format: PictureFormat,
    options: &PictureOptions,
    dpi: u32,
    cancel: &AtomicBool,
    progress: &(dyn Fn(u32, u32, &str) + Sync),
) -> Vec<PagesOutcome> {
    crate::shell::ensure_com();
    // open every PDF first: the work is told in pages, and a file that cannot be opened is said at once
    let mut opened: Vec<(PathBuf, anyhow::Result<crate::look::pdf::Pdf>)> = sources
        .iter()
        .map(|s| (s.clone(), crate::look::pdf::Pdf::open(s, None)))
        .collect();
    let total: u32 = opened
        .iter()
        .map(|(_, p)| p.as_ref().map_or(0, |p| p.page_count()))
        .sum::<u32>()
        .max(1);
    let mut done = 0u32;
    let mut out = Vec::new();
    for (source, pdf) in opened.drain(..) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let result = pdf.and_then(|pdf| {
            let count = pdf.page_count();
            anyhow::ensure!(count > 0, "the PDF has no pages");
            let dir = source
                .parent()
                .ok_or_else(|| anyhow::anyhow!("{} has no folder", source.display()))?;
            let stem = source
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "page".into());
            let digits = count.to_string().len().max(2);
            let mut made = Vec::new();
            for i in 0..count {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let (w_dip, _) = pdf.page_size(i)?;
                let width = ((w_dip / 96.0 * dpi as f32).round() as u32).clamp(16, MAX_PAGE_WIDTH);
                let page = pdf.render(i, width)?;
                let mut rgba = page.data;
                for px in rgba.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
                let bytes = rf_convert::encode_picture(
                    Picture {
                        width: page.width,
                        height: page.height,
                        rgba: &rgba,
                    },
                    format,
                    options,
                )?;
                drop(rgba);
                made.push(rf_convert::write_new(
                    dir,
                    &format!("{stem}-{:0digits$}.{}", i + 1, format.ext()),
                    &bytes,
                )?);
                done += 1;
                progress(done, total, &name);
            }
            Ok(made)
        });
        out.push(PagesOutcome { source, result });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-convert-docs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn data(name: &str) -> PathBuf {
        std::env::var_os("RUSTYFILES_TEST_REPO_ROOT")
            .map(|r| PathBuf::from(r).join("crates/rf-win/tests/data").join(name))
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/data")
                    .join(name)
            })
    }

    /// A Markdown document written as a PDF by our own writer is drawn by Windows' engine: the title is there as dark pixels on white,
    /// and the PDF's text pages come out as one picture each.
    #[test]
    fn our_pdf_is_drawn_by_windows_and_split_into_page_pictures() {
        let dir = temp("pdf");
        let mut md = String::from("# Merhaba dünya ÇŞĞİ\n\n");
        for i in 0..60 {
            md.push_str(&format!(
                "Satır {i}: Pijamalı hasta yağız şoföre çabucak güvendi. **kalın** *eğik* `kod`\n\n"
            ));
        }
        let md_path = dir.join("rapor.md");
        std::fs::write(&md_path, md).unwrap();
        let made = rf_convert::convert_document_file(&md_path, rf_convert::DocFormat::Pdf).unwrap();
        let pdf_path = made.files[0].clone();
        assert_eq!(pdf_path, dir.join("rapor.pdf"));
        let pdf = crate::look::pdf::Pdf::open(&pdf_path, None).unwrap();
        assert!(pdf.page_count() >= 2, "{} pages", pdf.page_count());
        let img = pdf.render(0, 600).unwrap();
        let dark = img
            .data
            .chunks_exact(4)
            .filter(|p| p[0] < 100 && p[1] < 100 && p[2] < 100)
            .count();
        let white = img
            .data
            .chunks_exact(4)
            .filter(|p| p[0] > 240 && p[1] > 240 && p[2] > 240)
            .count();
        assert!(dark > 500, "text is drawn: {dark} dark pixels");
        assert!(white > img.data.len() / 4 / 2, "the page is mostly white");
        drop(pdf);
        let out = pdf_pages(
            &[pdf_path.clone()],
            PictureFormat::Png,
            &PictureOptions::default(),
            100,
            &AtomicBool::new(false),
            &|_, _, _| {},
        );
        let files = out[0].result.as_ref().unwrap();
        assert!(
            files.len() >= 2 && files[0] == dir.join("rapor-01.png"),
            "{files:?}"
        );
        let first = image::open(&files[0]).unwrap();
        assert_eq!(
            (first.width(), first.height()),
            (827, 1170),
            "A4 at 100 dpi"
        );
        // a PDF that is none is an error for it alone
        let bad = dir.join("bad.pdf");
        std::fs::write(&bad, b"%PDF-1.4 broken").unwrap();
        let out = pdf_pages(
            &[bad, pdf_path],
            PictureFormat::Jpeg,
            &PictureOptions::default(),
            72,
            &AtomicBool::new(false),
            &|_, _, _| {},
        );
        assert!(out[0].result.is_err() && out[1].result.is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pictures_become_one_pdf_in_name_order_or_one_each() {
        let dir = temp("pics");
        let mut files = Vec::new();
        for (from, to) in [
            ("look/a.png", "img10.png"),
            ("look/a.jpg", "img2.jpg"),
            ("look/a.gif", "img1.gif"),
        ] {
            let p = dir.join(to);
            std::fs::copy(data(from), &p).unwrap();
            files.push(p);
        }
        let broken = dir.join("img3.png");
        std::fs::write(&broken, b"not a picture").unwrap();
        files.push(broken.clone());
        let made = pictures_to_pdf(
            &files,
            &PictureOptions::default(),
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap()
        .unwrap();
        assert_eq!(made.pages, 3);
        assert_eq!(made.skipped.len(), 1);
        assert_eq!(made.skipped[0].0, broken);
        assert!(
            made.path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(".pdf")
        );
        let pdf = crate::look::pdf::Pdf::open(&made.path, None).unwrap();
        assert_eq!(pdf.page_count(), 3);
        let img = pdf.render(0, 200).unwrap();
        assert!(
            img.data.chunks_exact(4).any(|p| p[0] < 250 || p[1] < 250),
            "the picture is drawn"
        );
        drop(pdf);
        let each = pictures_to_pdfs(
            &files[..2],
            &PictureOptions::default(),
            &AtomicBool::new(false),
            &|_, _, _| {},
        );
        assert_eq!(each.len(), 2);
        assert_eq!(each[0].result.as_ref().unwrap(), &dir.join("img10.pdf"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
