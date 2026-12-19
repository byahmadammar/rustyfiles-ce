//! The readers of the document family: plain text, Markdown, HTML, DOCX, EPUB and ODT into [`Document`] (see `doc.rs`). Pure Rust: the
//! ZIP containers are read with the `zip` crate, the XML with `roxmltree`, Markdown with `markdown`, and HTML with a small lenient
//! reader of our own (pages out in the world are not well-formed XML).
//!
//! A reader keeps what the model holds (see `Block`) and counts what it does not, into `Document::notes`.

use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use crate::doc::{Block, Document, Image, Span};
use crate::text::decode_entities;

/// The most one entry of a container is read as (a bomb of a file does not fill the memory).
const MAX_ENTRY: u64 = 256 * 1024 * 1024;
/// The most pixels a picture inside a document may have to be carried.
const MAX_PIXELS: u64 = 60_000_000;

// ---------------------------------------------------------------------------------------------------------------------------
// shared helpers
// ---------------------------------------------------------------------------------------------------------------------------

/// What was not kept, counted, and put into words at the end.
#[derive(Default)]
struct Lost {
    pictures: usize,
    remote_pictures: usize,
    footnotes: bool,
    other: Vec<String>,
}

impl Lost {
    fn into_notes(self) -> Vec<String> {
        let mut v = Vec::new();
        if self.pictures > 0 {
            v.push(format!(
                "{} picture(s) could not be read and were left out",
                self.pictures
            ));
        }
        if self.remote_pictures > 0 {
            v.push(format!(
                "{} picture(s) that live on the web were not downloaded",
                self.remote_pictures
            ));
        }
        if self.footnotes {
            v.push("footnotes and endnotes are not carried".to_string());
        }
        for o in self.other {
            if !v.contains(&o) {
                v.push(o);
            }
        }
        v
    }

    fn other(&mut self, s: &str) {
        if !self.other.iter().any(|o| o == s) {
            self.other.push(s.to_string());
        }
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\r' | b'\n' | b' ' => continue,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// The size of a JPEG and its number of colour components, from its first frame header.
pub(crate) fn jpeg_info(d: &[u8]) -> Option<(u32, u32, u8)> {
    if d.len() < 4 || d[0] != 0xFF || d[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 4 <= d.len() {
        if d[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = d[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 || marker == 0x00 {
            i += 2;
            continue;
        }
        let len = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let f = d.get(i + 4..i + 4 + 6)?;
            let (h, w, comps) = (
                u16::from_be_bytes([f[1], f[2]]) as u32,
                u16::from_be_bytes([f[3], f[4]]) as u32,
                f[5],
            );
            return Some((w, h, comps));
        }
        i += 2 + len;
    }
    None
}

/// A picture's bytes as an [`Image`] the writers carry: JPEG (three or one colour) and PNG as they are, anything else the `image`
/// crate reads is made PNG. `None` for what cannot be read or is huge.
pub(crate) fn image_from_bytes(bytes: Vec<u8>, alt: &str) -> Option<Image> {
    if let Some((w, h, comps)) = jpeg_info(&bytes) {
        if (comps == 1 || comps == 3) && w > 0 && h > 0 && (w as u64) * (h as u64) <= MAX_PIXELS {
            return Some(Image {
                data: bytes,
                ext: "jpg",
                width: w,
                height: h,
                alt: alt.to_string(),
            });
        }
    }
    let reader = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?;
    let is_png = reader.format() == Some(image::ImageFormat::Png);
    let (w, h) = reader.into_dimensions().ok()?;
    if w == 0 || h == 0 || (w as u64) * (h as u64) > MAX_PIXELS {
        return None;
    }
    if is_png {
        return Some(Image {
            data: bytes,
            ext: "png",
            width: w,
            height: h,
            alt: alt.to_string(),
        });
    }
    let img = image::load_from_memory(&bytes).ok()?;
    let mut png = Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png).ok()?;
    Some(Image {
        data: png.into_inner(),
        ext: "png",
        width: w,
        height: h,
        alt: alt.to_string(),
    })
}

/// Joins neighbouring spans that look the same, drops empty ones.
fn merge_spans(spans: Vec<Span>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for s in spans {
        if s.text.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(l)
                if l.bold == s.bold
                    && l.italic == s.italic
                    && l.code == s.code
                    && l.link == s.link
                    && l.text != "\n"
                    && s.text != "\n" =>
            {
                l.text.push_str(&s.text)
            }
            _ => out.push(s),
        }
    }
    out
}

/// A paragraph's spans with the white space the way a page shows it: runs of it one space, none at the ends or around a break.
fn tidy_spans(spans: Vec<Span>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for mut s in spans {
        if s.text == "\n" {
            if let Some(l) = out.last_mut() {
                let t = l.text.trim_end().to_string();
                l.text = t;
            }
            out.push(s);
            continue;
        }
        let prev_space = out
            .last()
            .is_none_or(|l| l.text.ends_with(' ') || l.text == "\n");
        if prev_space {
            s.text = s.text.trim_start().to_string();
        }
        out.push(s);
    }
    if let Some(l) = out.last_mut() {
        l.text = l.text.trim_end().to_string();
    }
    let mut out = merge_spans(out);
    // (a break at the very end or start says nothing)
    while out.last().is_some_and(|s| s.text == "\n") {
        out.pop();
    }
    while out.first().is_some_and(|s| s.text == "\n") {
        out.remove(0);
    }
    out
}

fn spans_blank(spans: &[Span]) -> bool {
    spans.iter().all(|s| s.text.trim().is_empty())
}

fn collapse_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() && c != '\u{a0}' {
            if !space {
                out.push(' ');
            }
            space = true;
        } else {
            out.push(c);
            space = false;
        }
    }
    out
}

/// A ZIP container held in memory.
type Zip = zip::ZipArchive<Cursor<Vec<u8>>>;

fn zip_read(zip: &mut Zip, name: &str) -> Option<Vec<u8>> {
    let f = zip.by_name(name).ok()?;
    let mut v = Vec::new();
    f.take(MAX_ENTRY).read_to_end(&mut v).ok()?;
    Some(v)
}

fn zip_text(zip: &mut Zip, name: &str) -> Option<String> {
    zip_read(zip, name).map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn open_zip(bytes: &[u8]) -> anyhow::Result<Zip> {
    zip::ZipArchive::new(Cursor::new(bytes.to_vec())).map_err(|_| {
        anyhow::anyhow!("the file is not a valid container (it may be damaged or protected)")
    })
}

fn xml(text: &str) -> anyhow::Result<roxmltree::Document<'_>> {
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    roxmltree::Document::parse_with_options(text, options)
        .map_err(|e| anyhow::anyhow!("the file's XML is damaged: {e}"))
}

/// An attribute by its local name (the prefix does not matter).
fn attr<'a>(n: roxmltree::Node<'a, '_>, name: &str) -> Option<&'a str> {
    n.attributes().find(|a| a.name() == name).map(|a| a.value())
}

fn is_el(n: roxmltree::Node<'_, '_>, name: &str) -> bool {
    n.is_element() && n.tag_name().name() == name
}

/// The path `rel` names, seen from the folder of `from_file` inside a container (`..` and `.` resolved, percent signs decoded).
fn resolve_in_zip(from_file: &str, rel: &str) -> String {
    let rel = rel.split('#').next().unwrap_or("");
    let rel = percent_decode(rel);
    let mut parts: Vec<&str> = if rel.starts_with('/') {
        Vec::new()
    } else {
        from_file.split('/').collect()
    };
    if !rel.starts_with('/') {
        parts.pop();
    }
    for p in rel.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    parts.join("/")
}

fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() && s.is_char_boundary(i + 1) && s.is_char_boundary(i + 3)
        {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------------------------------------------------------
// plain text
// ---------------------------------------------------------------------------------------------------------------------------

/// Plain text: paragraphs between empty lines, the line breaks inside one kept, tabs as four spaces.
pub fn plain(text: &str) -> Document {
    let text = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ");
    let mut blocks = Vec::new();
    for para in text.split("\n\n") {
        let mut lines: Vec<&str> = para.split('\n').collect();
        // (empty lines at the ends of a paragraph, from three in a row, say nothing)
        while lines.first().is_some_and(|x| x.trim().is_empty()) {
            lines.remove(0);
        }
        while lines.last().is_some_and(|x| x.trim().is_empty()) {
            lines.pop();
        }
        if lines.is_empty() {
            continue;
        }
        let mut spans = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                spans.push(Span::line_break());
            }
            spans.push(Span::plain(line.trim_end()));
        }
        blocks.push(Block::Para(spans));
    }
    Document {
        blocks,
        ..Document::default()
    }
}

// ---------------------------------------------------------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------------------------------------------------------

struct MdCx<'a> {
    base: Option<&'a Path>,
    lost: Lost,
    /// How deep `md_blocks` is inside quotes and lists (a file of thousands of nested `>` must not overflow the stack).
    depth: usize,
}

/// The deepest nesting of quotes / lists / HTML elements that is read; what is deeper is dropped (no real document goes near it).
const MAX_DEPTH: usize = 64;

