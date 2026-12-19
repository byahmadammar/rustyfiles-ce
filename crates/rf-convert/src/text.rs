//! Text files into one another: plain text, Markdown and HTML (the converter's next easy step after pictures; asked for on Discord,
//! 2026-12-05: "txt to .md"). Everything here is pure Rust and works on the text alone:
//!
//! * text → Markdown: the same text, with Markdown's own signs escaped and each line break kept, so that it reads back as it was;
//! * text → HTML, Markdown → HTML: a whole page (UTF-8, the file's name as its title); Markdown as GitHub writes it (tables, task
//!   lists, strikethrough). HTML written inside the Markdown is kept, as GitHub shows it (a README's centred logo), but the page
//!   says that no script of it may run (a Content-Security-Policy), and `javascript:` links are not made;
//! * Markdown → text, HTML → text: the words, with the paragraphs, headings, list items and table rows on lines of their own.
//!
//! HTML → Markdown is not offered: a page's layout rarely comes back as Markdown, and a rough one would be called a conversion.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// A text format the converter reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextFormat {
    Txt,
    Md,
    Html,
}

/// A text file larger than this is not converted (it is read whole).
pub const MAX_TEXT_BYTES: u64 = 64 * 1024 * 1024;

impl TextFormat {
    pub const ALL: [TextFormat; 3] = [TextFormat::Txt, TextFormat::Md, TextFormat::Html];

    /// The format of an extension (lower case, no dot).
    pub fn of_ext(ext: &str) -> Option<TextFormat> {
        match ext {
            "txt" | "text" => Some(TextFormat::Txt),
            "md" | "markdown" => Some(TextFormat::Md),
            "html" | "htm" => Some(TextFormat::Html),
            _ => None,
        }
    }

    /// The extension a new file of this format gets.
    pub fn ext(self) -> &'static str {
        match self {
            TextFormat::Txt => "txt",
            TextFormat::Md => "md",
            TextFormat::Html => "html",
        }
    }

    /// The name shown in the menu.
    pub fn label(self) -> &'static str {
        match self {
            TextFormat::Txt => "TXT",
            TextFormat::Md => "Markdown",
            TextFormat::Html => "HTML",
        }
    }

    /// What a file of this format can be turned into.
    fn targets(self) -> &'static [TextFormat] {
        match self {
            TextFormat::Txt => &[TextFormat::Md, TextFormat::Html],
            TextFormat::Md => &[TextFormat::Html, TextFormat::Txt],
            TextFormat::Html => &[TextFormat::Txt],
        }
    }
}

