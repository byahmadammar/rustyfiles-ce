//! Documents: the converter's family of word-processor and book files (the maintainer's "support everything" for documents, 2026-12-10).
//! Every source is read into one small model ([`Document`]: headings, paragraphs with bold / italic / code / links, lists, code
//! blocks, quotes, tables, rules and pictures) and every target is written from it, so a new pair costs one reader or one writer:
//!
//! * TXT, Markdown, HTML → PDF, DOCX (our own PDF writer in `pdf.rs`, our own DOCX writer in `doc_write.rs`);
//! * DOCX, EPUB, ODT → TXT, Markdown, HTML.
//!
//! What a pair cannot keep is said, not hidden: [`Converted::notes`] lists it ("3 pictures were left out", "headers and footers are
//! not carried"), and the interface and the command line show those words beside the result. Page layout of a word-processor file
//! (columns, floating shapes, headers, footers, comments) is never claimed to be kept.

use std::path::{Path, PathBuf};

use anyhow::Context;

/// A text format of the document family, source or target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocFormat {
    Txt,
    Md,
    Html,
    Docx,
    Epub,
    Odt,
    Pdf,
}

impl DocFormat {
    /// The format of an extension (lower case, no dot), when it is one this family reads.
    pub fn source_of_ext(ext: &str) -> Option<DocFormat> {
        match ext {
            "txt" | "text" => Some(DocFormat::Txt),
            "md" | "markdown" => Some(DocFormat::Md),
            "html" | "htm" | "xhtml" => Some(DocFormat::Html),
            "docx" => Some(DocFormat::Docx),
            "epub" => Some(DocFormat::Epub),
            "odt" => Some(DocFormat::Odt),
            _ => None,
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            DocFormat::Txt => "txt",
            DocFormat::Md => "md",
            DocFormat::Html => "html",
            DocFormat::Docx => "docx",
            DocFormat::Epub => "epub",
            DocFormat::Odt => "odt",
            DocFormat::Pdf => "pdf",
        }
    }

    /// The name in the interface (the same in every language).
    pub fn label(self) -> &'static str {
        match self {
            DocFormat::Txt => "TXT",
            DocFormat::Md => "Markdown",
            DocFormat::Html => "HTML",
            DocFormat::Docx => "DOCX",
            DocFormat::Epub => "EPUB",
            DocFormat::Odt => "ODT",
            DocFormat::Pdf => "PDF",
        }
    }

    /// What a file of this format can be turned into by this family (TXT, Markdown and HTML into one another is `text.rs`'s).
    fn targets(self) -> &'static [DocFormat] {
        match self {
            DocFormat::Txt | DocFormat::Md | DocFormat::Html => &[DocFormat::Pdf, DocFormat::Docx],
            DocFormat::Docx | DocFormat::Epub => &[DocFormat::Txt, DocFormat::Md, DocFormat::Html],
            DocFormat::Odt => &[DocFormat::Txt, DocFormat::Md, DocFormat::Html],
            DocFormat::Pdf => &[],
        }
    }
}

/// The targets of this family for a selection of files with these extensions (lower case, no dot): the ones every file can be turned
/// into. Nothing when the selection is empty or one of the files is not read by this family.
pub fn document_targets<'a>(exts: impl IntoIterator<Item = &'a str>) -> Vec<DocFormat> {
    let mut common: Option<Vec<DocFormat>> = None;
    for ext in exts {
        let Some(f) = DocFormat::source_of_ext(ext) else {
            return Vec::new();
        };
        common = Some(match common {
            None => f.targets().to_vec(),
            Some(so_far) => so_far
                .into_iter()
                .filter(|t| f.targets().contains(t))
                .collect(),
        });
    }
    common.unwrap_or_default()
}

/// Whether a file with this extension is one only this family reads (a word-processor file or a book, not plain text).
pub fn is_document_source(ext: &str) -> bool {
    matches!(
        DocFormat::source_of_ext(ext),
        Some(DocFormat::Docx | DocFormat::Epub | DocFormat::Odt)
    )
}

/// A picture inside a document: PNG or JPEG bytes (anything else was turned into PNG when it was read).
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub data: Vec<u8>,
    /// `"png"` or `"jpg"`.
    pub ext: &'static str,
    pub width: u32,
    pub height: u32,
    pub alt: String,
}