/// Markdown as GitHub writes it. `base` is the folder relative picture paths are read from.
pub fn markdown(text: &str, base: Option<&Path>) -> Document {
    use markdown::mdast::Node;
    let text = text.replace("\r\n", "\n");
    let mut options = markdown::ParseOptions::gfm();
    options.constructs.frontmatter = true;
    let tree = markdown::to_mdast(&text, &options).unwrap_or_else(|_| {
        Node::Root(markdown::mdast::Root {
            children: Vec::new(),
            position: None,
        })
    });
    let mut cx = MdCx {
        base,
        lost: Lost::default(),
        depth: 0,
    };
    let mut blocks = Vec::new();
    md_blocks(
        tree.children().map(|c| c.as_slice()).unwrap_or(&[]),
        &mut blocks,
        &mut cx,
    );
    Document {
        blocks,
        notes: cx.lost.into_notes(),
        ..Document::default()
    }
}

fn md_blocks(nodes: &[markdown::mdast::Node], out: &mut Vec<Block>, cx: &mut MdCx) {
    if cx.depth >= MAX_DEPTH {
        cx.lost.other(&format!(
            "nesting deeper than {MAX_DEPTH} levels was left out"
        ));
        return;
    }
    cx.depth += 1;
    md_blocks_in(nodes, out, cx);
    cx.depth -= 1;
}

fn md_blocks_in(nodes: &[markdown::mdast::Node], out: &mut Vec<Block>, cx: &mut MdCx) {
    use markdown::mdast::Node;
    for node in nodes {
        match node {
            Node::Heading(h) => {
                let spans = md_inline(&h.children, &mut Style::default(), cx);
                out.push(Block::Heading(h.depth.clamp(1, 6), tidy_spans(spans)));
            }
            Node::Paragraph(p) => {
                // pictures are blocks of their own: the paragraph is cut at each
                let mut style = Style::default();
                let mut spans: Vec<Span> = Vec::new();
                for c in &p.children {
                    if let Node::Image(i) = c {
                        let before = tidy_spans(std::mem::take(&mut spans));
                        if !spans_blank(&before) {
                            out.push(Block::Para(before));
                        }
                        match load_picture(&i.url, &i.alt, cx.base, &mut cx.lost) {
                            Some(img) => out.push(Block::Image(img)),
                            None if !i.alt.is_empty() => {
                                spans.push(Span::plain(format!("[{}]", i.alt)))
                            }
                            None => {}
                        }
                    } else {
                        spans.extend(md_inline(std::slice::from_ref(c), &mut style, cx));
                    }
                }
                let spans = tidy_spans(spans);
                if !spans_blank(&spans) {
                    out.push(Block::Para(spans));
                }
            }
            Node::Code(c) => out.push(Block::Code(c.value.clone())),
            Node::Blockquote(b) => {
                let mut inner = Vec::new();
                md_blocks(&b.children, &mut inner, cx);
                out.push(Block::Quote(inner));
            }
            Node::List(l) => {
                let mut items = Vec::new();
                for item in &l.children {
                    let Node::ListItem(li) = item else { continue };
                    let mut inner = Vec::new();
                    md_blocks(&li.children, &mut inner, cx);
                    if let Some(done) = li.checked {
                        let mark = Span::plain(if done { "[x] " } else { "[ ] " });
                        match inner.first_mut() {
                            Some(Block::Para(spans)) => spans.insert(0, mark),
                            _ => inner.insert(0, Block::Para(vec![mark])),
                        }
                    }
                    items.push(inner);
                }
                out.push(Block::List {
                    ordered: l.ordered,
                    start: l.start.unwrap_or(1),
                    items,
                });
            }
            Node::Table(t) => {
                let mut rows = Vec::new();
                for row in &t.children {
                    let Node::TableRow(r) = row else { continue };
                    let cells = r
                        .children
                        .iter()
                        .map(|c| {
                            tidy_spans(md_inline(
                                c.children().map(|k| k.as_slice()).unwrap_or(&[]),
                                &mut Style::default(),
                                cx,
                            ))
                        })
                        .collect();
                    rows.push(cells);
                }
                out.push(Block::Table { rows, header: true });
            }
            Node::ThematicBreak(_) => out.push(Block::Rule),
            Node::Html(h) => {
                let doc = html_inner(&h.value, cx.base);
                cx.lost.other.extend(doc.notes);
                out.extend(doc.blocks);
            }
            Node::FootnoteDefinition(f) => {
                let mut inner = Vec::new();
                md_blocks(&f.children, &mut inner, cx);
                if let Some(Block::Para(spans)) = inner.first_mut() {
                    spans.insert(0, Span::plain(format!("[{}] ", f.identifier)));
                }
                out.extend(inner);
            }
            Node::Definition(_) | Node::Yaml(_) | Node::Toml(_) => {}
            other => {
                // (anything else holding blocks: read through)
                if let Some(kids) = other.children() {
                    md_blocks(kids, out, cx);
                }
            }
        }
    }
}

#[derive(Clone, Default)]
struct Style {
    bold: bool,
    italic: bool,
    code: bool,
    link: Option<String>,
}

impl Style {
    fn span(&self, text: &str) -> Span {
        Span {
            text: text.to_string(),
            bold: self.bold,
            italic: self.italic,
            code: self.code,
            link: self.link.clone(),
        }
    }
}

fn md_inline(nodes: &[markdown::mdast::Node], style: &mut Style, cx: &mut MdCx) -> Vec<Span> {
    use markdown::mdast::Node;
    let mut out = Vec::new();
    for node in nodes {
        match node {
            Node::Text(t) => out.push(style.span(&collapse_ws(&t.value))),
            Node::InlineCode(c) => out.push(
                Style {
                    code: true,
                    ..style.clone()
                }
                .span(&c.value),
            ),
            Node::InlineMath(m) => out.push(
                Style {
                    code: true,
                    ..style.clone()
                }
                .span(&m.value),
            ),
            Node::Break(_) => out.push(Span::line_break()),
            Node::Emphasis(e) => out.extend(md_inline(
                &e.children,
                &mut Style {
                    italic: true,
                    ..style.clone()
                },
                cx,
            )),
            Node::Strong(s) => out.extend(md_inline(
                &s.children,
                &mut Style {
                    bold: true,
                    ..style.clone()
                },
                cx,
            )),
            Node::Delete(d) => out.extend(md_inline(&d.children, &mut style.clone(), cx)),
            Node::Link(l) => {
                let link = (!l.url.is_empty()).then(|| l.url.clone());
                out.extend(md_inline(
                    &l.children,
                    &mut Style {
                        link,
                        ..style.clone()
                    },
                    cx,
                ));
            }
            Node::LinkReference(l) => out.extend(md_inline(&l.children, &mut style.clone(), cx)),
            Node::Image(i) => {
                if !i.alt.is_empty() {
                    out.push(style.span(&format!("[{}]", i.alt)));
                }
            }
            Node::ImageReference(i) => {
                if !i.alt.is_empty() {
                    out.push(style.span(&format!("[{}]", i.alt)));
                }
            }
            Node::FootnoteReference(f) => out.push(style.span(&format!("[{}]", f.identifier))),
            Node::Html(h) => {
                let v = h.value.trim().to_ascii_lowercase();
                let name: String = v
                    .trim_start_matches('<')
                    .trim_start_matches('/')
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .collect();
                let closing = v.starts_with("</");
                match name.as_str() {
                    "br" => out.push(Span::line_break()),
                    "b" | "strong" => style.bold = !closing,
                    "i" | "em" => style.italic = !closing,
                    "code" | "kbd" | "tt" => style.code = !closing,
                    _ => {}
                }
            }
            other => {
                if let Some(kids) = other.children() {
                    out.extend(md_inline(kids, style, cx));
                }
            }
        }
    }
    out
}

/// A picture named by `src` (a file next to the document, or a `data:` address), or `None` with the loss counted.
fn load_picture(src: &str, alt: &str, base: Option<&Path>, lost: &mut Lost) -> Option<Image> {
    let src = src.trim();
    let lower = src.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("data:") {
        let comma = rest.find(',')?;
        // (the original's case matters for base64: cut the same offsets)
        let payload = &src[5 + comma + 1..];
        let bytes = if rest[..comma].contains("base64") {
            base64_decode(payload)
        } else {
            None
        };
        let img = bytes.and_then(|b| image_from_bytes(b, alt));
        if img.is_none() {
            lost.pictures += 1;
        }
        return img;
    }
    if lower.starts_with("http:") || lower.starts_with("https:") || lower.starts_with("//") {
        lost.remote_pictures += 1;
        return None;
    }
    let Some(base) = base else {
        lost.pictures += 1;
        return None;
    };
    let rel = percent_decode(src.split(['#', '?']).next().unwrap_or(""));
    let rel = rel.trim_start_matches("file:///");
    let path: PathBuf = if Path::new(rel).is_absolute() {
        PathBuf::from(rel)
    } else {
        base.join(rel)
    };
    // (a picture is a file of a sane size)
    let ok = std::fs::metadata(&path)
        .map(|m| m.is_file() && m.len() <= 64 * 1024 * 1024)
        .unwrap_or(false);
    let img = if ok {
        std::fs::read(&path)
            .ok()
            .and_then(|b| image_from_bytes(b, alt))
    } else {
        None
    };
    if img.is_none() {
        lost.pictures += 1;
    }
    img
}