/// The targets to offer for a selection of files with these extensions (lower case, no dot): the ones every file can be turned into.
/// Nothing when the selection is empty or one of the files is no text file of these formats.
pub fn text_targets<'a>(exts: impl IntoIterator<Item = &'a str>) -> Vec<TextFormat> {
    let mut common: Option<Vec<TextFormat>> = None;
    for ext in exts {
        let Some(f) = TextFormat::of_ext(ext) else {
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

/// A text file's bytes as text: UTF-8 (with or without its mark), or UTF-16 with its mark. Anything else is read as UTF-8 with the
/// bytes that are not replaced (a converted file then shows where they were).
pub fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    let utf16 = |rest: &[u8], le: bool| {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, false);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// `text` (of format `from`) as format `to`. `title` names an HTML page. An error for a pair that is not offered.
pub fn convert_text(
    text: &str,
    from: TextFormat,
    to: TextFormat,
    title: &str,
) -> anyhow::Result<String> {
    let text = text.replace("\r\n", "\n");
    Ok(match (from, to) {
        (TextFormat::Txt, TextFormat::Md) => plain_to_markdown(&text),
        (TextFormat::Txt, TextFormat::Html) => page(title, &plain_to_html_body(&text)),
        (TextFormat::Md, TextFormat::Html) => {
            let mut options = markdown::Options::gfm();
            // (the page itself forbids scripts: see `page`)
            options.compile.allow_dangerous_html = true;
            let body = markdown::to_html_with_options(&text, &options)
                .map_err(|m| anyhow::anyhow!("{m}"))?;
            page(title, &body)
        }
        (TextFormat::Md, TextFormat::Txt) => {
            let tree = markdown::to_mdast(&text, &markdown::ParseOptions::gfm())
                .map_err(|m| anyhow::anyhow!("{m}"))?;
            let mut out = String::new();
            md_plain(&tree, &mut out, 0);
            tidy_lines(&out)
        }
        (TextFormat::Html, TextFormat::Txt) => html_to_plain(&text),
        (a, b) => anyhow::bail!("{} cannot be turned into {}", a.label(), b.label()),
    })
}

/// One text file converted: `source` read, turned into `to`, written next to it under a free name. Gives the new file.
pub fn convert_text_file(source: &Path, to: TextFormat) -> anyhow::Result<PathBuf> {
    let from = TextFormat::of_ext(&crate::ext_of(source)).ok_or_else(|| {
        anyhow::anyhow!("{} is no text file the converter takes", source.display())
    })?;
    let size = std::fs::metadata(source)?.len();
    anyhow::ensure!(
        size <= MAX_TEXT_BYTES,
        "the file is larger than {} MB",
        MAX_TEXT_BYTES / 1024 / 1024
    );
    let text = decode_text(&std::fs::read(source)?);
    let title = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let out = convert_text(&text, from, to, &title)?;
    let dir = source
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no folder", source.display()))?;
    Ok(crate::write_new(
        dir,
        &crate::target_name(source, to.ext()),
        out.as_bytes(),
    )?)
}

/// Plain text that reads back the same as Markdown: the signs Markdown acts on are escaped, a line that would start a heading, a
/// quote or a list is escaped at its start, and every line break inside a paragraph is kept (a backslash at its end).
fn plain_to_markdown(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    for (i, line) in lines.iter().enumerate() {
        let mut esc = String::with_capacity(line.len());
        for c in line.chars() {
            if matches!(
                c,
                '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '~'
            ) {
                esc.push('\\');
            }
            esc.push(c);
        }
        // a line's start that would make it a heading, a list item or a rule
        let lead = esc.len() - esc.trim_start().len();
        let (pad, rest) = esc.split_at(lead);
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        let rest = if rest.starts_with(['#', '-', '+', '=']) {
            format!("\\{rest}")
        } else if digits > 0 && rest[digits..].starts_with(['.', ')']) {
            format!("{}\\{}", &rest[..digits], &rest[digits..])
        } else {
            rest.to_string()
        };
        // (four spaces of indent would make a code block: Markdown's non-breaking spaces keep the indent as it was)
        let pad = if lead >= 4 {
            pad.replace(' ', "&#32;")
        } else {
            pad.to_string()
        };
        out.push_str(&pad);
        out.push_str(&rest);
        let next_blank = lines.get(i + 1).is_none_or(|l| l.trim().is_empty());
        if i + 1 < lines.len() {
            // a line inside a paragraph: a hard break keeps it a line of its own
            if !line.trim().is_empty() && !next_blank {
                out.push('\\');
            }
            out.push('\n');
        }
    }
    out
}

/// Plain text as an HTML page's body: the paragraphs (between empty lines) as `<p>`, their lines kept with `<br>`.
fn plain_to_html_body(text: &str) -> String {
    let mut out = String::new();
    for para in text
        .split("\n\n")
        .map(|p| p.trim_matches('\n'))
        .filter(|p| !p.trim().is_empty())
    {
        out.push_str("<p>");
        out.push_str(&escape_html(para).replace('\n', "<br>\n"));
        out.push_str("</p>\n");
    }
    out
}

pub(crate) fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

/// A whole HTML page around `body`, readable on its own (a narrow column, the system's font). No script, plug-in or frame runs in
/// it, whatever the body holds.
pub(crate) fn page(title: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<meta http-equiv=\"Content-Security-Policy\" content=\"script-src 'none'; object-src 'none'; frame-src 'none'; base-uri 'none'\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>{}</title>\n<style>\nbody {{ font-family: system-ui, sans-serif; max-width: 46em; margin: 2em auto; padding: 0 1em; line-height: 1.55; }}\npre, code {{ font-family: ui-monospace, Consolas, monospace; }}\npre {{ overflow-x: auto; padding: .8em; background: #f4f4f4; }}\ntable {{ border-collapse: collapse; }}\nth, td {{ border: 1px solid #ccc; padding: .3em .6em; }}\nimg {{ max-width: 100%; }}\n</style>\n</head>\n<body>\n{}</body>\n</html>\n",
        escape_html(title),
        body
    )
}

/// The words of a Markdown tree as plain text: block things on lines of their own, list items with a dash or their number, a link's
/// address after its words when they differ, a picture as its description.
fn md_plain(node: &markdown::mdast::Node, out: &mut String, depth: usize) {
    use markdown::mdast::Node;
    let kids = |out: &mut String, depth: usize| {
        for c in node.children().into_iter().flatten() {
            md_plain(c, out, depth);
        }
    };
    let block_end = |out: &mut String| {
        if !out.ends_with("\n\n") {
            out.push_str(if out.ends_with('\n') { "\n" } else { "\n\n" });
        }
    };
    match node {
        Node::Text(t) => out.push_str(&t.value),
        Node::InlineCode(c) => out.push_str(&c.value),
        Node::InlineMath(m) => out.push_str(&m.value),
        Node::Break(_) => out.push('\n'),
        Node::Code(c) => {
            out.push_str(&c.value);
            block_end(out);
        }
        Node::Math(m) => {
            out.push_str(&m.value);
            block_end(out);
        }
        // HTML written in the Markdown: its words (a README's centred heading), a line of its own when it is a block of lines
        Node::Html(h) => {
            let v = h.value.trim();
            if v.eq_ignore_ascii_case("<br>")
                || v.eq_ignore_ascii_case("<br/>")
                || v.eq_ignore_ascii_case("<br />")
            {
                out.push('\n');
            } else {
                let words = html_to_plain(v);
                out.push_str(words.trim_end());
                if h.value.contains('\n') && !words.trim().is_empty() {
                    block_end(out);
                }
            }
        }
        Node::Yaml(_) | Node::Toml(_) | Node::Definition(_) => {}
        Node::Image(i) => out.push_str(&i.alt),
        Node::ImageReference(i) => out.push_str(&i.alt),
        Node::Link(l) => {
            let at = out.len();
            kids(out, depth);
            let words = out[at..].to_string();
            let bare = l.url.trim_start_matches("mailto:");
            if !l.url.is_empty() && words.trim() != bare && !l.url.starts_with('#') {
                let _ = write!(out, " ({})", l.url);
            }
        }
        Node::ThematicBreak(_) => {
            out.push_str("----------");
            block_end(out);
        }
        Node::List(list) => {
            let mut n = list.start.unwrap_or(1);
            for item in &list.children {
                out.push_str(&"  ".repeat(depth));
                if list.ordered {
                    let _ = write!(out, "{n}. ");
                    n += 1;
                } else {
                    out.push_str("- ");
                }
                if let Node::ListItem(li) = item {
                    if let Some(done) = li.checked {
                        out.push_str(if done { "[x] " } else { "[ ] " });
                    }
                    let mut inner = String::new();
                    for c in &li.children {
                        md_plain(c, &mut inner, depth + 1);
                    }
                    // (a list item's paragraphs are not apart: the item is one line, its own list under it)
                    let inner = inner.replace("\n\n", "\n");
                    out.push_str(inner.trim_end_matches('\n'));
                    out.push('\n');
                } else {
                    md_plain(item, out, depth + 1);
                }
            }
            if depth == 0 {
                block_end(out);
            }
        }
        Node::TableRow(_) => {
            let cells: Vec<String> = node
                .children()
                .into_iter()
                .flatten()
                .map(|c| {
                    let mut s = String::new();
                    md_plain(c, &mut s, depth);
                    s.trim().to_string()
                })
                .collect();
            out.push_str(&cells.join("\t"));
            out.push('\n');
        }
        Node::Table(_) => {
            kids(out, depth);
            block_end(out);
        }
        Node::Paragraph(_)
        | Node::Heading(_)
        | Node::Blockquote(_)
        | Node::FootnoteDefinition(_) => {
            kids(out, depth);
            block_end(out);
        }
        _ => kids(out, depth),
    }
}

/// Lines with their trailing spaces taken off, never more than one empty line between two, and one line end at the close.
fn tidy_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for line in s.split('\n') {
        let line = line.trim_end();
        if line.is_empty() {
            blank += 1;
            if blank > 1 || out.is_empty() {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

/// The words of an HTML page as plain text: what is in `<script>`, `<style>`, `<head>` and comments is left out, block elements
/// (paragraphs, headings, list items, table rows, `<br>`) end their line, table cells are apart by a tab, the usual character
/// references are read. Spaces and line ends inside the text count as one space, except inside `<pre>`.
fn html_to_plain(html: &str) -> String {
    const BLOCKS: &[&str] = &[
        "p",
        "div",
        "br",
        "hr",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "li",
        "ul",
        "ol",
        "tr",
        "table",
        "blockquote",
        "pre",
        "section",
        "article",
        "header",
        "footer",
        "nav",
        "aside",
        "main",
        "figure",
        "figcaption",
        "dl",
        "dt",
        "dd",
        "address",
        "form",
        "fieldset",
        "details",
        "summary",
    ];
    const SKIP: &[&str] = &[
        "script", "style", "head", "noscript", "template", "svg", "title",
    ];
    let mut out = String::with_capacity(html.len() / 2);
    let mut rest = html;
    let mut pre = 0usize;
    let mut skip: Option<String> = None;
    let push_text = |out: &mut String, text: &str, pre: bool| {
        let text = decode_entities(text);
        if pre {
            out.push_str(&text);
            return;
        }
        for (i, word) in text.split_whitespace().enumerate() {
            let starts_space = i > 0 || text.starts_with(char::is_whitespace);
            if starts_space && !out.is_empty() && !out.ends_with([' ', '\n', '\t']) {
                out.push(' ');
            }
            out.push_str(word);
        }
        if text.ends_with(char::is_whitespace) && !text.trim().is_empty() {
            out.push(' ');
        }
    };
    while !rest.is_empty() {
        let Some(lt) = rest.find('<') else {
            if skip.is_none() {
                push_text(&mut out, rest, pre > 0);
            }
            break;
        };
        if skip.is_none() {
            push_text(&mut out, &rest[..lt], pre > 0);
        }
        rest = &rest[lt..];
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after.find("-->").map_or("", |e| &after[e + 3..]);
            continue;
        }
        let Some(gt) = rest.find('>') else { break };
        let tag = &rest[1..gt];
        rest = &rest[gt + 1..];
        let closing = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        if let Some(s) = &skip {
            if closing && name == *s {
                skip = None;
            }
            continue;
        }
        if !closing && SKIP.contains(&name.as_str()) && !tag.ends_with('/') {
            skip = Some(name);
            continue;
        }
        if name == "pre" {
            pre = if closing {
                pre.saturating_sub(1)
            } else {
                pre + 1
            };
        }
        if name == "td" || name == "th" {
            if closing {
                out.push('\t');
            }
            continue;
        }
        if name == "li" && !closing {
            if !out.ends_with('\n') && !out.is_empty() {
                out.push('\n');
            }
            out.push_str("- ");
            continue;
        }
        if BLOCKS.contains(&name.as_str()) {
            while out.ends_with([' ', '\t']) {
                out.pop();
            }
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            // (a paragraph, heading or table ends with an empty line after it)
            if closing
                && matches!(
                    name.as_str(),
                    "p" | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "table"
                        | "blockquote"
                        | "pre"
                        | "ul"
                        | "ol"
                )
            {
                out.push('\n');
            }
        }
    }
    tidy_lines(&out)
}

/// The character references of HTML that pages use: the five of XML, `&nbsp;` and a few typographic ones by name, and every one by
/// number. An unknown one stays as written.
pub(crate) fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let end = rest[1..].find(';').map(|e| e + 1).filter(|&e| e <= 12);
        let Some(end) = end else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..end];
        let ch = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            "mdash" => Some('—'),
            "ndash" => Some('–'),
            "hellip" => Some('…'),
            "laquo" => Some('«'),
            "raquo" => Some('»'),
            "ldquo" => Some('“'),
            "rdquo" => Some('”'),
            "lsquo" => Some('‘'),
            "rsquo" => Some('’'),
            "copy" => Some('©'),
            "reg" => Some('®'),
            "euro" => Some('€'),
            n if n.starts_with("#x") || n.starts_with("#X") => u32::from_str_radix(&n[2..], 16)
                .ok()
                .and_then(char::from_u32),
            n if n.starts_with('#') => n[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        if name == "shy" {
            // (a soft hyphen: only a place where a word may break)
            rest = &rest[end + 1..];
            continue;
        }
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selection_gets_the_targets_every_file_has() {
        assert_eq!(text_targets(["txt"]), [TextFormat::Md, TextFormat::Html]);
        assert_eq!(
            text_targets(["md", "markdown"]),
            [TextFormat::Html, TextFormat::Txt]
        );
        assert_eq!(
            text_targets(["txt", "md"]),
            [TextFormat::Html],
            "the one both have"
        );
        assert_eq!(text_targets(["htm"]), [TextFormat::Txt]);
        assert!(text_targets(["txt", "png"]).is_empty());
        assert!(text_targets([]).is_empty());
    }

    #[test]
    fn text_bytes_are_read_with_or_without_a_mark() {
        assert_eq!(decode_text(b"\xEF\xBB\xBF\xC3\xA7ay"), "çay");
        assert_eq!(decode_text("çay".as_bytes()), "çay");
        assert_eq!(decode_text(&[0xFF, 0xFE, b'a', 0, 0xE7, 0]), "aç");
        assert_eq!(decode_text(&[0xFE, 0xFF, 0, b'a']), "a");
    }

    #[test]
    fn plain_text_as_markdown_reads_back_the_same() {
        let text = "# not a heading\n- not a list\n1. not numbered\nsome *stars* and _under_ [box] <tag>\nnext line\n\nnew paragraph\n    indented";
        let md = convert_text(text, TextFormat::Txt, TextFormat::Md, "t").unwrap();
        // what Markdown shows is the text again: every line, every sign
        let back = convert_text(&md, TextFormat::Md, TextFormat::Txt, "t").unwrap();
        let want = "# not a heading\n- not a list\n1. not numbered\nsome *stars* and _under_ [box] <tag>\nnext line\n\nnew paragraph\n    indented\n";
        assert_eq!(back, want, "{md}");
    }

    #[test]
    fn markdown_becomes_a_page_and_its_words() {
        let md = "# Title\n\nSome **bold** and a [link](https://example.com).\n\n- one\n- [x] two\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n<script>alert(1)</script>\n";
        let html = convert_text(md, TextFormat::Md, TextFormat::Html, "My <notes>").unwrap();
        assert!(html.starts_with("<!DOCTYPE html>") && html.contains("<meta charset=\"utf-8\">"));
        assert!(html.contains("<title>My &lt;notes&gt;</title>"));
        assert!(
            html.contains("<h1>Title</h1>")
                && html.contains("<strong>bold</strong>")
                && html.contains("<table>")
        );
        assert!(
            html.contains(
                "<meta http-equiv=\"Content-Security-Policy\" content=\"script-src 'none';"
            ),
            "no script of the Markdown runs"
        );
        let txt = convert_text(md, TextFormat::Md, TextFormat::Txt, "").unwrap();
        assert_eq!(
            txt,
            "Title\n\nSome bold and a link (https://example.com).\n\n- one\n- [x] two\n\na\tb\n1\t2\n"
        );
        // a README's HTML heading gives its words
        let readme = "<p align=\"center\">\n  <b>A file manager.</b><br>\n  Written in Rust.\n</p>\n\nText.\n";
        assert_eq!(
            convert_text(readme, TextFormat::Md, TextFormat::Txt, "").unwrap(),
            "A file manager.\nWritten in Rust.\n\nText.\n"
        );
    }

    #[test]
    fn plain_text_as_a_page_keeps_its_paragraphs_and_lines() {
        let html = convert_text(
            "a < b\nnext\r\n\r\nsecond",
            TextFormat::Txt,
            TextFormat::Html,
            "x",
        )
        .unwrap();
        assert!(
            html.contains("<p>a &lt; b<br>\nnext</p>\n<p>second</p>"),
            "{html}"
        );
    }

    #[test]
    fn a_page_becomes_its_words() {
        let html = "<html><head><title>T</title><style>p{color:red}</style></head><body>\n<h1>Head&shy;ing</h1><p>One   two\n three &amp; four&nbsp;five &#8364; &#x41;</p>\
            <!-- gone --><script>var x = '<p>';</script><ul><li>a</li><li>b <b>bold</b></li></ul><table><tr><td>1</td><td>2</td></tr></table>\
            <pre>  keep\n    this</pre>after<br>line</body></html>";
        assert_eq!(
            html_to_plain(html),
            // (a non-breaking space is a space in plain text)
            "Heading\n\nOne two three & four five € A\n\n- a\n- b bold\n\n1\t2\n\n  keep\n    this\n\nafter\nline\n"
        );
    }

    #[test]
    fn a_pair_that_is_not_offered_is_an_error() {
        assert!(convert_text("x", TextFormat::Html, TextFormat::Md, "").is_err());
        assert!(convert_text("x", TextFormat::Txt, TextFormat::Txt, "").is_err());
    }

    #[test]
    fn a_text_file_is_written_beside_itself_and_never_over_another() {
        let dir = std::env::temp_dir().join(format!("rf-text-convert-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("notes.md");
        std::fs::write(&src, "# Hi\n").unwrap();
        std::fs::write(dir.join("notes.html"), "taken").unwrap();
        let made = convert_text_file(&src, TextFormat::Html).unwrap();
        assert_eq!(made, dir.join("notes (2).html"));
        assert!(
            std::fs::read_to_string(&made)
                .unwrap()
                .contains("<h1>Hi</h1>")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("notes.html")).unwrap(),
            "taken"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