/// A run of text with one look.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub link: Option<String>,
}

impl Span {
    pub fn plain(text: impl Into<String>) -> Span {
        Span {
            text: text.into(),
            ..Span::default()
        }
    }

    /// A hard line break inside a paragraph.
    pub fn line_break() -> Span {
        Span::plain("\n")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Heading(u8, Vec<Span>),
    Para(Vec<Span>),
    List {
        ordered: bool,
        start: u32,
        items: Vec<Vec<Block>>,
    },
    Code(String),
    Quote(Vec<Block>),
    /// Rows of cells of text; the first row is a header when `header`.
    Table {
        rows: Vec<Vec<Vec<Span>>>,
        header: bool,
    },
    Rule,
    Image(Image),
}

/// What a source was read into.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Document {
    pub title: String,
    pub blocks: Vec<Block>,
    /// What the reader could not keep (said once each, with counts).
    pub notes: Vec<String>,
}

/// The result of one file's conversion.
#[derive(Debug)]
pub struct Converted {
    pub files: Vec<PathBuf>,
    /// What was not kept, in words for the person; empty when everything was.
    pub notes: Vec<String>,
}

/// A source file larger than this is not read (it is read whole, and a word-processor file inflates).
pub const MAX_DOC_BYTES: u64 = 256 * 1024 * 1024;

/// Reads the file `source` (of the format its extension says) into a [`Document`].
pub fn read_document(source: &Path) -> anyhow::Result<Document> {
    let from = DocFormat::source_of_ext(&crate::ext_of(source)).ok_or_else(|| {
        anyhow::anyhow!("{} is not a document the converter takes", source.display())
    })?;
    let size = std::fs::metadata(source)
        .with_context(|| source.display().to_string())?
        .len();
    anyhow::ensure!(
        size <= MAX_DOC_BYTES,
        "the file is larger than {} MB",
        MAX_DOC_BYTES / 1024 / 1024
    );
    let title = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir = source.parent().unwrap_or_else(|| Path::new("."));
    let mut doc = match from {
        DocFormat::Txt => {
            crate::doc_read::plain(&crate::text::decode_text(&std::fs::read(source)?))
        }
        DocFormat::Md => crate::doc_read::markdown(
            &crate::text::decode_text(&std::fs::read(source)?),
            Some(dir),
        ),
        DocFormat::Html => crate::doc_read::html(
            &crate::text::decode_text(&std::fs::read(source)?),
            Some(dir),
        ),
        DocFormat::Docx => crate::doc_read::docx(&std::fs::read(source)?)?,
        DocFormat::Epub => crate::doc_read::epub(&std::fs::read(source)?)?,
        DocFormat::Odt => crate::doc_read::odt(&std::fs::read(source)?)?,
        DocFormat::Pdf => {
            anyhow::bail!("PDF is read by the system's own renderer, not as a document")
        }
    };
    if doc.title.is_empty() {
        doc.title = title;
    }
    Ok(doc)
}

/// Writes `doc` as format `to` into bytes. The notes the writer adds (what the target cannot hold) are appended to `notes`.
pub fn write_document(
    doc: &Document,
    to: DocFormat,
    notes: &mut Vec<String>,
) -> anyhow::Result<Vec<u8>> {
    match to {
        DocFormat::Txt => Ok(crate::doc_write::txt(doc, notes).into_bytes()),
        DocFormat::Md => Ok(crate::doc_write::markdown(doc, notes).into_bytes()),
        DocFormat::Html => Ok(crate::doc_write::html(doc).into_bytes()),
        DocFormat::Docx => crate::doc_write::docx(doc, notes),
        DocFormat::Pdf => {
            let fonts = crate::pdf::system_fonts().context("no font was found to write the PDF with (Segoe UI or Arial in the Windows fonts folder)")?;
            crate::pdf::document_pdf(doc, &fonts, notes)
        }
        DocFormat::Epub | DocFormat::Odt => {
            anyhow::bail!("{} cannot be written by the converter", to.label())
        }
    }
}