// ---------------------------------------------------------------------------------------------------------------------------
// HTML
// ---------------------------------------------------------------------------------------------------------------------------

enum Node {
    Text(String),
    El(El),
}

struct El {
    name: String,
    attrs: Vec<(String, String)>,
    kids: Vec<Node>,
}

impl El {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

const VOID: &[&str] = &[
    "br", "hr", "img", "meta", "link", "input", "col", "wbr", "source", "area", "base", "embed",
    "param", "track",
];

/// HTML text into a tree. Lenient: a missing end tag is made up where the page's own rules end an element (a new `<li>` ends the last,
/// a new block ends an open `<p>`), a stray end tag is ignored.
fn parse_html(html: &str) -> Vec<Node> {
    let mut stack: Vec<El> = Vec::new();
    let mut root: Vec<Node> = Vec::new();
    fn push(stack: &mut [El], root: &mut Vec<Node>, n: Node) {
        match stack.last_mut() {
            Some(e) => e.kids.push(n),
            None => root.push(n),
        }
    }
    fn close_top(stack: &mut Vec<El>, root: &mut Vec<Node>) {
        if let Some(e) = stack.pop() {
            push(stack, root, Node::El(e));
        }
    }
    let mut rest = html;
    while !rest.is_empty() {
        let Some(lt) = rest.find('<') else {
            push(&mut stack, &mut root, Node::Text(decode_entities(rest)));
            break;
        };
        if lt > 0 {
            push(
                &mut stack,
                &mut root,
                Node::Text(decode_entities(&rest[..lt])),
            );
        }
        rest = &rest[lt..];
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after.find("-->").map_or("", |e| &after[e + 3..]);
            continue;
        }
        if let Some(after) = rest.strip_prefix("<![CDATA[") {
            let end = after.find("]]>").unwrap_or(after.len());
            push(&mut stack, &mut root, Node::Text(after[..end].to_string()));
            rest = after.get(end + 3..).unwrap_or("");
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            rest = rest.find('>').map_or("", |e| &rest[e + 1..]);
            continue;
        }
        // a "<" that begins no tag is text
        let next = rest[1..].chars().next();
        if !next.is_some_and(|c| c.is_ascii_alphabetic() || c == '/') {
            push(&mut stack, &mut root, Node::Text("<".to_string()));
            rest = &rest[1..];
            continue;
        }
        // the end of the tag, outside quotes
        let bytes = rest.as_bytes();
        let (mut i, mut quote) = (1, 0u8);
        while i < bytes.len() {
            let b = bytes[i];
            if quote != 0 {
                if b == quote {
                    quote = 0;
                }
            } else if b == b'"' || b == b'\'' {
                quote = b;
            } else if b == b'>' {
                break;
            }
            i += 1;
        }
        let tag = &rest[1..i.min(rest.len())];
        rest = rest.get(i + 1..).unwrap_or("");
        let closing = tag.starts_with('/');
        let body = tag.trim_start_matches('/').trim_end_matches('/');
        let name_end = body.find(|c: char| c.is_whitespace()).unwrap_or(body.len());
        let name = body[..name_end].to_ascii_lowercase();
        let name = name.rsplit(':').next().unwrap_or("").to_string();
        if closing {
            if let Some(pos) = stack.iter().rposition(|e| e.name == name) {
                while stack.len() > pos {
                    close_top(&mut stack, &mut root);
                }
            }
            continue;
        }
        let self_closing = tag.ends_with('/');
        let attrs = parse_attrs(&body[name_end..]);
        // implied ends
        match name.as_str() {
            "li" => {
                if let Some(pos) = stack
                    .iter()
                    .rposition(|e| matches!(e.name.as_str(), "li" | "ul" | "ol"))
                {
                    if stack[pos].name == "li" {
                        while stack.len() > pos {
                            close_top(&mut stack, &mut root);
                        }
                    }
                }
            }
            "td" | "th" => {
                if let Some(pos) = stack
                    .iter()
                    .rposition(|e| matches!(e.name.as_str(), "td" | "th" | "tr" | "table"))
                {
                    if matches!(stack[pos].name.as_str(), "td" | "th") {
                        while stack.len() > pos {
                            close_top(&mut stack, &mut root);
                        }
                    }
                }
            }
            "tr" => {
                if let Some(pos) = stack
                    .iter()
                    .rposition(|e| matches!(e.name.as_str(), "tr" | "table"))
                {
                    if stack[pos].name == "tr" {
                        while stack.len() > pos {
                            close_top(&mut stack, &mut root);
                        }
                    }
                }
            }
            "p" | "div" | "ul" | "ol" | "table" | "pre" | "blockquote" | "h1" | "h2" | "h3"
            | "h4" | "h5" | "h6" | "hr" | "dl" | "section" | "article" => {
                if stack.last().is_some_and(|e| e.name == "p") {
                    close_top(&mut stack, &mut root);
                }
            }
            _ => {}
        }
        let el = El {
            name: name.clone(),
            attrs,
            kids: Vec::new(),
        };
        if VOID.contains(&name.as_str()) || self_closing {
            push(&mut stack, &mut root, Node::El(el));
            continue;
        }
        // raw text: the content up to the end tag is not markup
        if matches!(name.as_str(), "script" | "style") {
            let lower = rest.to_ascii_lowercase();
            let end = lower.find(&format!("</{name}")).unwrap_or(rest.len());
            rest = rest[end..].find('>').map_or("", |e| &rest[end + e + 1..]);
            push(&mut stack, &mut root, Node::El(el));
            continue;
        }
        // (an element nested deeper than anything real is dropped, its content read as part of its parent: the tree must stay shallow
        // for the recursive walks after it)
        if stack.len() >= MAX_DEPTH * 4 {
            continue;
        }
        stack.push(el);
    }
    while !stack.is_empty() {
        close_top(&mut stack, &mut root);
    }
    root
}

fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        if start == i {
            i += 1;
            continue;
        }
        let name = s[start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                i += 1;
                let vs = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                value = decode_entities(&s[vs..i]);
                i += 1;
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = decode_entities(&s[vs..i]);
            }
        }
        out.push((name.rsplit(':').next().unwrap_or("").to_string(), value));
    }
    out
}

/// Where a page's pictures come from: a folder, or the entries of a container (an EPUB).
enum Pictures<'a> {
    Folder(Option<&'a Path>),
    Zip { zip: &'a mut Zip, file: String },
}

struct HtmlCx<'a> {
    pictures: Pictures<'a>,
    lost: Lost,
}

impl HtmlCx<'_> {
    fn picture(&mut self, src: &str, alt: &str) -> Option<Image> {
        match &mut self.pictures {
            Pictures::Folder(base) => load_picture(src, alt, *base, &mut self.lost),
            Pictures::Zip { zip, file } => {
                let low = src.trim().to_ascii_lowercase();
                if low.starts_with("data:") {
                    return load_picture(src, alt, None, &mut self.lost);
                }
                if low.starts_with("http:") || low.starts_with("https:") {
                    self.lost.remote_pictures += 1;
                    return None;
                }
                let path = resolve_in_zip(file, src);
                let img = zip_read(zip, &path).and_then(|b| image_from_bytes(b, alt));
                if img.is_none() {
                    self.lost.pictures += 1;
                }
                img
            }
        }
    }
}

/// An HTML page (or fragment) read into blocks. `base` is the folder relative picture paths are read from.
pub fn html(text: &str, base: Option<&Path>) -> Document {
    html_inner(text, base)
}

fn html_inner(text: &str, base: Option<&Path>) -> Document {
    let tree = parse_html(text);
    let mut cx = HtmlCx {
        pictures: Pictures::Folder(base),
        lost: Lost::default(),
    };
    let mut blocks = Vec::new();
    html_blocks(&tree, &mut blocks, &Style::default(), false, &mut cx);
    let title = find_title(&tree).unwrap_or_default();
    Document {
        title,
        blocks,
        notes: cx.lost.into_notes(),
    }
}

fn find_title(nodes: &[Node]) -> Option<String> {
    for n in nodes {
        if let Node::El(e) = n {
            if e.name == "title" {
                let mut t = String::new();
                html_text(&e.kids, &mut t);
                let t = collapse_ws(t.trim());
                return (!t.is_empty()).then_some(t);
            }
            if let Some(t) = find_title(&e.kids) {
                return Some(t);
            }
        }
    }
    None
}

fn html_text(nodes: &[Node], out: &mut String) {
    for n in nodes {
        match n {
            Node::Text(t) => out.push_str(t),
            Node::El(e) => {
                if e.name == "br" {
                    out.push('\n');
                } else {
                    html_text(&e.kids, out);
                }
            }
        }
    }
}

const SKIP: &[&str] = &[
    "script", "style", "head", "noscript", "template", "svg", "title", "meta", "link", "nav",
    "button", "select", "textarea", "iframe", "object", "canvas", "audio", "video",
];
const INLINE: &[&str] = &[
    "a", "b", "strong", "i", "em", "u", "span", "code", "kbd", "samp", "tt", "small", "big",
    "font", "sub", "sup", "mark", "abbr", "cite", "q", "s", "strike", "del", "ins", "label",
    "time", "var", "bdi", "bdo", "data", "dfn",
];

