//! The writers of the document family: a [`Document`] as plain text, Markdown, HTML or DOCX (see `doc.rs`; the PDF writer is `pdf.rs`).
//! The DOCX writer is ours (a ZIP of a few XML parts, no outside program, no Word): headings, paragraphs with bold / italic / code /
//! links, bulleted and numbered lists (nested), code blocks, quotes, tables, rules and pictures.

use std::fmt::Write as _;
use std::io::Write as _;

use crate::doc::{Block, Document, Image, Span};
use crate::doc_read::base64_encode;
use crate::text::{escape_html, page};

fn noun(n: usize) -> String {
    if n == 1 {
        "1 picture is".to_string()
    } else {
        format!("{n} pictures are")
    }
}

// ---------------------------------------------------------------------------------------------------------------------------
// plain text
// ---------------------------------------------------------------------------------------------------------------------------

/// The text of spans: a link's address after its words when they differ, hard breaks as line ends.
fn plain_spans(spans: &[Span]) -> String {
    let mut out = String::new();
    for s in spans {
        out.push_str(&s.text);
        if let Some(url) = &s.link {
            let bare = url.trim_start_matches("mailto:");
            if s.text.trim() != bare && !url.starts_with('#') {
                let _ = write!(out, " ({url})");
            }
        }
    }
    out
}