/// One document file converted: `source` read, written as `to` next to it under a free name. Gives the new file and what was not kept.
pub fn convert_document_file(source: &Path, to: DocFormat) -> anyhow::Result<Converted> {
    anyhow::ensure!(
        DocFormat::source_of_ext(&crate::ext_of(source)).is_some_and(|f| f.targets().contains(&to)),
        "{} cannot be turned into {}",
        source.display(),
        to.label()
    );
    // (the readers and writers walk the document recursively: a file made to be deeply nested must not overflow the stack of the
    // thread that runs the job, and a stack overflow cannot be caught, it ends the program. The walk gets a stack of its own, big
    // enough for the depth the readers allow, and a panic in it is this file's error)
    let from = source.to_path_buf();
    let (bytes, notes) = std::thread::Builder::new()
        .name("rf-convert-document".into())
        .stack_size(128 * 1024 * 1024)
        .spawn(move || -> anyhow::Result<(Vec<u8>, Vec<String>)> {
            let mut doc = read_document(&from)?;
            let mut notes = std::mem::take(&mut doc.notes);
            let bytes = write_document(&doc, to, &mut notes)?;
            Ok((bytes, notes))
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("the file could not be read"))??;
    let dir = source
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no folder", source.display()))?;
    let path = crate::write_new(dir, &crate::target_name(source, to.ext()), &bytes)?;
    Ok(Converted {
        files: vec![path],
        notes,
    })
}

/// The text of spans, as one string (breaks as line ends).
pub fn spans_text(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text.as_str()).collect()
}