/// Flushes the open paragraph's spans as a block.
fn flush(cur: &mut Vec<Span>, out: &mut Vec<Block>) {
    let spans = tidy_spans(std::mem::take(cur));
    if !spans_blank(&spans) {
        out.push(Block::Para(spans));
    }
}

/// The spans of blocks that must be one run of text (a heading, a table cell): paragraphs joined with a break.
fn flatten(blocks: Vec<Block>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    for b in blocks {
        let spans = match b {
            Block::Para(s) | Block::Heading(_, s) => s,
            Block::Code(c) => vec![Span {
                text: c,
                code: true,
                ..Span::default()
            }],
            Block::Quote(inner) => flatten(inner),
            Block::List { items, .. } => {
                let mut v = Vec::new();
                for item in items {
                    if !v.is_empty() {
                        v.push(Span::line_break());
                    }
                    v.push(Span::plain("- "));
                    v.extend(flatten(item));
                }
                v
            }
            Block::Table { rows, .. } => {
                let mut v = Vec::new();
                for row in rows {
                    if !v.is_empty() {
                        v.push(Span::line_break());
                    }
                    for (i, cell) in row.into_iter().enumerate() {
                        if i > 0 {
                            v.push(Span::plain(" | "));
                        }
                        v.extend(cell);
                    }
                }
                v
            }
            Block::Rule | Block::Image(_) => Vec::new(),
        };
        if spans.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(Span::line_break());
        }
        out.extend(spans);
    }
    out
}

fn html_blocks(nodes: &[Node], out: &mut Vec<Block>, style: &Style, pre: bool, cx: &mut HtmlCx) {
    let mut cur: Vec<Span> = Vec::new();
    html_run(nodes, out, &mut cur, style, pre, cx);
    flush(&mut cur, out);
}

fn html_run(
    nodes: &[Node],
    out: &mut Vec<Block>,
    cur: &mut Vec<Span>,
    style: &Style,
    pre: bool,
    cx: &mut HtmlCx,
) {
    for node in nodes {
        let e = match node {
            Node::Text(t) => {
                if pre {
                    cur.push(style.span(t));
                } else {
                    cur.push(style.span(&collapse_ws(t)));
                }
                continue;
            }
            Node::El(e) => e,
        };
        let name = e.name.as_str();
        if SKIP.contains(&name) {
            continue;
        }
        if INLINE.contains(&name) {
            let mut s = style.clone();
            match name {
                "b" | "strong" => s.bold = true,
                "i" | "em" | "cite" | "var" | "dfn" => s.italic = true,
                "code" | "kbd" | "samp" | "tt" => s.code = true,
                "a" => {
                    if let Some(h) = e.attr("href").filter(|h| {
                        !h.is_empty()
                            && !h.starts_with('#')
                            && !h.to_ascii_lowercase().starts_with("javascript:")
                    }) {
                        s.link = Some(h.to_string());
                    }
                }
                _ => {}
            }
            html_run(&e.kids, out, cur, &s, pre, cx);
            continue;
        }
        match name {
            "br" => cur.push(Span::line_break()),
            "img" => {
                flush(cur, out);
                let alt = e.attr("alt").unwrap_or("");
                match e.attr("src").and_then(|src| cx.picture(src, alt)) {
                    Some(img) => out.push(Block::Image(img)),
                    None if !alt.is_empty() => cur.push(style.span(&format!("[{alt}]"))),
                    None => {}
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                flush(cur, out);
                let level = name[1..].parse::<u8>().unwrap_or(1);
                let mut inner = Vec::new();
                html_blocks(&e.kids, &mut inner, style, false, cx);
                let spans = tidy_spans(flatten(inner));
                if !spans_blank(&spans) {
                    out.push(Block::Heading(level, spans));
                }
            }
            "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "aside"
            | "figure" | "figcaption" | "center" | "form" | "fieldset" | "details" | "summary"
            | "address" | "body" | "html" | "dd" | "dt" | "tbody" | "thead" | "tfoot" => {
                flush(cur, out);
                // (a term of a definition list is its own bold line)
                let s = if name == "dt" {
                    Style {
                        bold: true,
                        ..style.clone()
                    }
                } else {
                    style.clone()
                };
                html_blocks(&e.kids, out, &s, pre, cx);
            }
            "dl" => {
                flush(cur, out);
                html_blocks(&e.kids, out, style, pre, cx);
            }
            "ul" | "ol" => {
                flush(cur, out);
                let mut items = Vec::new();
                for k in &e.kids {
                    if let Node::El(li) = k {
                        if li.name == "li" {
                            let mut inner = Vec::new();
                            html_blocks(&li.kids, &mut inner, style, pre, cx);
                            items.push(inner);
                        } else {
                            // (a list directly inside a list, as pages do it: a sub-list of the item before)
                            let mut inner = Vec::new();
                            html_blocks(std::slice::from_ref(k), &mut inner, style, pre, cx);
                            match items.last_mut() {
                                Some(last) => last.extend(inner),
                                None => items.push(inner),
                            }
                        }
                    }
                }
                if !items.is_empty() {
                    let start = e
                        .attr("start")
                        .and_then(|s| s.trim().parse().ok())
                        .unwrap_or(1);
                    out.push(Block::List {
                        ordered: name == "ol",
                        start,
                        items,
                    });
                }
            }
            "pre" => {
                flush(cur, out);
                let mut text = String::new();
                html_text(&e.kids, &mut text);
                let text = text.trim_matches('\n').trim_end().to_string();
                if !text.trim().is_empty() {
                    out.push(Block::Code(text));
                }
            }
            "blockquote" => {
                flush(cur, out);
                let mut inner = Vec::new();
                html_blocks(&e.kids, &mut inner, style, pre, cx);
                if !inner.is_empty() {
                    out.push(Block::Quote(inner));
                }
            }
            "hr" => {
                flush(cur, out);
                out.push(Block::Rule);
            }
            "table" => {
                flush(cur, out);
                if let Some(t) = html_table(e, style, cx) {
                    out.push(t);
                }
            }
            // a list item outside a list, or a table part outside a table: as a paragraph
            "li" | "tr" | "td" | "th" | "caption" => {
                flush(cur, out);
                html_blocks(&e.kids, out, style, pre, cx);
            }
            _ => html_run(&e.kids, out, cur, style, pre, cx),
        }
    }
}

fn html_table(table: &El, style: &Style, cx: &mut HtmlCx) -> Option<Block> {
    fn rows_of<'a>(el: &'a El, out: &mut Vec<&'a El>, in_head: &mut bool, head_rows: &mut usize) {
        for k in &el.kids {
            if let Node::El(c) = k {
                match c.name.as_str() {
                    "tr" => out.push(c),
                    "thead" => {
                        let before = out.len();
                        rows_of(c, out, in_head, head_rows);
                        *head_rows += out.len() - before;
                    }
                    "tbody" | "tfoot" => rows_of(c, out, in_head, head_rows),
                    _ => {}
                }
            }
        }
    }
    let (mut rows_el, mut in_head, mut head_rows) = (Vec::new(), false, 0usize);
    rows_of(table, &mut rows_el, &mut in_head, &mut head_rows);
    let mut rows = Vec::new();
    let mut first_all_th = false;
    for (i, tr) in rows_el.iter().enumerate() {
        let mut cells = Vec::new();
        let mut all_th = true;
        for k in &tr.kids {
            if let Node::El(c) = k {
                if c.name == "td" || c.name == "th" {
                    all_th &= c.name == "th";
                    if c.attr("colspan").is_some_and(|v| v.trim() != "1")
                        || c.attr("rowspan").is_some_and(|v| v.trim() != "1")
                    {
                        cx.lost
                            .other("merged table cells are shown as single cells");
                    }
                    let mut inner = Vec::new();
                    html_blocks(&c.kids, &mut inner, style, false, cx);
                    cells.push(tidy_spans(flatten(inner)));
                }
            }
        }
        if i == 0 {
            first_all_th = all_th && !cells.is_empty();
        }
        if !cells.is_empty() {
            rows.push(cells);
        }
    }
    if rows.is_empty() {
        return None;
    }
    Some(Block::Table {
        rows,
        header: head_rows > 0 || first_all_th,
    })
}

// ---------------------------------------------------------------------------------------------------------------------------
// DOCX
// ---------------------------------------------------------------------------------------------------------------------------

struct DocxCx {
    zip: Zip,
    /// relationship id → (target, external)
    rels: HashMap<String, (String, bool)>,
    /// style id → (name lower-case, outline level from its paragraph properties)
    styles: HashMap<String, String>,
    /// style id → the list its paragraphs belong to ("List Bullet": the numbering is in the style, not in the paragraph)
    style_nums: HashMap<String, (String, u32)>,
    /// numId → abstractNumId, and (abstractNumId, level) → (numFmt, start)
    nums: HashMap<String, String>,
    levels: HashMap<(String, u32), (String, u32)>,
    lost: Lost,
}