/// A document as plain text.
pub fn txt(doc: &Document, notes: &mut Vec<String>) -> String {
    let mut pictures = 0;
    let lines = txt_lines(&doc.blocks, &mut pictures, false);
    if pictures > 0 {
        notes.push(format!("{} not carried into plain text", noun(pictures)));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn txt_lines(blocks: &[Block], pictures: &mut usize, tight: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for b in blocks {
        let lines: Vec<String> = match b {
            Block::Heading(_, s) | Block::Para(s) => {
                plain_spans(s).split('\n').map(String::from).collect()
            }
            Block::Code(c) => c.split('\n').map(|l| format!("    {l}")).collect(),
            Block::Quote(inner) => txt_lines(inner, pictures, false)
                .into_iter()
                .map(|l| format!("> {l}"))
                .collect(),
            Block::Rule => vec!["----------".to_string()],
            Block::Image(img) => {
                *pictures += 1;
                if img.alt.is_empty() {
                    Vec::new()
                } else {
                    vec![format!("[{}]", img.alt)]
                }
            }
            Block::Table { rows, .. } => rows
                .iter()
                .map(|r| {
                    r.iter()
                        .map(|c| plain_spans(c).replace('\n', " "))
                        .collect::<Vec<_>>()
                        .join("\t")
                })
                .collect(),
            Block::List {
                ordered,
                start,
                items,
            } => {
                let mut v = Vec::new();
                for (n, item) in items.iter().enumerate() {
                    let marker = if *ordered {
                        format!("{}. ", *start as usize + n)
                    } else {
                        "- ".to_string()
                    };
                    let inner = txt_lines(item, pictures, true);
                    for (j, l) in inner.into_iter().enumerate() {
                        v.push(if j == 0 {
                            format!("{marker}{l}")
                        } else if l.is_empty() {
                            l
                        } else {
                            format!("{}{l}", " ".repeat(marker.len()))
                        });
                    }
                    if item.is_empty() {
                        v.push(marker.trim_end().to_string());
                    }
                }
                v
            }
        };
        if lines.is_empty() {
            continue;
        }
        // (an empty line between blocks; a list sits right under the line that leads into it inside an item)
        if !out.is_empty() && !(tight && matches!(b, Block::List { .. })) {
            out.push(String::new());
        }
        out.extend(lines);
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------------------------------------------------------

fn md_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '~'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A line's start that would make it a heading, a list item, a rule or a quote, escaped.
fn md_escape_start(line: &str) -> String {
    let lead = line.len() - line.trim_start().len();
    let (pad, rest) = line.split_at(lead);
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    let rest = if rest.starts_with(['#', '-', '+', '=']) {
        format!("\\{rest}")
    } else if digits > 0 && rest[digits..].starts_with(['.', ')']) {
        format!("{}\\{}", &rest[..digits], &rest[digits..])
    } else {
        rest.to_string()
    };
    let pad = if lead >= 4 {
        pad.replace(' ', "&#32;")
    } else {
        pad.to_string()
    };
    format!("{pad}{rest}")
}

fn md_span(s: &Span) -> String {
    if s.text == "\n" {
        return "\\\n".to_string();
    }
    let (lead, core, trail) = {
        let t = s.text.trim_matches(|c: char| c == ' ' || c == '\t');
        let lead = &s.text[..s.text.len() - s.text.trim_start_matches([' ', '\t']).len()];
        let trail = &s.text[s.text.trim_end_matches([' ', '\t']).len()..];
        (
            lead.to_string(),
            t.to_string(),
            if t.is_empty() {
                String::new()
            } else {
                trail.to_string()
            },
        )
    };
    if core.is_empty() {
        return s.text.clone();
    }
    let mut body = if s.code {
        let longest = core.split(|c| c != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(longest + 1);
        let pad = if core.starts_with('`') || core.ends_with('`') {
            " "
        } else {
            ""
        };
        format!("{fence}{pad}{}{pad}{fence}", core.replace('\n', " "))
    } else {
        md_escape(&core).replace('\n', "\\\n")
    };
    if s.bold && s.italic {
        body = format!("***{body}***");
    } else if s.bold {
        body = format!("**{body}**");
    } else if s.italic {
        body = format!("*{body}*");
    }
    if let Some(url) = &s.link {
        let url = if url.contains([' ', '(', ')']) {
            format!("<{}>", url.replace('>', "%3E"))
        } else {
            url.clone()
        };
        body = format!("[{body}]({url})");
    }
    format!("{lead}{body}{trail}")
}

fn md_spans(spans: &[Span]) -> String {
    spans.iter().map(md_span).collect()
}

/// A document as Markdown (GitHub's: tables, task markers are kept as the text they are).
pub fn markdown(doc: &Document, notes: &mut Vec<String>) -> String {
    let mut pictures = 0;
    let lines = md_lines(&doc.blocks, &mut pictures, false);
    if pictures > 0 {
        notes.push(format!("{} not carried into Markdown", noun(pictures)));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn md_lines(blocks: &[Block], pictures: &mut usize, tight: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for b in blocks {
        let lines: Vec<String> = match b {
            Block::Heading(level, s) => vec![format!(
                "{} {}",
                "#".repeat((*level).clamp(1, 6) as usize),
                md_spans(s).replace("\\\n", " ").replace('\n', " ")
            )],
            Block::Para(s) => md_spans(s)
                .split('\n')
                .enumerate()
                .map(|(i, l)| {
                    if i == 0 || l.is_empty() {
                        md_escape_start(l)
                    } else {
                        md_escape_start(l)
                    }
                })
                .collect(),
            Block::Code(c) => {
                let longest = c
                    .lines()
                    .map(|l| l.chars().take_while(|&ch| ch == '`').count())
                    .max()
                    .unwrap_or(0);
                let fence = "`".repeat(longest.max(2) + 1);
                let mut v = vec![fence.clone()];
                v.extend(c.split('\n').map(String::from));
                v.push(fence);
                v
            }
            Block::Quote(inner) => md_lines(inner, pictures, false)
                .into_iter()
                .map(|l| {
                    if l.is_empty() {
                        ">".to_string()
                    } else {
                        format!("> {l}")
                    }
                })
                .collect(),
            Block::Rule => vec!["---".to_string()],
            Block::Image(img) => {
                *pictures += 1;
                if img.alt.is_empty() {
                    Vec::new()
                } else {
                    vec![format!("*[{}]*", md_escape(&img.alt))]
                }
            }
            Block::Table { rows, .. } => {
                let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
                let cell = |r: &Vec<Vec<Span>>, i: usize| {
                    r.get(i)
                        .map(|c| md_spans(c).replace("\\\n", "<br>").replace('\n', "<br>"))
                        .unwrap_or_default()
                };
                let mut v = Vec::new();
                for (ri, r) in rows.iter().enumerate() {
                    v.push(format!(
                        "| {} |",
                        (0..cols)
                            .map(|i| cell(r, i))
                            .collect::<Vec<_>>()
                            .join(" | ")
                    ));
                    if ri == 0 {
                        v.push(format!("|{}|", vec![" --- "; cols].join("|")));
                    }
                }
                v
            }
            Block::List {
                ordered,
                start,
                items,
            } => {
                let mut v = Vec::new();
                for (n, item) in items.iter().enumerate() {
                    let marker = if *ordered {
                        format!("{}. ", *start as usize + n)
                    } else {
                        "- ".to_string()
                    };
                    let mut inner = md_lines(item, pictures, true);
                    // (a list item's first line is written after the marker: its own start needs no escape from the marker's sake)
                    if inner.is_empty() {
                        inner.push(String::new());
                    }
                    for (j, l) in inner.into_iter().enumerate() {
                        v.push(if j == 0 {
                            format!("{marker}{l}")
                        } else if l.is_empty() {
                            l
                        } else {
                            format!("{}{l}", " ".repeat(marker.len()))
                        });
                    }
                }
                v
            }
        };
        if lines.is_empty() {
            continue;
        }
        if !out.is_empty() && !(tight && matches!(b, Block::List { .. })) {
            out.push(String::new());
        }
        out.extend(lines);
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------------------
// HTML
// ---------------------------------------------------------------------------------------------------------------------------

fn safe_href(url: &str) -> bool {
    let low = url.trim().to_ascii_lowercase();
    !low.starts_with("javascript:") && !low.starts_with("data:") && !low.starts_with("vbscript:")
}

fn html_spans(spans: &[Span]) -> String {
    let mut out = String::new();
    for s in spans {
        if s.text == "\n" {
            out.push_str("<br>\n");
            continue;
        }
        let mut t = escape_html(&s.text).replace('\n', "<br>\n");
        if s.code {
            t = format!("<code>{t}</code>");
        }
        if s.italic {
            t = format!("<em>{t}</em>");
        }
        if s.bold {
            t = format!("<strong>{t}</strong>");
        }
        if let Some(url) = s.link.as_ref().filter(|u| safe_href(u)) {
            t = format!("<a href=\"{}\">{t}</a>", escape_html(url));
        }
        out.push_str(&t);
    }
    out
}

fn html_blocks(blocks: &[Block], out: &mut String) {
    for b in blocks {
        match b {
            Block::Heading(l, s) => {
                let l = (*l).clamp(1, 6);
                let _ = writeln!(out, "<h{l}>{}</h{l}>", html_spans(s));
            }
            Block::Para(s) => {
                let _ = writeln!(out, "<p>{}</p>", html_spans(s));
            }
            Block::Code(c) => {
                let _ = writeln!(out, "<pre><code>{}</code></pre>", escape_html(c));
            }
            Block::Quote(inner) => {
                out.push_str("<blockquote>\n");
                html_blocks(inner, out);
                out.push_str("</blockquote>\n");
            }
            Block::Rule => out.push_str("<hr>\n"),
            Block::Image(img) => {
                let _ = writeln!(
                    out,
                    "<p><img src=\"data:image/{};base64,{}\" alt=\"{}\" width=\"{}\" height=\"{}\"></p>",
                    if img.ext == "jpg" { "jpeg" } else { "png" },
                    base64_encode(&img.data),
                    escape_html(&img.alt),
                    img.width,
                    img.height
                );
            }
            Block::Table { rows, header } => {
                out.push_str("<table>\n");
                for (i, r) in rows.iter().enumerate() {
                    let th = *header && i == 0;
                    if th {
                        out.push_str("<thead>\n");
                    } else if i == usize::from(*header) {
                        out.push_str("<tbody>\n");
                    }
                    out.push_str("<tr>");
                    for c in r {
                        let tag = if th { "th" } else { "td" };
                        let _ = write!(out, "<{tag}>{}</{tag}>", html_spans(c));
                    }
                    out.push_str("</tr>\n");
                    if th {
                        out.push_str("</thead>\n");
                    }
                }
                if rows.len() > usize::from(*header) {
                    out.push_str("</tbody>\n");
                }
                out.push_str("</table>\n");
            }
            Block::List {
                ordered,
                start,
                items,
            } => {
                let tag = if *ordered { "ol" } else { "ul" };
                if *ordered && *start != 1 {
                    let _ = writeln!(out, "<ol start=\"{start}\">");
                } else {
                    let _ = writeln!(out, "<{tag}>");
                }
                for item in items {
                    out.push_str("<li>");
                    // (a lone paragraph is the item's text, not a paragraph inside it)
                    match item.as_slice() {
                        [Block::Para(s)] => out.push_str(&html_spans(s)),
                        _ => {
                            out.push('\n');
                            html_blocks(item, out);
                        }
                    }
                    out.push_str("</li>\n");
                }
                let _ = writeln!(out, "</{tag}>");
            }
        }
    }
}

/// A document as a whole HTML page (no script runs in it: `text::page`).
pub fn html(doc: &Document) -> String {
    let mut body = String::new();
    html_blocks(&doc.blocks, &mut body);
    page(&doc.title, &body)
}

// ---------------------------------------------------------------------------------------------------------------------------
// DOCX
// ---------------------------------------------------------------------------------------------------------------------------

fn xml_esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // (XML 1.0 has no room for most control characters)
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c if matches!(c as u32, 0xFFFE | 0xFFFF) => {}
            c => out.push(c),
        }
    }
    out
}

struct DocxOut {
    /// (relationship id, target, external)
    rels: Vec<(String, String, bool)>,
    media: Vec<(String, Vec<u8>)>,
    /// the `w:num` entries beyond the bullet one: (numId, start, level)
    nums: Vec<(u32, u32, u32)>,
    next_rel: u32,
    next_num: u32,
    next_doc_pr: u32,
}

const CODE_FONT: &str = "<w:rFonts w:ascii=\"Consolas\" w:hAnsi=\"Consolas\" w:cs=\"Consolas\"/>";

impl DocxOut {
    fn rel(&mut self, target: String, external: bool) -> String {
        if let Some((id, ..)) = self
            .rels
            .iter()
            .find(|(_, t, e)| *t == target && *e == external)
        {
            return id.clone();
        }
        let id = format!("rId{}", self.next_rel + 10);
        self.next_rel += 1;
        self.rels.push((id.clone(), target, external));
        id
    }

    fn run(&mut self, s: &Span, extra_bold: bool, out: &mut String) {
        if s.text == "\n" {
            out.push_str("<w:r><w:br/></w:r>");
            return;
        }
        let mut props = String::new();
        if s.link.is_some() {
            props.push_str("<w:rStyle w:val=\"Hyperlink\"/>");
        }
        if s.code {
            props.push_str(CODE_FONT);
        }
        if s.bold || extra_bold {
            props.push_str("<w:b/>");
        }
        if s.italic {
            props.push_str("<w:i/>");
        }
        if s.code {
            props.push_str("<w:sz w:val=\"20\"/>");
        }
        let rpr = if props.is_empty() {
            String::new()
        } else {
            format!("<w:rPr>{props}</w:rPr>")
        };
        let mut run = String::new();
        for (i, line) in s.text.split('\n').enumerate() {
            if i > 0 {
                run.push_str("<w:br/>");
            }
            let _ = write!(run, "<w:t xml:space=\"preserve\">{}</w:t>", xml_esc(line));
        }
        let run = format!("<w:r>{rpr}{run}</w:r>");
        match s
            .link
            .as_ref()
            .filter(|u| safe_href(u) && !u.starts_with('#'))
        {
            Some(url) => {
                let id = self.rel(url.clone(), true);
                let _ = write!(out, "<w:hyperlink r:id=\"{id}\">{run}</w:hyperlink>");
            }
            None => out.push_str(&run),
        }
    }

    fn para(&mut self, spans: &[Span], ppr: &str, bold: bool, out: &mut String) {
        out.push_str("<w:p>");
        if !ppr.is_empty() {
            let _ = write!(out, "<w:pPr>{ppr}</w:pPr>");
        }
        for s in spans {
            self.run(s, bold, out);
        }
        out.push_str("</w:p>");
    }

    fn image(&mut self, img: &Image, indent: u32, out: &mut String) {
        let n = self.media.len() + 1;
        let name = format!("media/image{n}.{}", img.ext);
        let id = self.rel(name.clone(), false);
        self.media.push((format!("word/{name}"), img.data.clone()));
        // 96 dots an inch; no wider than the text column (about 16 cm)
        let max_w = 5_760_000u64;
        let (mut w, mut h) = (img.width as u64 * 9525, img.height as u64 * 9525);
        if w > max_w {
            h = h * max_w / w;
            w = max_w;
        }
        let (w, h) = (w.max(9525), h.max(9525));
        self.next_doc_pr += 1;
        let pid = self.next_doc_pr;
        let ind = if indent > 0 {
            format!("<w:pPr><w:ind w:left=\"{indent}\"/></w:pPr>")
        } else {
            String::new()
        };
        let _ = write!(
            out,
            "<w:p>{ind}<w:r><w:drawing><wp:inline distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\"><wp:extent cx=\"{w}\" cy=\"{h}\"/><wp:docPr id=\"{pid}\" name=\"Picture {pid}\" descr=\"{}\"/><wp:cNvGraphicFramePr><a:graphicFrameLocks noChangeAspect=\"1\"/></wp:cNvGraphicFramePr><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><pic:pic><pic:nvPicPr><pic:cNvPr id=\"{pid}\" name=\"image{n}.{}\"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip r:embed=\"{id}\"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{w}\" cy=\"{h}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>",
            xml_esc(&img.alt),
            img.ext
        );
    }

    /// `indent` is the left indent in twips of everything written (a quote, the text of a list item).
    fn blocks(
        &mut self,
        blocks: &[Block],
        indent: u32,
        quote: bool,
        num: Option<(u32, u32)>,
        out: &mut String,
    ) {
        let ind = |extra: u32| {
            if indent + extra > 0 {
                format!("<w:ind w:left=\"{}\"/>", indent + extra)
            } else {
                String::new()
            }
        };
        for b in blocks {
            match b {
                Block::Heading(l, s) => {
                    let l = (*l).clamp(1, 6);
                    self.para(s, &format!("<w:pStyle w:val=\"Heading{l}\"/>{}", ind(0)), false, out);
                }
                Block::Para(s) => {
                    let style = if quote { "<w:pStyle w:val=\"Quote\"/>" } else { "" };
                    self.para(s, &format!("{style}{}", ind(0)), false, out);
                }
                Block::Code(c) => {
                    for line in c.split('\n') {
                        let span = Span { text: line.to_string(), code: true, ..Span::default() };
                        self.para(std::slice::from_ref(&span), &format!("<w:pStyle w:val=\"Code\"/>{}", ind(0)), false, out);
                    }
                }
                Block::Quote(inner) => self.blocks(inner, indent + 540, true, num, out),
                Block::Rule => out.push_str("<w:p><w:pPr><w:pBdr><w:bottom w:val=\"single\" w:sz=\"6\" w:space=\"1\" w:color=\"A6A6A6\"/></w:pBdr></w:pPr></w:p>"),
                Block::Image(img) => self.image(img, indent, out),
                Block::Table { rows, header } => self.table(rows, *header, out),
                Block::List { ordered, start, items } => {
                    let depth = num.map_or(0, |(_, d)| d + 1);
                    // a numbered list has a number of its own, so that it starts again at its own start; one inside a numbered list
                    // shares its parent's (Word restarts a deeper level by itself)
                    let num_id = if *ordered {
                        match num {
                            Some((id, _)) if id != 1 => id,
                            _ => {
                                self.next_num += 1;
                                let id = self.next_num + 1;
                                self.nums.push((id, *start, depth.min(8)));
                                id
                            }
                        }
                    } else {
                        1
                    };
                    for item in items {
                        let mut first = true;
                        if item.is_empty() {
                            self.para(&[], &format!("<w:pStyle w:val=\"ListParagraph\"/><w:numPr><w:ilvl w:val=\"{}\"/><w:numId w:val=\"{num_id}\"/></w:numPr>", depth.min(8)), false, out);
                        }
                        for blk in item {
                            match blk {
                                Block::Para(s) if first => {
                                    self.para(s, &format!("<w:pStyle w:val=\"ListParagraph\"/><w:numPr><w:ilvl w:val=\"{}\"/><w:numId w:val=\"{num_id}\"/></w:numPr>", depth.min(8)), false, out);
                                }
                                Block::List { .. } => self.blocks(std::slice::from_ref(blk), indent, quote, Some((num_id, depth)), out),
                                other => {
                                    // (the rest of an item sits under its text)
                                    let under = indent + 360 * (depth + 1) + 360;
                                    self.blocks(std::slice::from_ref(other), under, quote, num, out);
                                }
                            }
                            first = false;
                        }
                    }
                }
            }
        }
    }

    fn table(&mut self, rows: &[Vec<Vec<Span>>], header: bool, out: &mut String) {
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
        out.push_str("<w:tbl><w:tblPr><w:tblStyle w:val=\"TableGrid\"/><w:tblW w:w=\"0\" w:type=\"auto\"/><w:tblLook w:val=\"04A0\"/></w:tblPr><w:tblGrid>");
        for _ in 0..cols {
            out.push_str("<w:gridCol w:w=\"2000\"/>");
        }
        out.push_str("</w:tblGrid>");
        for (ri, row) in rows.iter().enumerate() {
            let head = header && ri == 0;
            out.push_str("<w:tr>");
            if head {
                out.push_str("<w:trPr><w:tblHeader/></w:trPr>");
            }
            for ci in 0..cols {
                let shade = if head {
                    "<w:shd w:val=\"clear\" w:color=\"auto\" w:fill=\"E7E6E6\"/>"
                } else {
                    ""
                };
                let _ = write!(
                    out,
                    "<w:tc><w:tcPr><w:tcW w:w=\"0\" w:type=\"auto\"/>{shade}</w:tcPr>"
                );
                let empty = Vec::new();
                let cell = row.get(ci).unwrap_or(&empty);
                self.para(
                    cell,
                    "<w:spacing w:before=\"40\" w:after=\"40\"/>",
                    head,
                    out,
                );
                out.push_str("</w:tc>");
            }
            out.push_str("</w:tr>");
        }
        // (a table is followed by a paragraph: two tables side by side would be one)
        out.push_str("</w:tbl><w:p/>");
    }
}

const DOCX_STYLES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri" w:eastAsia="Calibri" w:cs="Calibri"/><w:sz w:val="22"/><w:szCs w:val="22"/><w:lang w:val="en-US" w:eastAsia="en-US" w:bidi="ar-SA"/></w:rPr></w:rPrDefault><w:pPrDefault><w:pPr><w:spacing w:after="160" w:line="259" w:lineRule="auto"/></w:pPr></w:pPrDefault></w:docDefaults>
<w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/><w:qFormat/></w:style>
<w:style w:type="character" w:default="1" w:styleId="DefaultParagraphFont"><w:name w:val="Default Paragraph Font"/><w:uiPriority w:val="1"/><w:semiHidden/></w:style>
<w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/><w:pPr><w:keepNext/><w:spacing w:before="360" w:after="120"/><w:outlineLvl w:val="0"/></w:pPr><w:rPr><w:b/><w:sz w:val="40"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/><w:pPr><w:keepNext/><w:spacing w:before="300" w:after="100"/><w:outlineLvl w:val="1"/></w:pPr><w:rPr><w:b/><w:sz w:val="32"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Heading3"><w:name w:val="heading 3"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/><w:pPr><w:keepNext/><w:spacing w:before="240" w:after="80"/><w:outlineLvl w:val="2"/></w:pPr><w:rPr><w:b/><w:sz w:val="28"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Heading4"><w:name w:val="heading 4"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/><w:pPr><w:keepNext/><w:spacing w:before="200" w:after="60"/><w:outlineLvl w:val="3"/></w:pPr><w:rPr><w:b/><w:sz w:val="24"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Heading5"><w:name w:val="heading 5"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/><w:pPr><w:keepNext/><w:spacing w:before="160" w:after="40"/><w:outlineLvl w:val="4"/></w:pPr><w:rPr><w:b/><w:sz w:val="22"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Heading6"><w:name w:val="heading 6"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/><w:pPr><w:keepNext/><w:spacing w:before="160" w:after="40"/><w:outlineLvl w:val="5"/></w:pPr><w:rPr><w:b/><w:i/><w:sz w:val="22"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Code"><w:name w:val="Code"/><w:basedOn w:val="Normal"/><w:qFormat/><w:pPr><w:shd w:val="clear" w:color="auto" w:fill="F2F2F2"/><w:spacing w:after="0" w:line="240" w:lineRule="auto"/></w:pPr><w:rPr><w:rFonts w:ascii="Consolas" w:hAnsi="Consolas" w:cs="Consolas"/><w:sz w:val="20"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Quote"><w:name w:val="Quote"/><w:basedOn w:val="Normal"/><w:qFormat/><w:pPr><w:pBdr><w:left w:val="single" w:sz="18" w:space="8" w:color="BFBFBF"/></w:pBdr></w:pPr><w:rPr><w:i/><w:color w:val="595959"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="ListParagraph"><w:name w:val="List Paragraph"/><w:basedOn w:val="Normal"/><w:qFormat/><w:pPr><w:spacing w:after="60"/><w:contextualSpacing/></w:pPr></w:style>
<w:style w:type="character" w:styleId="Hyperlink"><w:name w:val="Hyperlink"/><w:rPr><w:color w:val="0563C1"/><w:u w:val="single"/></w:rPr></w:style>
<w:style w:type="table" w:default="1" w:styleId="TableNormal"><w:name w:val="Normal Table"/><w:semiHidden/><w:tblPr><w:tblInd w:w="0" w:type="dxa"/><w:tblCellMar><w:top w:w="0" w:type="dxa"/><w:left w:w="108" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="108" w:type="dxa"/></w:tblCellMar></w:tblPr></w:style>
<w:style w:type="table" w:styleId="TableGrid"><w:name w:val="Table Grid"/><w:basedOn w:val="TableNormal"/><w:pPr><w:spacing w:after="0" w:line="240" w:lineRule="auto"/></w:pPr><w:tblPr><w:tblBorders><w:top w:val="single" w:sz="4" w:space="0" w:color="auto"/><w:left w:val="single" w:sz="4" w:space="0" w:color="auto"/><w:bottom w:val="single" w:sz="4" w:space="0" w:color="auto"/><w:right w:val="single" w:sz="4" w:space="0" w:color="auto"/><w:insideH w:val="single" w:sz="4" w:space="0" w:color="auto"/><w:insideV w:val="single" w:sz="4" w:space="0" w:color="auto"/></w:tblBorders></w:tblPr></w:style>
</w:styles>"#;

/// The numbering part: abstract 0 is the bullets, abstract 1 the numbers; `nums` are the numbered lists (each begins at its own start).
fn docx_numbering(nums: &[(u32, u32, u32)]) -> String {
    let mut s = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:numbering xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">",
    );
    s.push_str(
        "<w:abstractNum w:abstractNumId=\"0\"><w:multiLevelType w:val=\"hybridMultilevel\"/>",
    );
    for l in 0..9u32 {
        let marker = ["\u{2022}", "\u{25E6}", "\u{25AA}"][l as usize % 3];
        let _ = write!(
            s,
            "<w:lvl w:ilvl=\"{l}\"><w:start w:val=\"1\"/><w:numFmt w:val=\"bullet\"/><w:lvlText w:val=\"{marker}\"/><w:lvlJc w:val=\"left\"/><w:pPr><w:ind w:left=\"{}\" w:hanging=\"360\"/></w:pPr></w:lvl>",
            720 + 360 * l
        );
    }
    s.push_str("</w:abstractNum><w:abstractNum w:abstractNumId=\"1\"><w:multiLevelType w:val=\"hybridMultilevel\"/>");
    for l in 0..9u32 {
        let fmt = ["decimal", "lowerLetter", "lowerRoman"][l as usize % 3];
        let _ = write!(
            s,
            "<w:lvl w:ilvl=\"{l}\"><w:start w:val=\"1\"/><w:numFmt w:val=\"{fmt}\"/><w:lvlText w:val=\"%{}.\"/><w:lvlJc w:val=\"left\"/><w:pPr><w:ind w:left=\"{}\" w:hanging=\"360\"/></w:pPr></w:lvl>",
            l + 1,
            720 + 360 * l
        );
    }
    s.push_str("</w:abstractNum><w:num w:numId=\"1\"><w:abstractNumId w:val=\"0\"/></w:num>");
    for (id, start, level) in nums {
        let _ = write!(
            s,
            "<w:num w:numId=\"{id}\"><w:abstractNumId w:val=\"1\"/><w:lvlOverride w:ilvl=\"{level}\"><w:startOverride w:val=\"{start}\"/></w:lvlOverride></w:num>"
        );
    }
    s.push_str("</w:numbering>");
    s
}

/// A document as a DOCX file's bytes.
pub fn docx(doc: &Document, _notes: &mut Vec<String>) -> anyhow::Result<Vec<u8>> {
    let mut o = DocxOut {
        rels: Vec::new(),
        media: Vec::new(),
        nums: Vec::new(),
        next_rel: 0,
        next_num: 1,
        next_doc_pr: 0,
    };
    let mut body = String::new();
    o.blocks(&doc.blocks, 0, false, None, &mut body);
    let document = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" xmlns:wp=\"http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:pic=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><w:body>{body}<w:sectPr><w:pgSz w:w=\"11906\" w:h=\"16838\"/><w:pgMar w:top=\"1440\" w:right=\"1440\" w:bottom=\"1440\" w:left=\"1440\" w:header=\"708\" w:footer=\"708\" w:gutter=\"0\"/></w:sectPr></w:body></w:document>"
    );
    let mut rels = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/><Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering\" Target=\"numbering.xml\"/>",
    );
    for (id, target, external) in &o.rels {
        let kind = if *external { "hyperlink" } else { "image" };
        let mode = if *external {
            " TargetMode=\"External\""
        } else {
            ""
        };
        let _ = write!(
            rels,
            "<Relationship Id=\"{id}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/{kind}\" Target=\"{}\"{mode}/>",
            xml_esc(target)
        );
    }
    rels.push_str("</Relationships>");
    let title = xml_esc(&doc.title);
    let core = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:dcterms=\"http://purl.org/dc/terms/\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"><dc:title>{title}</dc:title><dc:creator>rustyfiles</dc:creator></cp:coreProperties>"
    );
    let content_types = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Default Extension=\"png\" ContentType=\"image/png\"/><Default Extension=\"jpg\" ContentType=\"image/jpeg\"/><Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/><Override PartName=\"/word/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml\"/><Override PartName=\"/word/numbering.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml\"/><Override PartName=\"/docProps/core.xml\" ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/></Types>";
    let root_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/><Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties\" Target=\"docProps/core.xml\"/></Relationships>";

    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let deflated = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut put =
        |name: &str, data: &[u8], opts: zip::write::SimpleFileOptions| -> anyhow::Result<()> {
            zip.start_file(name, opts)?;
            zip.write_all(data)?;
            Ok(())
        };
    put("[Content_Types].xml", content_types.as_bytes(), deflated)?;
    put("_rels/.rels", root_rels.as_bytes(), deflated)?;
    put("word/document.xml", document.as_bytes(), deflated)?;
    put("word/_rels/document.xml.rels", rels.as_bytes(), deflated)?;
    put("word/styles.xml", DOCX_STYLES.as_bytes(), deflated)?;
    put(
        "word/numbering.xml",
        docx_numbering(&o.nums).as_bytes(),
        deflated,
    )?;
    put("docProps/core.xml", core.as_bytes(), deflated)?;
    for (name, data) in &o.media {
        // (pictures are compressed already)
        put(name, data, stored)?;
    }
    Ok(zip.finish()?.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::spans_text;
    use crate::doc_read;

    fn sample() -> Document {
        doc_read::markdown(
            "# Başlık İğş\n\nBir **kalın**, *eğik* ve `kod` ile [bağlantı](https://example.com/a).\nİkinci satır.\n\n- bir\n- iki\n  1. alt bir\n  2. alt iki\n\n3. üç\n4. dört\n\n```\nlet x = 1;\n```\n\n> alıntı\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\n",
            None,
        )
    }

    fn texts(doc: &Document) -> Vec<String> {
        fn walk(b: &Block, out: &mut Vec<String>) {
            match b {
                Block::Heading(_, s) | Block::Para(s) => out.push(spans_text(s)),
                Block::Code(c) => out.push(c.clone()),
                Block::Quote(i) => i.iter().for_each(|b| walk(b, out)),
                Block::List { items, .. } => items.iter().flatten().for_each(|b| walk(b, out)),
                Block::Table { rows, .. } => {
                    rows.iter().flatten().for_each(|c| out.push(spans_text(c)))
                }
                _ => {}
            }
        }
        let mut v = Vec::new();
        doc.blocks.iter().for_each(|b| walk(b, &mut v));
        v
    }

    #[test]
    fn docx_written_by_us_is_read_back_by_us() {
        let d = sample();
        let mut notes = Vec::new();
        let bytes = docx(&d, &mut notes).unwrap();
        let back = doc_read::docx(&bytes).unwrap();
        assert_eq!(texts(&d), texts(&back), "the same text, in the same order");
        assert!(matches!(&back.blocks[0], Block::Heading(1, _)));
        let Block::Para(p) = &back.blocks[1] else {
            panic!("{:?}", back.blocks[1])
        };
        assert!(p.iter().any(|s| s.bold && s.text == "kalın"));
        assert!(p.iter().any(|s| s.italic && s.text == "eğik"));
        assert!(p.iter().any(|s| s.code && s.text == "kod"));
        assert!(
            p.iter()
                .any(|s| s.link.as_deref() == Some("https://example.com/a"))
        );
        assert!(
            back.blocks
                .iter()
                .any(|b| matches!(b, Block::Table { rows, .. } if rows.len() == 2))
        );
        let lists: Vec<_> = back
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::List { .. }))
            .collect();
        assert_eq!(lists.len(), 2, "a bulleted list and a numbered one");
        let Block::List {
            ordered: false,
            items,
            ..
        } = lists[0]
        else {
            panic!()
        };
        assert!(
            matches!(items[1].last(), Some(Block::List { ordered: true, items, .. }) if items.len() == 2),
            "the nested numbered list"
        );
    }

    #[test]
    fn markdown_written_by_us_reads_back_the_same() {
        let d = sample();
        let md = markdown(&d, &mut Vec::new());
        let back = doc_read::markdown(&md, None);
        assert_eq!(texts(&d), texts(&back), "{md}");
    }

    #[test]
    fn markdown_escapes_what_would_be_read_as_markdown() {
        let d = Document {
            blocks: vec![
                Block::Para(vec![Span::plain("1. not a list *nor* [this](x) # no")]),
                Block::Para(vec![Span::plain("- dash first")]),
            ],
            ..Document::default()
        };
        let md = markdown(&d, &mut Vec::new());
        let back = doc_read::markdown(&md, None);
        assert_eq!(texts(&d), texts(&back), "{md}");
        assert_eq!(back.blocks.len(), 2);
        assert!(back.blocks.iter().all(|b| matches!(b, Block::Para(_))));
    }

    #[test]
    fn html_and_txt_carry_the_words() {
        let d = sample();
        let h = html(&d);
        assert!(
            h.contains("<h1>Başlık İğş</h1>")
                && h.contains("<strong>kalın</strong>")
                && h.contains("<a href=\"https://example.com/a\">")
        );
        let back = doc_read::html(&h, None);
        assert_eq!(texts(&d), texts(&back));
        let t = txt(&d, &mut Vec::new());
        assert!(t.starts_with("Başlık İğş\n\nBir kalın, eğik ve kod ile bağlantı (https://example.com/a). İkinci satır.\n"), "{t}");
        assert!(t.contains("- iki\n  1. alt bir\n  2. alt iki\n"), "{t}");
    }

    #[test]
    fn a_picture_travels_to_docx_and_html_and_is_counted_for_text() {
        // a 2x2 PNG made here
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(2, 2, image::Rgba([200, 30, 30, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let img = doc_read::image_from_bytes(png.into_inner(), "red").unwrap();
        let d = Document {
            blocks: vec![
                Block::Para(vec![Span::plain("before")]),
                Block::Image(img.clone()),
            ],
            ..Document::default()
        };
        let back = doc_read::docx(&docx(&d, &mut Vec::new()).unwrap()).unwrap();
        assert!(
            matches!(back.blocks.last(), Some(Block::Image(i)) if i.width == 2 && i.height == 2)
        );
        assert!(html(&d).contains("data:image/png;base64,"));
        let mut notes = Vec::new();
        let t = txt(&d, &mut notes);
        assert!(t.contains("[red]"));
        assert_eq!(notes, ["1 picture is not carried into plain text"]);
    }
}