/// The number-aware order a selection's pictures go into a PDF in: "img2" before "img10", case ignored.
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let a: Vec<char> = a.chars().flat_map(char::to_lowercase).collect();
    let b: Vec<char> = b.chars().flat_map(char::to_lowercase).collect();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let run = |v: &[char], from: usize| {
                v[from..].iter().take_while(|c| c.is_ascii_digit()).count()
            };
            let (la, lb) = (run(&a, i), run(&b, j));
            let na: String = a[i..i + la].iter().collect();
            let nb: String = b[j..j + lb].iter().collect();
            let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
            let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
            if ord != Ordering::Equal {
                return ord;
            }
            i += la;
            j += lb;
        } else {
            if a[i] != b[j] {
                return a[i].cmp(&b[j]);
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_follow_the_source_and_a_mixed_selection_gets_what_all_share() {
        assert_eq!(document_targets(["md"]), [DocFormat::Pdf, DocFormat::Docx]);
        assert_eq!(
            document_targets(["docx"]),
            [DocFormat::Txt, DocFormat::Md, DocFormat::Html]
        );
        assert_eq!(
            document_targets(["epub", "docx"]),
            [DocFormat::Txt, DocFormat::Md, DocFormat::Html]
        );
        assert_eq!(
            document_targets(["odt", "epub"]),
            [DocFormat::Txt, DocFormat::Md, DocFormat::Html]
        );
        assert!(
            document_targets(["md", "docx"]).is_empty(),
            "nothing both can become"
        );
        assert!(document_targets(["md", "png"]).is_empty());
        assert!(document_targets(Vec::<&str>::new()).is_empty());
    }

    #[test]
    fn natural_order_puts_2_before_10() {
        let mut v = vec!["img10.png", "Img2.png", "img1.png", "img02b.png"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["img1.png", "Img2.png", "img02b.png", "img10.png"]);
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-convert-doc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(w, h, image::Rgba([10, 120, 200, 255]))
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn a_file_is_converted_beside_itself_with_its_picture_and_never_over_another() {
        let dir = tmp("file");
        std::fs::write(dir.join("pic.png"), png(30, 20)).unwrap();
        std::fs::write(
            dir.join("doc.md"),
            "# T

text ![a picture](pic.png) and ![web](https://example.com/x.png)
",
        )
        .unwrap();
        let made = convert_document_file(&dir.join("doc.md"), DocFormat::Docx).unwrap();
        assert_eq!(made.files, [dir.join("doc.docx")]);
        assert_eq!(
            made.notes,
            ["1 picture(s) that live on the web were not downloaded"]
        );
        let back = crate::doc_read::docx(&std::fs::read(&made.files[0]).unwrap()).unwrap();
        assert!(back.blocks.iter().any(|b| matches!(b, Block::Image(i) if i.width == 30 && i.height == 20 && i.alt == "a picture")));
        // a second run keeps the first result
        let again = convert_document_file(&dir.join("doc.md"), DocFormat::Docx).unwrap();
        assert_eq!(again.files, [dir.join("doc (2).docx")]);
        // a pair that is not offered is an error, and nothing is written for it
        assert!(convert_document_file(&dir.join("doc.md"), DocFormat::Epub).is_err());
        assert!(convert_document_file(&dir.join("doc.docx"), DocFormat::Pdf).is_err());
        if crate::pdf::system_fonts().is_some() {
            let pdf = convert_document_file(&dir.join("doc.md"), DocFormat::Pdf).unwrap();
            assert!(
                std::fs::read(&pdf.files[0])
                    .unwrap()
                    .starts_with(b"%PDF-1.5")
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file of thousands of nested quotes or elements used to overflow the stack (which ends the whole program, uncatchable): it is
    /// read to a bounded depth and says so.
    #[test]
    fn a_file_nested_thousands_deep_is_converted_not_a_crash() {
        let dir = tmp("deep");
        std::fs::write(
            dir.join("q.md"),
            format!(
                "{}deep
",
                "> ".repeat(5000)
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("d.html"),
            format!("{}deep{}", "<div>".repeat(20000), "</div>".repeat(20000)),
        )
        .unwrap();
        let q = convert_document_file(&dir.join("q.md"), DocFormat::Docx).unwrap();
        assert!(
            q.notes.iter().any(|n| n.contains("nesting deeper")),
            "{:?}",
            q.notes
        );
        let d = convert_document_file(&dir.join("d.html"), DocFormat::Docx).unwrap();
        assert!(d.files[0].exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_epub_is_read_in_spine_order_with_its_picture_and_a_protected_one_is_refused() {
        use std::io::Write;
        let build = |encryption: Option<&str>| {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let o = zip::write::SimpleFileOptions::default();
            let mut put = |n: &str, d: &[u8]| {
                z.start_file(n, o).unwrap();
                z.write_all(d).unwrap();
            };
            put("META-INF/container.xml", b"<container xmlns=\"urn:oasis:names:tc:opendocument:xmlns:container\"><rootfiles><rootfile full-path=\"OPS/book.opf\"/></rootfiles></container>");
            put("OPS/book.opf", b"<package xmlns=\"http://www.idpf.org/2007/opf\"><metadata xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><dc:title>Book</dc:title></metadata><manifest><item id=\"b\" href=\"b.xhtml\" media-type=\"application/xhtml+xml\"/><item id=\"a\" href=\"a.xhtml\" media-type=\"application/xhtml+xml\"/></manifest><spine><itemref idref=\"a\"/><itemref idref=\"b\"/></spine></package>");
            put("OPS/a.xhtml", b"<html><body><h1>One</h1><p>first <img src=\"img/p%201.png\" alt=\"pic\"/></p></body></html>");
            put("OPS/b.xhtml", b"<html><body><p>second</p></body></html>");
            put("OPS/img/p 1.png", &png(8, 4));
            if let Some(e) = encryption {
                put("META-INF/encryption.xml", e.as_bytes());
            }
            z.finish().unwrap().into_inner()
        };
        let d = crate::doc_read::epub(&build(None)).unwrap();
        assert_eq!(d.title, "Book");
        assert!(matches!(&d.blocks[0], Block::Heading(1, s) if spans_text(s) == "One"));
        assert!(matches!(&d.blocks[2], Block::Image(i) if i.width == 8));
        assert!(matches!(d.blocks.last(), Some(Block::Para(s)) if spans_text(s) == "second"));
        let fonts_only = "<encryption xmlns=\"urn:oasis:names:tc:opendocument:xmlns:container\"><EncryptedData xmlns=\"http://www.w3.org/2001/04/xmlenc#\"><EncryptionMethod Algorithm=\"http://www.idpf.org/2008/embedding\"/></EncryptedData></encryption>";
        assert!(
            crate::doc_read::epub(&build(Some(fonts_only))).is_ok(),
            "scrambled fonts are no protection"
        );
        let drm = fonts_only.replace(
            "http://www.idpf.org/2008/embedding",
            "http://www.w3.org/2001/04/xmlenc#aes128-cbc",
        );
        let e = crate::doc_read::epub(&build(Some(&drm))).unwrap_err();
        assert!(format!("{e:#}").contains("protected"), "{e:#}");
    }
}