pub fn docx(bytes: &[u8]) -> anyhow::Result<Document> {
    let zip = open_zip(bytes)?;
    let mut cx = DocxCx {
        zip,
        rels: HashMap::new(),
        styles: HashMap::new(),
        style_nums: HashMap::new(),
        nums: HashMap::new(),
        levels: HashMap::new(),
        lost: Lost::default(),
    };
    if zip_read(&mut cx.zip, "EncryptedPackage").is_some()
        || zip_read(&mut cx.zip, "\u{6}DataSpaces/DataSpaceMap").is_some()
    {
        bail!("the document is protected with a password");
    }
    let main = zip_text(&mut cx.zip, "word/document.xml")
        .context("this is not a Word document (word/document.xml is missing)")?;
    if let Some(r) = zip_text(&mut cx.zip, "word/_rels/document.xml.rels") {
        if let Ok(d) = xml(&r) {
            for n in d.descendants().filter(|n| is_el(*n, "Relationship")) {
                if let (Some(id), Some(target)) = (attr(n, "Id"), attr(n, "Target")) {
                    cx.rels.insert(
                        id.to_string(),
                        (
                            target.to_string(),
                            attr(n, "TargetMode") == Some("External"),
                        ),
                    );
                }
            }
        }
    }
    if let Some(s) = zip_text(&mut cx.zip, "word/styles.xml") {
        if let Ok(d) = xml(&s) {
            for st in d.descendants().filter(|n| is_el(*n, "style")) {
                let id = attr(st, "styleId").unwrap_or("");
                let name = st
                    .children()
                    .find(|c| is_el(*c, "name"))
                    .and_then(|c| attr(c, "val"))
                    .unwrap_or("");
                cx.styles.insert(id.to_string(), name.to_ascii_lowercase());
                if let Some(np) = st
                    .children()
                    .find(|c| is_el(*c, "pPr"))
                    .and_then(|p| p.children().find(|c| is_el(*c, "numPr")))
                {
                    if let Some(num) = np
                        .children()
                        .find(|c| is_el(*c, "numId"))
                        .and_then(|c| attr(c, "val"))
                    {
                        let lvl = np
                            .children()
                            .find(|c| is_el(*c, "ilvl"))
                            .and_then(|c| attr(c, "val"))
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0);
                        cx.style_nums.insert(id.to_string(), (num.to_string(), lvl));
                    }
                }
            }
        }
    }
    if let Some(s) = zip_text(&mut cx.zip, "word/numbering.xml") {
        if let Ok(d) = xml(&s) {
            for a in d.descendants().filter(|n| is_el(*n, "abstractNum")) {
                let aid = attr(a, "abstractNumId").unwrap_or("").to_string();
                for l in a.children().filter(|c| is_el(*c, "lvl")) {
                    let ilvl = attr(l, "ilvl").and_then(|v| v.parse().ok()).unwrap_or(0);
                    let fmt = l
                        .children()
                        .find(|c| is_el(*c, "numFmt"))
                        .and_then(|c| attr(c, "val"))
                        .unwrap_or("decimal")
                        .to_string();
                    let start = l
                        .children()
                        .find(|c| is_el(*c, "start"))
                        .and_then(|c| attr(c, "val"))
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(1);
                    cx.levels.insert((aid.clone(), ilvl), (fmt, start));
                }
            }
            for n in d.descendants().filter(|n| is_el(*n, "num")) {
                let id = attr(n, "numId").unwrap_or("").to_string();
                if let Some(a) = n
                    .children()
                    .find(|c| is_el(*c, "abstractNumId"))
                    .and_then(|c| attr(c, "val"))
                {
                    cx.nums.insert(id, a.to_string());
                }
            }
        }
    }
    let doc = xml(&main)?;
    let body = doc
        .descendants()
        .find(|n| is_el(*n, "body"))
        .context("the document has no body")?;
    let mut blocks = Vec::new();
    docx_body(body, &mut blocks, &mut cx);
    // what the model does not hold
    if let Some(f) = zip_text(&mut cx.zip, "word/footnotes.xml") {
        if let Ok(d) = xml(&f) {
            let real = d.descendants().any(|n| {
                is_el(n, "footnote")
                    && attr(n, "type").is_none()
                    && n.descendants()
                        .any(|t| is_el(t, "t") && t.text().is_some_and(|x| !x.trim().is_empty()))
            });
            cx.lost.footnotes |= real;
        }
    }
    if let Some(f) = zip_text(&mut cx.zip, "word/endnotes.xml") {
        if let Ok(d) = xml(&f) {
            let real = d.descendants().any(|n| {
                is_el(n, "endnote")
                    && attr(n, "type").is_none()
                    && n.descendants()
                        .any(|t| is_el(t, "t") && t.text().is_some_and(|x| !x.trim().is_empty()))
            });
            cx.lost.footnotes |= real;
        }
    }
    let names: Vec<String> = (0..cx.zip.len())
        .filter_map(|i| {
            cx.zip
                .name_for_index(i)
                .and_then(Result::ok)
                .map(|c| c.into_owned())
        })
        .collect();
    let mut hf = false;
    for n in names
        .iter()
        .filter(|n| n.starts_with("word/header") || n.starts_with("word/footer"))
    {
        if let Some(t) = zip_text(&mut cx.zip, n) {
            if let Ok(d) = xml(&t) {
                hf |= d
                    .descendants()
                    .any(|x| is_el(x, "t") && x.text().is_some_and(|v| !v.trim().is_empty()));
            }
        }
    }
    if hf {
        cx.lost.other("headers and footers are not carried");
    }
    if zip_text(&mut cx.zip, "word/comments.xml").is_some_and(|t| t.contains("<w:comment ")) {
        cx.lost.other("comments are not carried");
    }
    let title = zip_text(&mut cx.zip, "docProps/core.xml")
        .and_then(|t| {
            xml(&t).ok().and_then(|d| {
                d.descendants()
                    .find(|n| is_el(*n, "title"))
                    .and_then(|n| n.text().map(|s| s.trim().to_string()))
            })
        })
        .unwrap_or_default();
    Ok(Document {
        title,
        blocks,
        notes: cx.lost.into_notes(),
    })
}

/// A list being built while paragraphs of a list go by.
struct ListBuild {
    level: u32,
    ordered: bool,
    start: u32,
    items: Vec<Vec<Block>>,
}

fn close_lists(stack: &mut Vec<ListBuild>, down_to: usize, out: &mut Vec<Block>) {
    while stack.len() > down_to {
        let l = stack.pop().unwrap();
        let block = Block::List {
            ordered: l.ordered,
            start: l.start,
            items: l.items,
        };
        match stack.last_mut() {
            Some(parent) => match parent.items.last_mut() {
                Some(item) => item.push(block),
                None => parent.items.push(vec![block]),
            },
            None => out.push(block),
        }
    }
}

fn docx_body(body: roxmltree::Node<'_, '_>, out: &mut Vec<Block>, cx: &mut DocxCx) {
    let mut lists: Vec<ListBuild> = Vec::new();
    docx_children(body, out, &mut lists, cx);
    close_lists(&mut lists, 0, out);
}

fn docx_children(
    parent: roxmltree::Node<'_, '_>,
    out: &mut Vec<Block>,
    lists: &mut Vec<ListBuild>,
    cx: &mut DocxCx,
) {
    for n in parent.children().filter(|n| n.is_element()) {
        match n.tag_name().name() {
            "p" => docx_paragraph(n, out, lists, cx),
            "tbl" => {
                close_lists(lists, 0, out);
                if let Some(t) = docx_table(n, cx) {
                    out.push(t);
                }
            }
            "sdt" => {
                if let Some(c) = n.children().find(|c| is_el(*c, "sdtContent")) {
                    docx_children(c, out, lists, cx);
                }
            }
            "customXml" | "ins" | "smartTag" => docx_children(n, out, lists, cx),
            _ => {}
        }
    }
}

fn docx_paragraph(
    p: roxmltree::Node<'_, '_>,
    out: &mut Vec<Block>,
    lists: &mut Vec<ListBuild>,
    cx: &mut DocxCx,
) {
    let ppr = p.children().find(|c| is_el(*c, "pPr"));
    let style_id = ppr
        .and_then(|x| x.children().find(|c| is_el(*c, "pStyle")))
        .and_then(|c| attr(c, "val"))
        .unwrap_or("");
    let style_name = cx.styles.get(style_id).cloned().unwrap_or_default();
    let sid = style_id.to_ascii_lowercase();
    let outline = ppr
        .and_then(|x| x.children().find(|c| is_el(*c, "outlineLvl")))
        .and_then(|c| attr(c, "val"))
        .and_then(|v| v.parse::<u8>().ok());
    let heading = heading_level(&sid, &style_name).or(outline.filter(|l| *l < 9).map(|l| l + 1));
    let code_style = [
        "code",
        "source",
        "preformatted",
        "html preformatted",
        "macro",
        "plain text",
    ]
    .iter()
    .any(|k| style_name.contains(k))
        && !style_name.contains("heading");
    let quote_style = style_name == "quote"
        || style_name == "intense quote"
        || sid == "quote"
        || sid == "blocktext";
    let num = ppr.and_then(|x| x.children().find(|c| is_el(*c, "numPr")));
    let style_num = cx.style_nums.get(style_id).cloned();
    let (num_id, ilvl) = match num {
        Some(np) => (
            np.children()
                .find(|c| is_el(*c, "numId"))
                .and_then(|c| attr(c, "val"))
                .map(String::from),
            np.children()
                .find(|c| is_el(*c, "ilvl"))
                .and_then(|c| attr(c, "val"))
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0),
        ),
        None => match style_num {
            Some((id, lvl)) => (Some(id), lvl),
            None => (None, 0),
        },
    };
    let mut spans = Vec::new();
    let mut images = Vec::new();
    docx_runs(p, &Style::default(), &mut spans, &mut images, cx);
    let spans = tidy_spans(merge_spans(spans));
    // the paragraph's text, then its pictures
    let list_info = num_id.filter(|id| id != "0").map(|id| {
        let aid = cx.nums.get(&id).cloned().unwrap_or_default();
        let (fmt, start) = cx
            .levels
            .get(&(aid, ilvl))
            .cloned()
            .unwrap_or(("bullet".to_string(), 1));
        (!matches!(fmt.as_str(), "bullet" | "none"), start)
    });
    if let (Some((ordered, start)), None) = (list_info, heading) {
        if spans_blank(&spans) && images.is_empty() {
            return;
        }
        // adjust the stack to this level
        while lists.last().is_some_and(|l| l.level > ilvl) {
            let n = lists.len() - 1;
            close_lists(lists, n, out);
        }
        if lists
            .last()
            .is_some_and(|l| l.level == ilvl && l.ordered != ordered)
        {
            let n = lists.len() - 1;
            close_lists(lists, n, out);
        }
        if lists.last().is_none_or(|l| l.level < ilvl) {
            lists.push(ListBuild {
                level: ilvl,
                ordered,
                start,
                items: Vec::new(),
            });
        }
        let mut item = Vec::new();
        if !spans_blank(&spans) {
            item.push(Block::Para(spans));
        }
        item.extend(images.into_iter().map(Block::Image));
        lists.last_mut().unwrap().items.push(item);
        return;
    }
    close_lists(lists, 0, out);
    if spans_blank(&spans) {
        out.extend(images.into_iter().map(Block::Image));
        return;
    }
    if let Some(level) = heading {
        out.push(Block::Heading(level.clamp(1, 6), spans));
    } else if code_style {
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        // (consecutive code paragraphs are one block)
        match out.last_mut() {
            Some(Block::Code(prev)) => {
                prev.push('\n');
                prev.push_str(&text);
            }
            _ => out.push(Block::Code(text)),
        }
    } else if quote_style {
        out.push(Block::Quote(vec![Block::Para(spans)]));
    } else {
        out.push(Block::Para(spans));
    }
    out.extend(images.into_iter().map(Block::Image));
}

fn heading_level(style_id_lower: &str, name_lower: &str) -> Option<u8> {
    for s in [name_lower, style_id_lower] {
        if s == "title" {
            return Some(1);
        }
        let digits = s.strip_prefix("heading").map(|r| r.trim());
        if let Some(d) = digits.and_then(|d| d.parse::<u8>().ok()) {
            return Some(d.clamp(1, 6));
        }
    }
    None
}

fn docx_runs(
    parent: roxmltree::Node<'_, '_>,
    style: &Style,
    spans: &mut Vec<Span>,
    images: &mut Vec<Image>,
    cx: &mut DocxCx,
) {
    // a field's instruction, read as the runs go by (a HYPERLINK field carries a link too)
    let mut instr = String::new();
    let mut in_instr = false;
    let mut field_link: Option<String> = None;
    for n in parent.children().filter(|n| n.is_element()) {
        match n.tag_name().name() {
            "r" => {
                let mut s = style.clone();
                if field_link.is_some() {
                    s.link = field_link.clone();
                }
                if let Some(rpr) = n.children().find(|c| is_el(*c, "rPr")) {
                    let on = |name: &str| {
                        rpr.children()
                            .find(|c| is_el(*c, name))
                            .is_some_and(|c| !matches!(attr(c, "val"), Some("0" | "false" | "off")))
                    };
                    s.bold |= on("b");
                    s.italic |= on("i");
                    if let Some(f) = rpr.children().find(|c| is_el(*c, "rFonts")) {
                        let font = attr(f, "ascii").unwrap_or("").to_ascii_lowercase();
                        if font.contains("consolas")
                            || font.contains("courier")
                            || font.contains("mono")
                        {
                            s.code = true;
                        }
                    }
                }
                for c in n.children().filter(|c| c.is_element()) {
                    match c.tag_name().name() {
                        "t" => {
                            if let Some(t) = c.text() {
                                spans.push(s.span(t));
                            }
                        }
                        "tab" => spans.push(s.span("    ")),
                        "br" | "cr" => {
                            if attr(c, "type") != Some("page") {
                                spans.push(Span::line_break());
                            }
                        }
                        "noBreakHyphen" => spans.push(s.span("-")),
                        "instrText" => {
                            if let Some(t) = c.text() {
                                instr.push_str(t);
                            }
                        }
                        "fldChar" => match attr(c, "fldCharType") {
                            Some("begin") => {
                                instr.clear();
                                in_instr = true;
                            }
                            Some("separate") => {
                                in_instr = false;
                                let t = instr.trim();
                                if t.len() > 9 && t[..9].eq_ignore_ascii_case("HYPERLINK") {
                                    let url = t[9..].trim().trim_matches('"').trim().to_string();
                                    let url = url.split('"').next().unwrap_or("").to_string();
                                    if !url.is_empty() && !t.contains("\\l ") {
                                        field_link = Some(url);
                                    }
                                }
                            }
                            Some("end") => {
                                in_instr = false;
                                field_link = None;
                            }
                            _ => {}
                        },
                        "drawing" | "pict" | "object" => docx_picture(c, images, cx),
                        _ => {}
                    }
                }
                let _ = in_instr;
            }
            "hyperlink" => {
                let mut s = style.clone();
                if let Some((target, true)) = attr(n, "id").and_then(|id| cx.rels.get(id)).cloned()
                {
                    s.link = Some(target);
                } else if let Some(a) = attr(n, "anchor") {
                    let _ = a;
                }
                docx_runs(n, &s, spans, images, cx);
            }
            "ins" | "smartTag" | "sdt" | "fldSimple" | "customXml" => {
                let mut target = n;
                if n.tag_name().name() == "sdt" {
                    if let Some(c) = n.children().find(|c| is_el(*c, "sdtContent")) {
                        target = c;
                    }
                }
                docx_runs(target, style, spans, images, cx);
            }
            _ => {}
        }
    }
}

fn docx_picture(drawing: roxmltree::Node<'_, '_>, images: &mut Vec<Image>, cx: &mut DocxCx) {
    let mut found = false;
    for d in drawing.descendants().filter(|d| d.is_element()) {
        let name = d.tag_name().name();
        let rid = match name {
            "blip" => attr(d, "embed"),
            "imagedata" => attr(d, "id"),
            _ => None,
        };
        if let Some(rid) = rid {
            found = true;
            let alt = drawing
                .descendants()
                .find(|x| is_el(*x, "docPr"))
                .and_then(|x| attr(x, "descr"))
                .unwrap_or("");
            let Some((target, external)) = cx.rels.get(rid).cloned() else {
                cx.lost.pictures += 1;
                continue;
            };
            if external {
                cx.lost.remote_pictures += 1;
                continue;
            }
            let path = resolve_in_zip("word/document.xml", &target);
            match zip_read(&mut cx.zip, &path).and_then(|b| image_from_bytes(b, alt)) {
                Some(img) => images.push(img),
                None => cx.lost.pictures += 1,
            }
        }
        if name == "txbxContent" {
            cx.lost.other("the text of text boxes is not carried");
        }
    }
    if !found
        && drawing
            .descendants()
            .any(|d| is_el(d, "sp") || is_el(d, "wsp") || is_el(d, "chart") || is_el(d, "shape"))
    {
        cx.lost
            .other("drawings, shapes and charts that are not pictures are not carried");
    }
}

fn docx_table(tbl: roxmltree::Node<'_, '_>, cx: &mut DocxCx) -> Option<Block> {
    let mut rows = Vec::new();
    let mut header = false;
    for (i, tr) in tbl.children().filter(|c| is_el(*c, "tr")).enumerate() {
        if i == 0 {
            header = tr
                .children()
                .find(|c| is_el(*c, "trPr"))
                .is_some_and(|p| p.children().any(|c| is_el(c, "tblHeader")));
        }
        let mut cells = Vec::new();
        for tc in tr.children().filter(|c| is_el(*c, "tc")) {
            if tc.children().find(|c| is_el(*c, "tcPr")).is_some_and(|p| {
                p.children().any(|c| {
                    is_el(c, "vMerge") || (is_el(c, "gridSpan") && attr(c, "val") != Some("1"))
                })
            }) {
                cx.lost
                    .other("merged table cells are shown as single cells");
            }
            let mut blocks = Vec::new();
            let mut lists = Vec::new();
            docx_children(tc, &mut blocks, &mut lists, cx);
            close_lists(&mut lists, 0, &mut blocks);
            cells.push(tidy_spans(flatten(blocks)));
        }
        if !cells.is_empty() {
            rows.push(cells);
        }
    }
    (!rows.is_empty()).then_some(Block::Table { rows, header })
}

// ---------------------------------------------------------------------------------------------------------------------------
// EPUB
// ---------------------------------------------------------------------------------------------------------------------------

pub fn epub(bytes: &[u8]) -> anyhow::Result<Document> {
    let mut zip = open_zip(bytes)?;
    if let Some(enc) = zip_text(&mut zip, "META-INF/encryption.xml") {
        // (only fonts are scrambled by a book that is not protected)
        let d = xml(&enc)?;
        let protected = d
            .descendants()
            .filter(|n| is_el(*n, "EncryptionMethod"))
            .any(|n| {
                let a = attr(n, "Algorithm").unwrap_or("");
                !(a.contains("idpf.org/2008/embedding") || a.contains("ns.adobe.com/pdf/enc#RC"))
            });
        if protected {
            bail!("the book is protected (DRM) and cannot be read");
        }
    }
    let container = zip_text(&mut zip, "META-INF/container.xml")
        .context("this is not an EPUB book (META-INF/container.xml is missing)")?;
    let opf_path = {
        let d = xml(&container)?;
        d.descendants()
            .find(|n| is_el(*n, "rootfile"))
            .and_then(|n| attr(n, "full-path"))
            .map(String::from)
            .context("the book names no package file")?
    };
    let opf = zip_text(&mut zip, &opf_path).context("the book's package file is missing")?;
    let d = xml(&opf)?;
    let title = d
        .descendants()
        .find(|n| is_el(*n, "title"))
        .and_then(|n| n.text())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let mut manifest: HashMap<String, (String, String)> = HashMap::new();
    for it in d.descendants().filter(|n| is_el(*n, "item")) {
        if let (Some(id), Some(href)) = (attr(it, "id"), attr(it, "href")) {
            manifest.insert(
                id.to_string(),
                (
                    href.to_string(),
                    attr(it, "media-type").unwrap_or("").to_string(),
                ),
            );
        }
    }
    let mut chapters: Vec<String> = Vec::new();
    for r in d.descendants().filter(|n| is_el(*n, "itemref")) {
        if attr(r, "linear") == Some("no") {
            continue;
        }
        if let Some((href, mt)) = attr(r, "idref").and_then(|id| manifest.get(id)) {
            if mt.contains("html") || mt.contains("xml") {
                chapters.push(resolve_in_zip(&opf_path, href));
            }
        }
    }
    if chapters.is_empty() {
        bail!("the book has no chapters");
    }
    let mut blocks = Vec::new();
    let mut lost = Lost::default();
    for ch in &chapters {
        let Some(bytes) = zip_read(&mut zip, ch) else {
            continue;
        };
        let text = crate::text::decode_text(&bytes);
        let tree = parse_html(&text);
        let mut cx = HtmlCx {
            pictures: Pictures::Zip {
                zip: &mut zip,
                file: ch.clone(),
            },
            lost: Lost::default(),
        };
        let mut chunk = Vec::new();
        html_blocks(&tree, &mut chunk, &Style::default(), false, &mut cx);
        let l = cx.lost;
        lost.pictures += l.pictures;
        lost.remote_pictures += l.remote_pictures;
        lost.footnotes |= l.footnotes;
        lost.other.extend(l.other);
        blocks.extend(chunk);
    }
    Ok(Document {
        title,
        blocks,
        notes: lost.into_notes(),
    })
}

// ---------------------------------------------------------------------------------------------------------------------------
// ODT
// ---------------------------------------------------------------------------------------------------------------------------

struct OdtCx {
    zip: Zip,
    /// text style name → (bold, italic, code)
    text_styles: HashMap<String, (bool, bool, bool)>,
    /// paragraph style names that are code
    code_styles: Vec<String>,
    /// list style name → ordered
    list_styles: HashMap<String, bool>,
    lost: Lost,
}

pub fn odt(bytes: &[u8]) -> anyhow::Result<Document> {
    let zip = open_zip(bytes)?;
    let mut cx = OdtCx {
        zip,
        text_styles: HashMap::new(),
        code_styles: Vec::new(),
        list_styles: HashMap::new(),
        lost: Lost::default(),
    };
    let content = zip_text(&mut cx.zip, "content.xml")
        .context("this is not an OpenDocument text (content.xml is missing)")?;
    if zip_text(&mut cx.zip, "META-INF/manifest.xml")
        .is_some_and(|m| m.contains("manifest:encryption-data"))
    {
        bail!("the document is protected with a password");
    }
    let doc = xml(&content)?;
    // styles of both files: the document's own, then the styles part
    let mut style_docs = vec![content.clone()];
    if let Some(s) = zip_text(&mut cx.zip, "styles.xml") {
        style_docs.push(s);
    }
    for text in &style_docs {
        let Ok(d) = xml(text) else { continue };
        for st in d.descendants().filter(|n| is_el(*n, "style")) {
            let name = attr(st, "name").unwrap_or("").to_string();
            let props = st.children().find(|c| is_el(*c, "text-properties"));
            let bold = props
                .and_then(|p| attr(p, "font-weight"))
                .is_some_and(|v| v == "bold" || v.parse::<u32>().is_ok_and(|w| w >= 600));
            let italic = props
                .and_then(|p| attr(p, "font-style"))
                .is_some_and(|v| v == "italic" || v == "oblique");
            let font = props
                .and_then(|p| attr(p, "font-name"))
                .unwrap_or("")
                .to_ascii_lowercase();
            let code =
                font.contains("mono") || font.contains("courier") || font.contains("consolas");
            let lname = name.to_ascii_lowercase();
            if attr(st, "family") == Some("paragraph")
                && (code || lname.contains("preformatted") || lname.contains("source"))
            {
                cx.code_styles.push(name.clone());
            }
            cx.text_styles.insert(name, (bold, italic, code));
        }
        for ls in d.descendants().filter(|n| is_el(*n, "list-style")) {
            let name = attr(ls, "name").unwrap_or("").to_string();
            let ordered = ls
                .children()
                .find(|c| c.is_element())
                .is_some_and(|c| c.tag_name().name() == "list-level-style-number");
            cx.list_styles.insert(name, ordered);
        }
    }
    let body = doc
        .descendants()
        .find(|n| is_el(*n, "text"))
        .context("the document has no text")?;
    let mut blocks = Vec::new();
    odt_blocks(body, &mut blocks, None, &mut cx);
    let title = zip_text(&mut cx.zip, "meta.xml")
        .and_then(|t| {
            xml(&t).ok().and_then(|d| {
                d.descendants()
                    .find(|n| is_el(*n, "title"))
                    .and_then(|n| n.text().map(|s| s.trim().to_string()))
            })
        })
        .unwrap_or_default();
    Ok(Document {
        title,
        blocks,
        notes: cx.lost.into_notes(),
    })
}

fn odt_blocks(
    parent: roxmltree::Node<'_, '_>,
    out: &mut Vec<Block>,
    list_style: Option<&str>,
    cx: &mut OdtCx,
) {
    for n in parent.children().filter(|n| n.is_element()) {
        match n.tag_name().name() {
            "h" => {
                let level = attr(n, "outline-level")
                    .and_then(|v| v.parse::<u8>().ok())
                    .unwrap_or(1)
                    .clamp(1, 6);
                let mut spans = Vec::new();
                let mut images = Vec::new();
                odt_inline(n, &Style::default(), &mut spans, &mut images, cx);
                let spans = tidy_spans(spans);
                if !spans_blank(&spans) {
                    out.push(Block::Heading(level, spans));
                }
            }
            "p" => {
                let mut spans = Vec::new();
                let mut images = Vec::new();
                odt_inline(n, &Style::default(), &mut spans, &mut images, cx);
                let spans = tidy_spans(spans);
                let code =
                    attr(n, "style-name").is_some_and(|s| cx.code_styles.iter().any(|c| c == s));
                if !spans_blank(&spans) {
                    if code {
                        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
                        match out.last_mut() {
                            Some(Block::Code(prev)) => {
                                prev.push('\n');
                                prev.push_str(&text);
                            }
                            _ => out.push(Block::Code(text)),
                        }
                    } else {
                        out.push(Block::Para(spans));
                    }
                }
                out.extend(images.into_iter().map(Block::Image));
            }
            "list" => {
                let style = attr(n, "style-name").or(list_style);
                let ordered = style
                    .and_then(|s| cx.list_styles.get(s))
                    .copied()
                    .unwrap_or(false);
                let mut items = Vec::new();
                for li in n
                    .children()
                    .filter(|c| is_el(*c, "list-item") || is_el(*c, "list-header"))
                {
                    let mut inner = Vec::new();
                    odt_blocks(li, &mut inner, style, cx);
                    items.push(inner);
                }
                if !items.is_empty() {
                    out.push(Block::List {
                        ordered,
                        start: 1,
                        items,
                    });
                }
            }
            "table" => {
                let mut rows = Vec::new();
                for tr in n.descendants().filter(|c| is_el(*c, "table-row")) {
                    // (rows of a table inside a cell are read with that cell, not twice)
                    if tr.ancestors().filter(|a| is_el(*a, "table")).count() > 1 {
                        continue;
                    }
                    let mut cells = Vec::new();
                    for tc in tr.children().filter(|c| is_el(*c, "table-cell")) {
                        let mut inner = Vec::new();
                        odt_blocks(tc, &mut inner, None, cx);
                        cells.push(tidy_spans(flatten(inner)));
                    }
                    if !cells.is_empty() {
                        rows.push(cells);
                    }
                }
                let header = n.children().any(|c| is_el(c, "table-header-rows"));
                if !rows.is_empty() {
                    out.push(Block::Table { rows, header });
                }
            }
            "section" | "table-of-content" | "index-body" | "table-header-rows" | "table-rows"
            | "frame" => odt_blocks(n, out, list_style, cx),
            _ => {}
        }
    }
}

fn odt_inline(
    parent: roxmltree::Node<'_, '_>,
    style: &Style,
    spans: &mut Vec<Span>,
    images: &mut Vec<Image>,
    cx: &mut OdtCx,
) {
    for n in parent.children() {
        if n.is_text() {
            if let Some(t) = n.text() {
                spans.push(style.span(&collapse_ws(t)));
            }
            continue;
        }
        if !n.is_element() {
            continue;
        }
        match n.tag_name().name() {
            "span" => {
                let mut s = style.clone();
                if let Some(&(b, i, c)) =
                    attr(n, "style-name").and_then(|name| cx.text_styles.get(name))
                {
                    s.bold |= b;
                    s.italic |= i;
                    s.code |= c;
                }
                odt_inline(n, &s, spans, images, cx);
            }
            "a" => {
                let mut s = style.clone();
                s.link = attr(n, "href")
                    .filter(|h| !h.starts_with('#'))
                    .map(String::from);
                odt_inline(n, &s, spans, images, cx);
            }
            "s" => spans.push(
                style.span(&" ".repeat(attr(n, "c").and_then(|c| c.parse().ok()).unwrap_or(1))),
            ),
            "tab" => spans.push(style.span("    ")),
            "line-break" => spans.push(Span::line_break()),
            "note" => cx.lost.footnotes = true,
            "image" => {
                if let Some(href) = attr(n, "href") {
                    let alt = parent
                        .parent()
                        .and_then(|f| f.children().find(|c| is_el(*c, "desc")))
                        .and_then(|d| d.text())
                        .unwrap_or("");
                    match zip_read(&mut cx.zip, href.trim_start_matches("./"))
                        .and_then(|b| image_from_bytes(b, alt))
                    {
                        Some(img) => images.push(img),
                        None => cx.lost.pictures += 1,
                    }
                }
            }
            "frame" | "custom-shape" | "text-box" => {
                if n.tag_name().name() == "text-box" || n.tag_name().name() == "custom-shape" {
                    cx.lost
                        .other("the text of text boxes and shapes is not carried");
                }
                odt_inline(n, style, spans, images, cx);
            }
            "bookmark" | "bookmark-start" | "bookmark-end" | "annotation" | "annotation-end"
            | "soft-page-break" | "tracked-changes" => {}
            _ => odt_inline(n, style, spans, images, cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::spans_text;

    #[test]
    fn plain_text_keeps_lines_and_paragraphs() {
        let d = plain("one\ntwo\n\n\nthree\t4\r\n");
        assert_eq!(d.blocks.len(), 2);
        let Block::Para(p) = &d.blocks[0] else {
            panic!()
        };
        assert_eq!(spans_text(p), "one\n\ntwo".replace("\n\n", "\n"));
        let Block::Para(p) = &d.blocks[1] else {
            panic!()
        };
        assert_eq!(spans_text(p), "three    4");
    }

    #[test]
    fn markdown_is_read_into_blocks() {
        let d = markdown(
            "# Title\n\nSome **bold** and *it* and `code` [link](http://x.y).\n\n- a\n- b\n  1. deep\n\n```\nfn x() {}\n```\n\n> quote\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\n",
            None,
        );
        assert!(matches!(&d.blocks[0], Block::Heading(1, s) if spans_text(s) == "Title"));
        let Block::Para(p) = &d.blocks[1] else {
            panic!("{:?}", d.blocks)
        };
        assert!(p.iter().any(|s| s.bold && s.text == "bold"));
        assert!(p.iter().any(|s| s.italic && s.text == "it"));
        assert!(p.iter().any(|s| s.code && s.text == "code"));
        assert!(
            p.iter()
                .any(|s| s.link.as_deref() == Some("http://x.y") && s.text == "link")
        );
        let Block::List {
            ordered: false,
            items,
            ..
        } = &d.blocks[2]
        else {
            panic!()
        };
        assert_eq!(items.len(), 2);
        assert!(
            matches!(items[1].last(), Some(Block::List { ordered: true, .. })),
            "a nested list"
        );
        assert!(matches!(&d.blocks[3], Block::Code(c) if c == "fn x() {}"));
        assert!(matches!(&d.blocks[4], Block::Quote(_)));
        assert!(
            matches!(&d.blocks[5], Block::Table { rows, header: true } if rows.len() == 2 && rows[1].len() == 2)
        );
        assert!(matches!(&d.blocks[6], Block::Rule));
    }

    #[test]
    fn html_is_read_leniently() {
        let d = html(
            "<html><head><title>T</title><style>p{}</style></head><body><h2>Head &amp; Co</h2><p>one <b>two</b><br>three<p>next<ul><li>a<li>b<ul><li>c</ul></ul><pre>x  y\n z</pre><table><tr><th>h<th>i<tr><td>1<td>2</table><script>alert(1)</script></body></html>",
            None,
        );
        assert!(matches!(&d.blocks[0], Block::Heading(2, s) if spans_text(s) == "Head & Co"));
        let Block::Para(p) = &d.blocks[1] else {
            panic!("{:?}", d.blocks)
        };
        assert_eq!(spans_text(p), "one two\nthree");
        assert!(matches!(&d.blocks[2], Block::Para(s) if spans_text(s) == "next"));
        let Block::List { items, .. } = &d.blocks[3] else {
            panic!("{:?}", d.blocks)
        };
        assert_eq!(items.len(), 2, "li without end tags");
        assert!(matches!(items[1].last(), Some(Block::List { .. })));
        assert!(matches!(&d.blocks[4], Block::Code(c) if c == "x  y\n z"));
        assert!(matches!(&d.blocks[5], Block::Table { rows, header: true } if rows.len() == 2));
        assert_eq!(d.blocks.len(), 6, "no script text");
    }

    #[test]
    fn base64_round_trips_and_resolves_paths() {
        for s in [&b""[..], b"a", b"ab", b"abc", b"abcd", &[0, 255, 128, 7]] {
            assert_eq!(base64_decode(&base64_encode(s)).unwrap(), s);
        }
        assert_eq!(
            resolve_in_zip("OEBPS/text/c1.xhtml", "../img/a%20b.png#x"),
            "OEBPS/img/a b.png"
        );
        assert_eq!(resolve_in_zip("content.opf", "x/y.html"), "x/y.html");
    }

    /// A Word file as Word writes it: the list is in the paragraph style, a footnote and a header have text, a bold run follows a field.
    #[test]
    fn a_docx_with_styled_lists_footnotes_and_headers_says_what_it_leaves_out() {
        use std::io::Write;
        let w = "xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"";
        let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default();
        let mut put = |n: &str, d: String| {
            z.start_file(n, o).unwrap();
            z.write_all(d.as_bytes()).unwrap();
        };
        put(
            "word/document.xml",
            format!(
                "<w:document {w}><w:body><w:p><w:pPr><w:pStyle w:val=\"ListBullet\"/></w:pPr><w:r><w:t>one</w:t></w:r></w:p><w:p><w:pPr><w:pStyle w:val=\"ListBullet\"/></w:pPr><w:r><w:t>two</w:t></w:r></w:p><w:p><w:r><w:t>plain</w:t></w:r></w:p></w:body></w:document>"
            ),
        );
        put(
            "word/styles.xml",
            format!(
                "<w:styles {w}><w:style w:type=\"paragraph\" w:styleId=\"ListBullet\"><w:name w:val=\"List Bullet\"/><w:pPr><w:numPr><w:numId w:val=\"3\"/></w:numPr></w:pPr></w:style></w:styles>"
            ),
        );
        put(
            "word/numbering.xml",
            format!(
                "<w:numbering {w}><w:abstractNum w:abstractNumId=\"7\"><w:lvl w:ilvl=\"0\"><w:numFmt w:val=\"bullet\"/></w:lvl></w:abstractNum><w:num w:numId=\"3\"><w:abstractNumId w:val=\"7\"/></w:num></w:numbering>"
            ),
        );
        put(
            "word/footnotes.xml",
            format!(
                "<w:footnotes {w}><w:footnote w:type=\"separator\" w:id=\"-1\"><w:p/></w:footnote><w:footnote w:id=\"1\"><w:p><w:r><w:t>a note</w:t></w:r></w:p></w:footnote></w:footnotes>"
            ),
        );
        put(
            "word/header1.xml",
            format!("<w:hdr {w}><w:p><w:r><w:t>Company</w:t></w:r></w:p></w:hdr>"),
        );
        let d = docx(&z.finish().unwrap().into_inner()).unwrap();
        assert!(
            matches!(&d.blocks[0], Block::List { ordered: false, items, .. } if items.len() == 2)
        );
        assert!(matches!(&d.blocks[1], Block::Para(_)));
        assert_eq!(
            d.notes,
            [
                "footnotes and endnotes are not carried",
                "headers and footers are not carried"
            ]
        );
    }
}
