//! Right-to-left paragraphs, headings and lists of a Markdown text (Hebrew, Arabic, Persian), drawn by rustyfiles instead of
//! the toolkit's text view.
//!
//! WHY: the toolkit lays every paragraph out with a left-to-right base direction and left alignment, so a Hebrew sentence ended
//! with its full stop, brackets and numbers on the wrong side; and it wraps a paragraph by walking the glyphs in the order they
//! are drawn (gpui-pre's `compute_wrap_boundaries`), which for a right-to-left run is the reverse of the reading order: a long
//! Hebrew list item came out as an empty row and a stray letter. The toolkit's Markdown view takes plugins for whole blocks, so
//! a paragraph, heading or list whose first strong letter is right-to-left (Unicode's rule for a paragraph, as in the text
//! viewer) becomes a block of ours: its text is cut into rows here, in reading order, and each row is laid out between RLE and
//! PDF and drawn against the right edge. So does a table whose text reads right to left (its columns from the right, each cell
//! such a paragraph). In a text that has right-to-left letters, its other paragraphs, headings, lists, tables and code blocks
//! are ours as well (drawn as the toolkit draws them), so that a selection can run through all of them. Everything else stays
//! with the toolkit.
//!
//! Selecting: the toolkit takes a plugin's block whole (once a drag crosses it, and with Ctrl+A). So each paragraph of ours
//! takes part in the window's text selection on its own (a public toolkit API: `TextSelectionHandle`), and works out which
//! letters a drag covers from where it drew them: a drag inside our text, or from one of our paragraphs to another, selects
//! letter by letter, and a double click takes a word, a triple click the paragraph. A drag that starts or ends in a block the
//! toolkit draws (a picture, a paragraph with a picture in it) leaves ours to the toolkit, which takes them whole. Copying
//! gives the plain text, without the invisible direction marks.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

use gpui_kit::component::text::{
    MarkdownExtensions, MarkdownNode, MarkdownParseContext, markdown_ast as md,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use unicode_bidi::{BidiClass, bidi_class};
use unicode_segmentation::UnicodeSegmentation;

/// The name of our blocks for the toolkit.
const NAME: &str = "rf-rtl";
/// Right-to-left embedding (RLE) and its end (PDF): the text between them is laid out right to left. Not the isolate pair: the
/// text layout leaves the base direction left to right with that (see the text viewer).
const RLE: &str = "\u{202B}";
const PDF: &str = "\u{202C}";
/// The list markers by depth, as the toolkit draws them.
const BULLETS: [&str; 5] = ["•", "◦", "▪", "‣", "⁃"];

/// How a piece of text is marked in the Markdown source.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(crate) struct Marks {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    /// The number of the link (in [`Rich::links`]) the piece belongs to.
    link: Option<usize>,
}

/// The text of a paragraph or heading with its marks: `spans` cover `text` from start to end, in order; a hard line break is a
/// `\n` in `text`.
#[derive(Clone, Default, PartialEq, Debug)]
pub(crate) struct Rich {
    text: String,
    spans: Vec<(Range<usize>, Marks)>,
    links: Vec<String>,
    /// Where the paragraph starts in the Markdown source: the order of our paragraphs in the window's selection.
    at: usize,
}

impl Rich {
    fn push(&mut self, s: &str, marks: Marks) {
        if s.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(s);
        match self.spans.last_mut() {
            Some((r, m)) if *m == marks && r.end == start => r.end = self.text.len(),
            _ => self.spans.push((start..self.text.len(), marks)),
        }
    }

    /// The text of the inline nodes of a paragraph or heading.
    fn of(nodes: &[md::Node]) -> Self {
        let mut rich = Rich::default();
        rich.walk(nodes, Marks::default());
        // (the spaces around a hard break and at the ends would stand at a row's edge)
        let trimmed = rich.text.trim_end().len();
        rich.text.truncate(trimmed);
        rich.spans.retain_mut(|(r, _)| {
            r.end = r.end.min(trimmed);
            r.start < r.end
        });
        rich
    }

    fn walk(&mut self, nodes: &[md::Node], marks: Marks) {
        for node in nodes {
            match node {
                // a soft line break inside a paragraph reads as a space, as the toolkit draws it
                md::Node::Text(t) => self.push(&t.value.replace(['\r', '\n'], " "), marks),
                md::Node::Strong(s) => self.walk(
                    &s.children,
                    Marks {
                        bold: true,
                        ..marks
                    },
                ),
                md::Node::Emphasis(e) => self.walk(
                    &e.children,
                    Marks {
                        italic: true,
                        ..marks
                    },
                ),
                md::Node::Delete(d) => self.walk(
                    &d.children,
                    Marks {
                        strike: true,
                        ..marks
                    },
                ),
                md::Node::InlineCode(c) => self.push(
                    &c.value,
                    Marks {
                        code: true,
                        ..marks
                    },
                ),
                md::Node::InlineMath(m) => self.push(
                    &m.value,
                    Marks {
                        code: true,
                        ..marks
                    },
                ),
                md::Node::Link(l) => {
                    let k = self.links.len();
                    self.links.push(l.url.clone());
                    self.walk(
                        &l.children,
                        Marks {
                            link: Some(k),
                            ..marks
                        },
                    );
                }
                md::Node::Image(i) => self.push(&i.alt, marks),
                md::Node::ImageReference(i) => self.push(&i.alt, marks),
                md::Node::Break(_) => self.push("\n", marks),
                md::Node::FootnoteReference(f) => self.push(
                    &format!("[{}]", f.label.as_deref().unwrap_or(&f.identifier)),
                    marks,
                ),
                // a tag inside the text (`<sub>`, `<br>`) is left out; its text, if any, comes as text nodes of its own
                md::Node::Html(_) => {}
                other => {
                    if let Some(children) = other.children() {
                        self.walk(children, marks);
                    }
                }
            }
        }
    }

    fn is_rtl(&self) -> bool {
        crate::rtl::first_strong_is_rtl(&self.text)
    }

    /// The paragraph's text with where it starts in the source.
    fn of_at(nodes: &[md::Node], at: usize) -> Self {
        Rich {
            at,
            ..Rich::of(nodes)
        }
    }
}

/// One of our blocks.
#[derive(Clone, PartialEq, Debug)]
pub(crate) enum Block {
    Para(Arc<Rich>),
    /// `first`: nothing stands above it, so it takes no gap above.
    Heading {
        level: u8,
        text: Arc<Rich>,
        first: bool,
    },
    List(List),
    /// A table: its rows of cells, the header first.
    Table(Vec<Vec<Arc<Rich>>>),
    /// A code block: its text (lines laid out left to right, as the toolkit lays them out) and its language.
    Code {
        text: Arc<Rich>,
        lang: Option<String>,
    },
}

#[derive(Clone, PartialEq, Debug)]
pub(crate) struct List {
    ordered: bool,
    start: Option<u32>,
    depth: usize,
    items: Vec<Item>,
}

/// A list item: its paragraphs and the lists inside it.
#[derive(Clone, PartialEq, Debug)]
pub(crate) struct Item {
    checked: Option<bool>,
    blocks: Vec<Block>,
}

impl List {
    /// A list we can draw: its items hold only paragraphs, code blocks and lists. Anything else in it (a quote, a table) leaves
    /// the list to the toolkit, its right-to-left paragraphs still ours.
    fn of(list: &md::List, depth: usize) -> Option<Self> {
        let mut items = Vec::with_capacity(list.children.len());
        for item in &list.children {
            let md::Node::ListItem(item) = item else {
                return None;
            };
            let mut blocks = Vec::with_capacity(item.children.len());
            for child in &item.children {
                blocks.push(match child {
                    md::Node::Paragraph(p) => Block::Para(Arc::new(Rich::of_at(
                        &p.children,
                        p.position.as_ref().map_or(0, |p| p.start.offset),
                    ))),
                    md::Node::List(l) => Block::List(List::of(l, depth + 1)?),
                    md::Node::Code(c) => code_of(c),
                    _ => return None,
                });
            }
            items.push(Item {
                checked: item.checked,
                blocks,
            });
        }
        Some(List {
            ordered: list.ordered,
            start: list.start,
            depth,
            items,
        })
    }

    /// Whether the list reads right to left: its first item's text does.
    fn is_rtl(&self) -> bool {
        match self.items.first().and_then(|i| i.blocks.first()) {
            Some(Block::Para(r)) => r.is_rtl(),
            Some(Block::List(l)) => l.is_rtl(),
            _ => false,
        }
    }

    /// The marker of item `ix`, as the toolkit makes it: a number (a letter in a nested list) or a bullet by depth.
    fn marker(&self, ix: usize) -> String {
        if let Some(checked) = self.items[ix].checked {
            return if checked { "☑" } else { "☐" }.to_string();
        }
        if !self.ordered {
            return BULLETS[self.depth.min(BULLETS.len() - 1)].to_string();
        }
        let n = self.start.unwrap_or(1).saturating_add(ix as u32);
        let label = if self.depth == 0 || self.start == Some(0) {
            n.to_string()
        } else {
            let first = if self.depth == 1 { b'A' } else { b'a' };
            let (mut rest, mut letters) = (n, Vec::new());
            while rest > 0 {
                rest -= 1;
                letters.push((first + (rest % 26) as u8) as char);
                rest /= 26;
            }
            letters.into_iter().rev().collect()
        };
        // (in a right-to-left list laid out right to left: the full stop stands left of the number, as a Hebrew reader expects)
        if self.is_rtl() {
            format!("{RLE}{label}.{PDF}")
        } else {
            format!("{label}.")
        }
    }
}

impl Block {
    /// The text that copying the block gives: its paragraphs line by line, no marks.
    fn plain(&self) -> String {
        let mut out = String::new();
        self.plain_into(&mut out);
        out.truncate(out.trim_end_matches('\n').len());
        out
    }

    /// Moves the blocks' places in the source by `by` (the toolkit parses a part of a text with the offsets of that part).
    fn shift(&mut self, by: usize) {
        match self {
            Block::Para(r) | Block::Heading { text: r, .. } => Arc::make_mut(r).at += by,
            Block::List(l) => l
                .items
                .iter_mut()
                .flat_map(|i| &mut i.blocks)
                .for_each(|b| b.shift(by)),
            Block::Table(rows) => rows
                .iter_mut()
                .flatten()
                .for_each(|c| Arc::make_mut(c).at += by),
            Block::Code { text, .. } => Arc::make_mut(text).at += by,
        }
    }

    fn plain_into(&self, out: &mut String) {
        match self {
            Block::Para(r) | Block::Heading { text: r, .. } | Block::Code { text: r, .. } => {
                out.push_str(&r.text);
                out.push('\n');
            }
            Block::List(l) => l
                .items
                .iter()
                .flat_map(|i| &i.blocks)
                .for_each(|b| b.plain_into(out)),
            // (a row a line, its cells between tabs, as a table is pasted into a spreadsheet)
            Block::Table(rows) => rows.iter().for_each(|row| {
                out.push_str(
                    &row.iter()
                        .map(|c| c.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\t"),
                );
                out.push('\n');
            }),
        }
    }
}

/// The block of ours a Markdown node becomes, if it reads right to left.
pub(crate) fn block_of(node: &md::Node, source_before: &str) -> Option<Block> {
    match node {
        md::Node::Paragraph(p) => Some(Rich::of_at(
            &p.children,
            p.position.as_ref().map_or(0, |p| p.start.offset),
        ))
        .filter(Rich::is_rtl)
        .map(|r| Block::Para(Arc::new(r))),
        md::Node::Heading(h) => Some(Rich::of_at(
            &h.children,
            h.position.as_ref().map_or(0, |p| p.start.offset),
        ))
        .filter(Rich::is_rtl)
        .map(|r| Block::Heading {
            level: h.depth,
            text: Arc::new(r),
            first: source_before.trim().is_empty(),
        }),
        md::Node::List(l) => List::of(l, 0).filter(List::is_rtl).map(Block::List),
        md::Node::Table(t) => {
            let rows = table_of(t);
            table_is_rtl(&rows).then_some(Block::Table(rows))
        }
        _ => None,
    }
}

/// The rows of cells of a Markdown table.
fn table_of(t: &md::Table) -> Vec<Vec<Arc<Rich>>> {
    t.children
        .iter()
        .filter_map(|row| match row {
            md::Node::TableRow(r) => Some(
                r.children
                    .iter()
                    .filter_map(|cell| match cell {
                        md::Node::TableCell(c) => Some(Arc::new(Rich::of_at(
                            &c.children,
                            c.position.as_ref().map_or(0, |p| p.start.offset),
                        ))),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

/// Whether a table reads right to left: the first letter with a direction, cell by cell.
fn table_is_rtl(rows: &[Vec<Arc<Rich>>]) -> bool {
    rows.iter()
        .flatten()
        .find_map(|c| c.text.chars().find_map(char_rtl_strong))
        .unwrap_or(false)
}

fn char_rtl_strong(c: char) -> Option<bool> {
    match bidi_class(c) {
        BidiClass::R | BidiClass::AL => Some(true),
        BidiClass::L => Some(false),
        _ => None,
    }
}

fn code_of(c: &md::Code) -> Block {
    // (a tab as four spaces, as in the text viewer)
    let text = c.value.replace('\t', "    ");
    let rich = Rich {
        spans: vec![(0..text.len(), Marks::default())],
        text,
        links: vec![],
        at: c.position.as_ref().map_or(0, |p| p.start.offset),
    };
    Block::Code {
        text: Arc::new(rich),
        lang: c.lang.clone().filter(|l| !l.is_empty()),
    }
}

/// Whether inline nodes hold something our paragraphs do not draw (a picture, an HTML tag): such a paragraph stays the
/// toolkit's when it reads left to right.
fn has_media(nodes: &[md::Node]) -> bool {
    nodes.iter().any(|n| match n {
        md::Node::Image(_) | md::Node::ImageReference(_) | md::Node::Html(_) => true,
        other => other.children().is_some_and(|c| has_media(c)),
    })
}

/// The block of ours a Markdown node becomes in a text that has right-to-left letters (`rtl_text`): besides the right-to-left
/// blocks ([`block_of`]), its left-to-right paragraphs, headings, lists and tables and its code blocks. A drag between two of
/// our paragraphs cannot take in a block the toolkit draws between them (the toolkit's view is one participant of the window's
/// selection), so in such a text the blocks with text are all ours. In a text without right-to-left letters nothing changes.
pub(crate) fn block_of_in(node: &md::Node, source_before: &str, rtl_text: bool) -> Option<Block> {
    if let Some(block) = block_of(node, source_before) {
        return Some(block);
    }
    if !rtl_text {
        return None;
    }
    let at = node.position().map_or(0, |p| p.start.offset);
    match node {
        md::Node::Paragraph(p) if !has_media(&p.children) => {
            Some(Block::Para(Arc::new(Rich::of_at(&p.children, at))))
        }
        md::Node::Heading(h) if !has_media(&h.children) => Some(Block::Heading {
            level: h.depth,
            text: Arc::new(Rich::of_at(&h.children, at)),
            first: source_before.trim().is_empty(),
        }),
        md::Node::List(l) if !has_media(&l.children) => List::of(l, 0).map(Block::List),
        md::Node::Table(t) if !has_media(&t.children) => Some(Block::Table(table_of(t))),
        md::Node::Code(c) => Some(code_of(c)),
        _ => None,
    }
}

// The text last parsed, by its address and length, and whether it has right-to-left letters (the parser asks for each block).
thread_local! {
    static RTL_TEXT: Cell<(usize, usize, bool)> = const { Cell::new((0, 0, false)) };
}

fn has_rtl_cached(source: &str) -> bool {
    let key = (source.as_ptr() as usize, source.len());
    let (p, l, rtl) = RTL_TEXT.get();
    if (p, l) == key {
        return rtl;
    }
    let rtl = crate::rtl::has_rtl(source);
    RTL_TEXT.set((key.0, key.1, rtl));
    rtl
}

fn parse(node: &md::Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
    let start = node.position().map(|p| p.start.offset).unwrap_or(0);
    let before = if cx.offset() == 0 {
        cx.source().get(..start).unwrap_or("")
    } else {
        "x"
    };
    let mut block = block_of_in(node, before, has_rtl_cached(cx.source()))?;
    block.shift(cx.offset());
    let plain = block.plain();
    Some(
        MarkdownNode::new(NAME, block)
            .text(plain)
            .markdown(cx.node_source(node).unwrap_or_default().to_string()),
    )
}

/// The Markdown view's plugin for right-to-left blocks. One set for the whole app: the toolkit keeps a parsed text as long as
/// the plugin set it was parsed with is the same one (the parser revision is any fixed number: it tells the toolkit that our
/// parser does not change from frame to frame, so the text is not parsed again each time it is drawn).
pub(crate) fn extensions() -> MarkdownExtensions {
    static EXT: LazyLock<MarkdownExtensions> = LazyLock::new(|| {
        MarkdownExtensions::default()
            .parser_revision(0x52_544c)
            .block_parser(parse)
            .block_renderer(NAME, render)
    });
    EXT.clone()
}

/// The colours the toolkit draws rich text with (from the same theme).
#[derive(Clone, Copy)]
struct Colors {
    text: Hsla,
    link: Hsla,
    muted: Hsla,
    code_bg: Hsla,
}

impl Colors {
    fn of(window: &Window, cx: &App) -> Self {
        let theme = cx.global::<gpui_kit::component::Theme>();
        Colors {
            text: window.text_style().color,
            link: theme.link,
            muted: theme.muted_foreground,
            code_bg: theme.accent,
        }
    }
}

fn render(node: &MarkdownNode, window: &mut Window, cx: &mut App) -> AnyElement {
    let Some(block) = node.data::<Block>() else {
        return div().into_any_element();
    };
    render_block(block, Colors::of(window, cx), px(0.), None, window, cx)
}

/// Plain text (a text file in the file manager's preview pane), each line in its own direction: a line whose first strong
/// letter is right-to-left stands at the right edge and is cut into rows in reading order, as in DirectLook's text viewer; any
/// other line is drawn as before. A text without right-to-left letters is drawn as one text, as it always was.
pub(crate) fn plain_text(text: &SharedString, window: &Window, cx: &App) -> AnyElement {
    if !crate::rtl::has_rtl(text) {
        return text.clone().into_any_element();
    }
    let colors = Colors::of(window, cx);
    div()
        .w_full()
        .flex()
        .flex_col()
        .children(text.lines().map(|line| {
            if crate::rtl::first_strong_is_rtl(line) {
                let at = line.as_ptr() as usize - text.as_ptr() as usize;
                // (a tab as four spaces, as in DirectLook's text viewer: inside a right-to-left row a tab's width came out wrong and
                // the row ran past the right edge)
                let line = line.trim_end().replace('\t', "    ");
                let rich = Rich {
                    spans: vec![(0..line.len(), Marks::default())],
                    text: line,
                    links: vec![],
                    at,
                };
                RtlText::new(Arc::new(rich), colors).into_any_element()
            } else {
                // (an empty line keeps its height)
                div()
                    .child(if line.is_empty() {
                        " ".to_string()
                    } else {
                        line.to_string()
                    })
                    .into_any_element()
            }
        }))
        .into_any_element()
}

/// `up`: the gap above the block that is ours to take a selection's end (see [`RtlText::reach`]); `inside`: the direction of the
/// list the block stands in, if it does (its paragraphs stand at the list's side).
fn render_block(
    block: &Block,
    colors: Colors,
    up: Pixels,
    inside: Option<bool>,
    window: &mut Window,
    cx: &App,
) -> AnyElement {
    let body = window.text_style().font_size.to_pixels(window.rem_size());
    // (the gap the toolkit leaves below a block)
    let below = rems(0.75).to_pixels(window.rem_size());
    match block {
        Block::Para(r) => RtlText::new(r.clone(), colors)
            .right(inside.unwrap_or(r.is_rtl()))
            .reach(up, below)
            .into_any_element(),
        Block::Heading { level, text, first } => {
            // the toolkit's heading sizes and gaps (gpui-base's `heading_metrics`): every level semibold, sizes stepping down
            let (scale, line_height, gap) = match level {
                1 => (1.8, 1.25, 1.1),
                2 => (4. / 3., 1.35, 1.6),
                3 => (17. / 15., 1.35, 1.4),
                4 => (1., 1.35, 1.4),
                5 => (14. / 15., 1.35, 1.4),
                _ => (13. / 15., 1.35, 1.4),
            };
            let size = body * scale;
            // (the block above already leaves a paragraph's gap; the toolkit leaves a paragraph's gap below our block)
            let top = if *first {
                px(0.)
            } else {
                (size * gap - rems(0.75).to_pixels(window.rem_size())).max(px(0.))
            };
            div()
                .w_full()
                .pt(top)
                .text_size(size)
                .line_height(relative(line_height))
                .font_weight(FontWeight::SEMIBOLD)
                .when(*level >= 6, |d| d.text_color(colors.muted))
                .child(
                    RtlText::new(text.clone(), colors)
                        .right(text.is_rtl())
                        .reach(top, below),
                )
                .into_any_element()
        }
        Block::List(list) => {
            let indent = body * 1.4;
            let rtl = list.is_rtl();
            div()
                .w_full()
                .flex()
                .flex_col()
                .children(list.items.iter().enumerate().map(|(ix, item)| {
                    // the marker hangs at the right of a right-to-left list, in a column of its own, the way the toolkit hangs it at
                    // the left
                    div()
                        .w_full()
                        .flex()
                        .when(rtl, |d| d.flex_row_reverse())
                        .items_start()
                        .when(ix > 0, |d| d.pt(body * 0.25))
                        .child(
                            div()
                                .flex_none()
                                .min_w(indent)
                                .when(rtl, |d| d.pl(indent * 0.3))
                                .when(!rtl, |d| d.pr(indent * 0.3))
                                .text_color(colors.muted)
                                .child(list.marker(ix)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .when(item.checked == Some(true), |d| d.text_color(colors.muted))
                                .children(item.blocks.iter().map(|b| {
                                    render_block(
                                        b,
                                        colors,
                                        if ix > 0 { body * 0.25 } else { px(0.) },
                                        Some(rtl),
                                        window,
                                        cx,
                                    )
                                })),
                        )
                }))
                .into_any_element()
        }
        Block::Table(rows) => {
            // as the toolkit draws a table (its frame, header row, cell padding and smaller text), with the columns from the right.
            // A column's width follows its longest text, as the toolkit measures them; a long text wraps in its cell.
            let tokens = &base::Theme::global(cx).tokens.colors;
            let (border, head, surface) = (tokens.border, tokens.accent, tokens.surface);
            let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
            let weight: Vec<f32> = (0..columns)
                .map(|c| {
                    rows.iter()
                        .filter_map(|r| r.get(c))
                        .map(|cell| cell.text.chars().count().min(60))
                        .max()
                        .unwrap_or(0) as f32
                        + 4.
                })
                .collect();
            let (pad_x, pad_y) = (rems(0.75).to_pixels(window.rem_size()), px(7.));
            let count = rows.len();
            let rtl = table_is_rtl(rows);
            div()
                .w_full()
                .text_size(body * (14. / 15.))
                .bg(surface)
                .border_1()
                .border_color(border)
                .rounded(px(6.))
                .overflow_hidden()
                .children(rows.iter().enumerate().map(|(r, row)| {
                    div()
                        .w_full()
                        .flex()
                        .when(rtl, |d| d.flex_row_reverse())
                        .when(r + 1 < count, |d| d.border_b_1())
                        .border_color(border)
                        .when(r == 0, |d| d.bg(head))
                        .children((0..columns).map(|c| {
                            let cell = row.get(c).cloned().unwrap_or_default();
                            div()
                                .flex_basis(px(0.))
                                .flex_grow(weight[c])
                                .min_w_0()
                                .px(pad_x)
                                .py(pad_y)
                                // (a divider on the side the next column stands)
                                .when(c + 1 < columns && rtl, |d| d.border_l_1())
                                .when(c + 1 < columns && !rtl, |d| d.border_r_1())
                                .border_color(border)
                                .child(
                                    RtlText::new(cell, colors)
                                        .right(rtl)
                                        .reach(pad_y, pad_y)
                                        .sides(pad_x),
                                )
                        }))
                }))
                .into_any_element()
        }
        Block::Code { text, lang } => {
            // as the toolkit draws a code block (its padding, frame, mono font and the language in the corner), the lines laid out
            // left to right as it lays them out
            let theme = base::Theme::global(cx);
            let (tokens, type_) = (&theme.tokens.colors, &theme.tokens.typography);
            let pad_x = rems(1.).to_pixels(window.rem_size());
            div()
                .w_full()
                .min_w_0()
                .relative()
                .px(pad_x)
                .pt(px(if lang.is_some() { 28. } else { 14. }))
                .pb(px(14.))
                .bg(tokens.accent)
                .border_1()
                .border_color(tokens.border)
                .rounded(px(6.))
                .font_family(type_.mono.clone())
                .text_size(type_.mono_md.size)
                .line_height(relative(1.6))
                .child(
                    RtlText::new(text.clone(), colors)
                        .right(false)
                        .embed(false)
                        .reach(px(14.), px(14.))
                        .sides(pad_x),
                )
                .when_some(lang.clone(), |d, lang| {
                    d.child(
                        div()
                            .absolute()
                            .top(px(7.))
                            .right(rems(0.75))
                            .font_family(type_.sans.clone())
                            .text_size(type_.xs.size)
                            .line_height(px(16.))
                            .text_color(colors.muted)
                            .child(lang),
                    )
                })
                .into_any_element()
        }
    }
}

/// The rows of `text` for a width of `max`, in reading order: each hard line (`\n`) starts a row, and a row ends after the last
/// word that fits (a word wider than a row is cut between letters). `width` measures a piece of the text. A row leaves out the
/// spaces it ends with, which would stand at its left edge.
pub(crate) fn cut_rows(
    text: &str,
    max: f32,
    width: impl Fn(Range<usize>) -> f32,
) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let trim = |r: Range<usize>| r.start..r.start + text[r].trim_end().len();
    let mut line_start = 0;
    for line in text.split('\n') {
        let line_end = line_start + line.len();
        // the words of the line, each with the spaces after it
        let mut words = Vec::new();
        let mut word_start = line_start;
        let mut prev_space = false;
        for (k, c) in line.char_indices() {
            let at = line_start + k;
            if prev_space && !c.is_whitespace() {
                words.push(word_start..at);
                word_start = at;
            }
            prev_space = c.is_whitespace();
        }
        words.push(word_start..line_end);
        let (mut row_start, mut used) = (line_start, 0.0f32);
        for word in words {
            let bare = trim(word.clone());
            let bare_w = width(bare.clone());
            if used > 0.0 && used + bare_w > max {
                rows.push(trim(row_start..word.start));
                (row_start, used) = (word.start, 0.0);
            }
            if used == 0.0 && bare_w > max {
                // a word wider than the row: as many letters as fit, row after row
                let mut piece_start = word.start;
                let mut last_fit = piece_start;
                for (k, g) in text[bare.clone()].grapheme_indices(true) {
                    let end = bare.start + k + g.len();
                    if width(piece_start..end) > max && last_fit > piece_start {
                        rows.push(piece_start..last_fit);
                        piece_start = last_fit;
                    }
                    last_fit = end;
                }
                row_start = piece_start;
                used = width(piece_start..word.end).max(f32::MIN_POSITIVE);
                continue;
            }
            used += width(word.clone()).max(f32::MIN_POSITIVE);
        }
        rows.push(trim(row_start..line_end));
        line_start = line_end + 1;
    }
    rows
}

/// The text runs of piece `range` of a rich text: its marks as fonts and colours, starting from the surrounding text style.
/// `embed`: the piece is laid out between RLE and PDF, whose bytes the first and last runs take in.
fn runs(
    rich: &Rich,
    range: Range<usize>,
    base: &TextRun,
    colors: Colors,
    embed: bool,
) -> Vec<TextRun> {
    let mut out: Vec<TextRun> = Vec::new();
    for (r, m) in &rich.spans {
        let (start, end) = (r.start.max(range.start), r.end.min(range.end));
        if start >= end {
            continue;
        }
        let mut font = base.font.clone();
        if m.bold {
            font.weight = FontWeight::BOLD;
        }
        if m.italic {
            font.style = FontStyle::Italic;
        }
        out.push(TextRun {
            len: end - start,
            font,
            color: if m.link.is_some() {
                colors.link
            } else {
                base.color
            },
            // (a link's underline, a code piece's background and a strikethrough are painted by `RtlText` itself: the toolkit
            // paints them by walking the glyphs left to right, and inside a right-to-left row an underline came out as a dot
            // beside the link, as in the text viewer, and a background not at all)
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }
    if out.is_empty() {
        out.push(TextRun {
            len: 0,
            ..base.clone()
        });
    }
    if embed {
        out[0].len += RLE.len();
        if let Some(last) = out.last_mut() {
            last.len += PDF.len();
        }
    }
    out
}

// The links clicked in our blocks: the link pressed (by the address of its text and its number), so that the release opens it
// only if it comes on the same link. One interface thread, one mouse.
// And our paragraphs in the window's text selection, by their participant: a drag between two of them is ours to draw, one
// that ends in the toolkit's text is the toolkit's.
thread_local! {
    static PRESSED: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    static OURS: RefCell<HashSet<EntityId>> = RefCell::new(HashSet::new());
}

/// Our paragraphs' order in the window's selection: after the toolkit's text views (which number themselves from 1 as they are
/// painted), by where they start in the source.
const ORDER: u64 = 1 << 40;

/// A paragraph of ours in the window's text selection, kept with the element from frame to frame.
#[derive(Clone)]
struct Pick {
    handle: base::TextSelectionHandle,
    /// What the selection takes in of the paragraph, for copying (worked out when it is painted).
    copy: Rc<RefCell<String>>,
    /// What a double click (a word) or a triple click (the paragraph) selected, until the next press.
    unit: Rc<RefCell<Option<Range<usize>>>>,
    _refresh: Rc<Subscription>,
}

impl Pick {
    fn new(window: &mut Window, cx: &mut App) -> Self {
        let handle = base::TextSelectionHandle::new(String::new(), cx);
        let copy = Rc::new(RefCell::new(String::new()));
        let unit = Rc::new(RefCell::new(None));
        handle.copy_with(
            {
                let copy = copy.clone();
                move |_| copy.borrow().clone()
            },
            cx,
        );
        handle.clear_with(
            {
                let unit = unit.clone();
                move |_| *unit.borrow_mut() = None
            },
            cx,
        );
        let refresh = Rc::new(handle.refresh_window_on_change(window, cx));
        OURS.with_borrow_mut(|ours| ours.insert(handle.entity_id()));
        Pick {
            handle,
            copy,
            unit,
            _refresh: refresh,
        }
    }
}

/// The direction of a letter: right to left (Hebrew, Arabic), left to right (Latin, and digits, which stand left to right inside
/// right-to-left text), or `None` for a space or a mark that takes the direction around it.
fn char_rtl(c: char) -> Option<bool> {
    match bidi_class(c) {
        BidiClass::R | BidiClass::AL => Some(true),
        BidiClass::L | BidiClass::EN | BidiClass::AN => Some(false),
        _ => None,
    }
}

/// The place between letters (an index of the shaped row, `start..=end`) nearest to `x`, a place from the row's left edge.
/// `glyphs` come left to right (see [`Row::glyphs`]); `rtl` is the row's direction, and `dir` the direction of the letter at an
/// index. A letter's left half is before it if it reads left to right, after it if it reads right to left.
pub(crate) fn row_caret(
    glyphs: &[(usize, f32)],
    width: f32,
    x: f32,
    rtl: bool,
    start: usize,
    end: usize,
    dir: impl Fn(usize) -> Option<bool>,
) -> usize {
    // left of the letters is the row's end if it reads right to left, its start if not; right of them the other way round
    let (left_end, right_end) = if rtl { (end, start) } else { (start, end) };
    let Some(first) = glyphs.first() else {
        return left_end;
    };
    if x < first.1 {
        return left_end;
    }
    if x >= width {
        return right_end;
    }
    let k = glyphs.iter().rposition(|g| g.1 <= x).unwrap_or(0);
    let (index, left) = glyphs[k];
    let right = glyphs.get(k + 1).map_or(width, |g| g.1);
    // the letter that comes next in the text is the glyph with the smallest index after this one
    let after = glyphs
        .iter()
        .map(|g| g.0)
        .filter(|&i| i > index)
        .min()
        .unwrap_or(end);
    // a space takes the direction its neighbours show: the one on its right comes before it in the text if they read right to left
    let glyph_rtl = dir(index).unwrap_or_else(|| {
        match (
            k.checked_sub(1).map(|j| glyphs[j].0),
            glyphs.get(k + 1).map(|g| g.0),
        ) {
            (_, Some(next)) if next != index => next < index,
            (Some(prev), _) if prev != index => prev > index,
            _ => rtl,
        }
    });
    let in_right_half = x >= (left + right) / 2.;
    (if glyph_rtl == in_right_half {
        index
    } else {
        after
    })
    .clamp(start, end)
}

/// The place in the paragraph's text (a byte) that a point in window coordinates stands at: above the paragraph its start,
/// below it its end, in a row the place between letters nearest to it.
fn caret(rich: &Rich, laid: &Laid, bounds: Bounds<Pixels>, pos: Point<Pixels>) -> usize {
    if laid.rows.is_empty() || laid.line_height <= px(0.) || pos.y < bounds.top() {
        return 0;
    }
    let Some(row) = laid
        .rows
        .get(((pos.y - bounds.top()) / laid.line_height).floor() as usize)
    else {
        return rich.text.len();
    };
    let x = f32::from(pos.x - laid.left(bounds, row));
    let (start, end) = (row.shift, row.shift + row.range.len());
    let dir = |i: usize| {
        let at = (row.range.start + i).checked_sub(row.shift)?;
        rich.text.get(at..)?.chars().next().and_then(char_rtl)
    };
    let i = row_caret(
        &row.glyphs(),
        f32::from(row.line.width()),
        x,
        row.shift > 0,
        start,
        end,
        dir,
    );
    row.range.start + i - row.shift
}

/// The word (a double click) or the paragraph (a triple click) at a place of the text.
fn unit_at(text: &str, at: usize, clicks: usize) -> Range<usize> {
    if clicks >= 3 {
        return 0..text.len();
    }
    text.split_word_bound_indices()
        .map(|(i, w)| i..i + w.len())
        .find(|r| r.contains(&at))
        .or_else(|| {
            text.split_word_bound_indices()
                .last()
                .map(|(i, w)| i..i + w.len())
        })
        .unwrap_or(0..0)
}

struct Row {
    /// The row's piece of the text.
    range: Range<usize>,
    line: ShapedLine,
    /// The bytes the shaped text has before the piece: the RLE, if it is laid out right to left.
    shift: usize,
}

impl Row {
    /// The glyphs of the row by their place from its left edge: (the byte of the text the glyph is for, its place), left to right.
    fn glyphs(&self) -> Vec<(usize, f32)> {
        let mut g: Vec<(usize, f32)> = self
            .line
            .runs
            .iter()
            .flat_map(|r| &r.glyphs)
            .map(|g| (g.index, f32::from(g.position.x)))
            .collect();
        g.sort_by(|a, b| a.1.total_cmp(&b.1));
        g
    }
}

/// Where the letters of `range` (bytes of a shaped row) stand, from the row's left edge: one piece for each run of them that
/// stands side by side (a right-to-left run puts them right to left, and a mixed one can split them). `glyphs` come left to
/// right (see [`Row::glyphs`]); a glyph ends where the next one starts, the last one at the row's end.
pub(crate) fn pieces_x(
    glyphs: &[(usize, f32)],
    row_width: f32,
    range: Range<usize>,
) -> Vec<Range<f32>> {
    let mut out: Vec<Range<f32>> = Vec::new();
    let mut open = false;
    for (k, &(index, x)) in glyphs.iter().enumerate() {
        let right = glyphs.get(k + 1).map_or(row_width, |g| g.1);
        if !range.contains(&index) {
            open = false;
            continue;
        }
        match out.last_mut() {
            Some(last) if open => last.end = last.end.max(right),
            _ => out.push(x..right),
        }
        open = true;
    }
    out
}

#[derive(Default)]
struct Laid {
    width: Option<Pixels>,
    rows: Vec<Row>,
    line_height: Pixels,
    /// Whether the rows stand against the right edge.
    right: bool,
}

/// A paragraph of ours: cut into rows in reading order and drawn against the right edge.
struct RtlText {
    rich: Arc<Rich>,
    colors: Colors,
    laid: Rc<RefCell<Laid>>,
    /// The surrounding text style, font size and line height, once laid out.
    shaping: Option<(TextRun, Pixels, Pixels)>,
    hitbox: Option<Hitbox>,
    pick: Option<Pick>,
    /// How far above and below its text the paragraph takes a selection's end: over the gaps around it, which belong to the
    /// toolkit's view and would leave the paragraph to it (to be selected whole).
    reach: (Pixels, Pixels),
    /// And how far beside it (a table cell's padding).
    sides: Pixels,
    /// Whether the rows stand against the right edge (else the left one).
    right: bool,
    /// Whether the rows are laid out right to left (between RLE and PDF).
    embed: bool,
}

impl RtlText {
    fn new(rich: Arc<Rich>, colors: Colors) -> Self {
        Self {
            embed: rich.is_rtl(),
            rich,
            colors,
            laid: Rc::default(),
            shaping: None,
            hitbox: None,
            pick: None,
            reach: (px(0.), px(0.)),
            sides: px(0.),
            right: true,
        }
    }

    fn right(mut self, right: bool) -> Self {
        self.right = right;
        self
    }

    fn embed(mut self, embed: bool) -> Self {
        self.embed = embed;
        self
    }

    fn sides(mut self, sides: Pixels) -> Self {
        self.sides = sides;
        self
    }

    fn reach(mut self, up: Pixels, down: Pixels) -> Self {
        self.reach = (up, down);
        self
    }

    /// What of the paragraph is selected: a word or the paragraph a multi-click took, or what a drag covers when both its ends
    /// are in paragraphs of ours (one that ends in the toolkit's text leaves this paragraph to the toolkit).
    fn selected(&self, bounds: Bounds<Pixels>, cx: &App) -> Option<Range<usize>> {
        use base::TextSelectionCoverage as Coverage;
        let pick = self.pick.as_ref()?;
        if let Some(unit) = pick.unit.borrow().clone() {
            return Some(unit);
        }
        let snapshot = pick.handle.snapshot(cx)?;
        let ours = |e: base::TextSelectionEndpoint| {
            e.entity_id()
                .is_some_and(|id| OURS.with_borrow(|o| o.contains(&id)))
        };
        if !ours(snapshot.anchor()) || !ours(snapshot.cursor()) {
            return None;
        }
        let points = snapshot.window_points()?;
        let laid = self.laid.borrow();
        let at = |p: Point<Pixels>| caret(&self.rich, &laid, bounds, p);
        let mine = if snapshot.anchor().entity_id() == Some(pick.handle.entity_id()) {
            points.anchor()
        } else {
            points.cursor()
        };
        let len = self.rich.text.len();
        let range = match snapshot.coverage() {
            Coverage::Full => 0..len,
            Coverage::FromStart => 0..at(mine),
            Coverage::ToEnd => at(mine)..len,
            Coverage::Bounded => {
                let (a, b) = (at(points.anchor()), at(points.cursor()));
                a.min(b)..a.max(b)
            }
        };
        // (a place worked out from the glyphs: never slice the text with one that is not on a letter's edge, that would panic)
        let text = &self.rich.text;
        (!range.is_empty()
            && range.end <= text.len()
            && text.is_char_boundary(range.start)
            && text.is_char_boundary(range.end))
        .then_some(range)
    }
}

/// A paragraph cut into rows for `width` (unwrapped without one) and laid out row by row.
fn lay_out(
    rich: &Rich,
    base: &TextRun,
    colors: Colors,
    font_size: Pixels,
    line_height: Pixels,
    width: Option<Pixels>,
    (embed, right): (bool, bool),
    window: &Window,
) -> Laid {
    let text_system = window.text_system().clone();
    let shape = |range: Range<usize>, embed: bool| {
        let piece = if embed {
            format!("{RLE}{}{PDF}", &rich.text[range.clone()])
        } else {
            rich.text[range.clone()].to_string()
        };
        text_system.shape_line(
            piece.into(),
            font_size,
            &runs(rich, range, base, colors, embed),
            None,
        )
    };
    let ranges = cut_rows(&rich.text, width.map_or(f32::MAX, f32::from), |r| {
        f32::from(shape(r, false).width())
    });
    let shift = if embed { RLE.len() } else { 0 };
    let rows = ranges
        .into_iter()
        .map(|r| Row {
            line: shape(r.clone(), embed),
            range: r,
            shift,
        })
        .collect();
    Laid {
        width,
        rows,
        line_height,
        right,
    }
}

/// The text of the link under `pos`, if any.
fn link_at(rich: &Rich, laid: &Laid, bounds: Bounds<Pixels>, pos: Point<Pixels>) -> Option<usize> {
    if !bounds.contains(&pos) || laid.line_height <= px(0.) {
        return None;
    }
    let row = laid
        .rows
        .get(((pos.y - bounds.top()) / laid.line_height).floor() as usize)?;
    // a glyph's place is its left edge, so the glyph under the pointer is the rightmost one that starts left of it (in a
    // right-to-left row the glyphs do not come in the text's order)
    let left = laid.left(bounds, row);
    let x = pos.x - left;
    if x < px(0.) || x > row.line.width() {
        return None;
    }
    let glyph = row
        .line
        .runs
        .iter()
        .flat_map(|r| &r.glyphs)
        .filter(|g| g.position.x <= x)
        .max_by(|a, b| {
            a.position
                .x
                .partial_cmp(&b.position.x)
                .unwrap_or(std::cmp::Ordering::Equal)
        })?;
    let at = (row.range.start + glyph.index).checked_sub(row.shift)?;
    rich.spans
        .iter()
        .find(|(r, _)| r.contains(&at))
        .and_then(|(_, m)| m.link)
}

impl Element for RtlText {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        // (the paragraph keeps its place in the window's selection from frame to frame by this)
        Some(ElementId::NamedInteger(
            "rf-rtl".into(),
            self.rich.at as u64,
        ))
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        if let Some(id) = id {
            self.pick = Some(window.with_element_state(id, |pick: Option<Pick>, window| {
                let pick = pick.unwrap_or_else(|| Pick::new(window, cx));
                (pick.clone(), pick)
            }));
        }
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.pixel_snap(
            style
                .line_height
                .to_pixels(font_size.into(), window.rem_size()),
        );
        let base = style.to_run(0);
        let (rich, laid, colors, run, dir) = (
            self.rich.clone(),
            self.laid.clone(),
            self.colors,
            base.clone(),
            (self.embed, self.right),
        );
        let mut layout_style = Style::default();
        layout_style.size.width = relative(1.).into();
        let id =
            window.request_measured_layout(layout_style, move |known, available, window, _| {
                let width = known.width.or(match available.width {
                    AvailableSpace::Definite(w) => Some(w),
                    _ => None,
                });
                if laid.borrow().as_ref_if(width).is_none() {
                    *laid.borrow_mut() = lay_out(
                        &rich,
                        &run,
                        colors,
                        font_size,
                        line_height,
                        width,
                        dir,
                        window,
                    );
                }
                let l = laid.borrow();
                size(
                    width.unwrap_or_else(|| l.widest()),
                    line_height * l.rows.len().max(1) as f32,
                )
            });
        self.shaping = Some((base, font_size, line_height));
        (id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        // (the layout may have asked last for the text's width unwrapped, or another width than it gave: cut it for the real one)
        if let Some((base, font_size, line_height)) = &self.shaping
            && self
                .laid
                .borrow()
                .as_ref_if(Some(bounds.size.width))
                .is_none()
        {
            let l = lay_out(
                &self.rich,
                base,
                self.colors,
                *font_size,
                *line_height,
                Some(bounds.size.width),
                (self.embed, self.right),
                window,
            );
            *self.laid.borrow_mut() = l;
        }
        let area = Bounds::from_corners(
            point(bounds.left() - self.sides, bounds.top() - self.reach.0),
            point(bounds.right() + self.sides, bounds.bottom() + self.reach.1),
        );
        let hitbox = window.insert_hitbox(area, HitboxBehavior::Normal);
        if let Some(pick) = &self.pick {
            // where the letters stand, row by row: a press there starts a selection, one beside them does not
            let laid = self.laid.borrow();
            let lh = laid.line_height;
            let text_bounds = laid
                .rows
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    Bounds::new(
                        point(laid.left(bounds, r), bounds.top() + lh * i as f32),
                        size(r.line.width(), lh),
                    )
                })
                .collect();
            let registration = base::TextSelectionRegistration::new(hitbox.clone(), area)
                .with_document_order(ORDER + self.rich.at as u64)
                .with_text_bounds(text_bounds)
                .with_rendered_element(&pick.handle, window, cx);
            pick.handle.register(registration, window, cx);
        }
        self.hitbox = Some(hitbox);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let selected = self.selected(bounds, cx);
        if let Some(pick) = &self.pick {
            *pick.copy.borrow_mut() = selected
                .clone()
                .map(|r| self.rich.text[r].to_string())
                .unwrap_or_default();
        }
        let selection = base::Theme::global(cx).tokens.colors.selection;
        let laid = self.laid.borrow();
        let lh = laid.line_height;
        for (i, row) in laid.rows.iter().enumerate() {
            let origin = point(bounds.left(), bounds.top() + lh * i as f32);
            let left = laid.left(bounds, row);
            let glyphs = row.glyphs();
            // the selection behind the letters, where they stand (a right-to-left row puts them right to left)
            if let Some(sel) = &selected {
                let (start, end) = (sel.start.max(row.range.start), sel.end.min(row.range.end));
                if start < end {
                    let shaped =
                        start - row.range.start + row.shift..end - row.range.start + row.shift;
                    for x in pieces_x(&glyphs, f32::from(row.line.width()), shaped) {
                        window.paint_quad(fill(
                            Bounds::new(
                                point(left + px(x.start), origin.y),
                                size(px(x.end - x.start), lh),
                            ),
                            selection,
                        ));
                    }
                }
            }
            // the marked pieces on this row, by their place on screen
            let marked: Vec<(Marks, Range<f32>)> = self
                .rich
                .spans
                .iter()
                .filter(|(_, m)| m.code || m.strike || m.link.is_some())
                .filter_map(|(r, m)| {
                    let (start, end) = (r.start.max(row.range.start), r.end.min(row.range.end));
                    (start < end).then(|| {
                        (
                            *m,
                            start - row.range.start + row.shift..end - row.range.start + row.shift,
                        )
                    })
                })
                .flat_map(|(m, r)| {
                    pieces_x(&glyphs, f32::from(row.line.width()), r)
                        .into_iter()
                        .map(move |x| (m, x))
                })
                .collect();
            for (_, x) in marked.iter().filter(|(m, _)| m.code) {
                let b = Bounds::new(
                    point(left + px(x.start) - px(2.), origin.y + lh * 0.08),
                    size(px(x.end - x.start) + px(4.), lh * 0.84),
                );
                window.paint_quad(fill(b, self.colors.code_bg).corner_radii(px(3.)));
            }
            let align = if laid.right {
                TextAlign::Right
            } else {
                TextAlign::Left
            };
            let _ = row
                .line
                .paint(origin, lh, align, Some(bounds.size.width), window, cx);
            let (ascent, descent) = (row.line.ascent, row.line.descent);
            for (m, x) in &marked {
                let at = |y: Pixels| point(left + px(x.start), origin.y + y);
                let w = px(x.end - x.start);
                if m.link.is_some() {
                    let style = UnderlineStyle {
                        thickness: px(1.),
                        color: Some(self.colors.link),
                        wavy: false,
                    };
                    window.paint_underline(at(underline_y_offset(lh, ascent, descent)), w, &style);
                }
                if m.strike {
                    // (through the middle of the small letters: a third of the way up from the baseline)
                    let baseline = (lh - ascent - descent) / 2. + ascent;
                    window.paint_strikethrough(
                        at(baseline - ascent * 0.3),
                        w,
                        &StrikethroughStyle {
                            thickness: px(1.),
                            color: Some(self.colors.text),
                        },
                    );
                }
            }
        }
        drop(laid);
        let Some(hitbox) = self.hitbox.clone() else {
            return;
        };
        if let Some(pick) = self.pick.clone() {
            // a double click takes the word under it, a triple click the paragraph: the window's selection takes these by the
            // toolkit's own text layout, which ours is not. Set once the press is handled, as the window clears every selection
            // when a press starts.
            window.on_mouse_event({
                let (rich, laid, hitbox) = (self.rich.clone(), self.laid.clone(), hitbox.clone());
                move |ev: &MouseDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble
                        || ev.button != MouseButton::Left
                        || ev.click_count < 2
                        || !hitbox.is_hovered(window)
                    {
                        return;
                    }
                    let unit = unit_at(
                        &rich.text,
                        caret(&rich, &laid.borrow(), bounds, ev.position),
                        ev.click_count,
                    );
                    let (pick, text) = (pick.clone(), rich.text[unit.clone()].to_string());
                    window.defer(cx, move |window, cx| {
                        *pick.unit.borrow_mut() = Some(unit);
                        *pick.copy.borrow_mut() = text;
                        pick.handle.set_local_selection(true, cx);
                        window.refresh();
                    });
                }
            });
        }
        if self.rich.links.is_empty() {
            return;
        }
        let key = Arc::as_ptr(&self.rich) as usize;
        if hitbox.is_hovered(window)
            && link_at(
                &self.rich,
                &self.laid.borrow(),
                bounds,
                window.mouse_position(),
            )
            .is_some()
        {
            window.set_cursor_style(CursorStyle::PointingHand, &hitbox);
        }
        window.on_mouse_event({
            let (rich, laid, hitbox) = (self.rich.clone(), self.laid.clone(), hitbox.clone());
            move |ev: &MouseDownEvent, phase, window, _| {
                if phase == DispatchPhase::Bubble
                    && ev.button == MouseButton::Left
                    && hitbox.is_hovered(window)
                {
                    PRESSED
                        .set(link_at(&rich, &laid.borrow(), bounds, ev.position).map(|k| (key, k)));
                }
            }
        });
        window.on_mouse_event({
            let (rich, laid) = (self.rich.clone(), self.laid.clone());
            move |ev: &MouseUpEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble
                    || ev.button != MouseButton::Left
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                let k = link_at(&rich, &laid.borrow(), bounds, ev.position);
                if k.is_some() && PRESSED.get() == k.map(|k| (key, k)) {
                    PRESSED.set(None);
                    if let Some(url) = k.and_then(|k| rich.links.get(k)) {
                        // (as the toolkit's paragraphs open theirs: see `open_link`)
                        open_link(url, window, cx);
                    }
                }
            }
        });
    }
}

impl Laid {
    /// This layout, if it was made for the same width.
    fn as_ref_if(&self, width: Option<Pixels>) -> Option<&Self> {
        (!self.rows.is_empty() && self.width == width).then_some(self)
    }

    /// Where a row starts on screen: against the right edge or the left one.
    fn left(&self, bounds: Bounds<Pixels>, row: &Row) -> Pixels {
        if self.right {
            bounds.right() - row.line.width()
        } else {
            bounds.left()
        }
    }

    fn widest(&self) -> Pixels {
        self.rows
            .iter()
            .map(|r| r.line.width())
            .fold(px(0.), Pixels::max)
    }
}

/// Opens a link clicked in a previewed document (Markdown, a notebook, a web page, a Word file, an email). A web or mail link
/// opens at once; anything else (a program's path, a `file:` URL, a share on another computer, another program's own scheme)
/// is asked about first, with the whole target shown: the text of a link need not match where it goes, and opening it through
/// the shell would start a program, or send the user's sign-in to the share's host (reported privately).
pub fn open_link(url: &str, window: &mut Window, cx: &mut App) {
    if is_web_link(url) {
        cx.open_url(url);
        return;
    }
    let target = url.to_string();
    crate::prompt::show(
        crate::t!("Bu bağlantı açılsın mı?"),
        Some(format!(
            "{}\n\n{url}",
            crate::t!(
                "Bu bağlantı bir web sayfası değil. Açılınca bir program başlayabilir ya da başka bir bilgisayardaki bir klasöre bağlanılabilir:"
            )
        )),
        None,
        vec![
            crate::prompt::Button::new(
                crate::t!("Aç"),
                crate::prompt::Kind::Danger,
                move |_, _, cx| {
                    cx.open_url(&target);
                    Ok(())
                },
            ),
            crate::prompt::Button::cancel(),
        ],
        window,
        cx,
    );
}

/// Whether a link only shows a web page or starts a mail: `http:`, `https:` or `mailto:`.
fn is_web_link(url: &str) -> bool {
    let url = url.trim_start();
    url.split_once(':').is_some_and(|(scheme, _)| {
        ["http", "https", "mailto"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
    })
}

/// Whether a click on a link should open it: as the toolkit decides when nobody handles its links (a left or middle click,
/// a key, a touch that was not held).
pub fn click_opens(ev: &ClickEvent) -> bool {
    match ev {
        ClickEvent::Mouse(click) => {
            matches!(click.up.button, MouseButton::Left | MouseButton::Middle)
        }
        ClickEvent::Keyboard(_) => true,
        ClickEvent::Touch(click) => !click.long_press,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_web_and_mail_links_open_without_asking() {
        for url in [
            "https://rustyfiles.com",
            "HTTP://x.y/a",
            "mailto:a@b.c",
            " https://x",
        ] {
            assert!(super::is_web_link(url), "{url}");
        }
        for url in [
            "C:\\Windows\\System32\\notepad.exe",
            "file:///C:/x.exe",
            "\\\\host\\share\\a",
            "ms-settings:",
            "steam://run/1",
            "javascript:x",
            "relative/readme.md",
            "",
        ] {
            assert!(!super::is_web_link(url), "{url}");
        }
    }

    // (not `super::*`: that brings in GPUI's own `test` attribute, which `#[test]` would then be)
    use super::{
        Block, Colors, List, Marks, PDF, RLE, Rich, block_of, block_of_in, cut_rows, md, pieces_x,
        row_caret, runs, unit_at,
    };
    use gpui_kit::{FontWeight, Hsla, TextRun, font};
    use std::ops::Range;

    fn text(s: &str) -> md::Node {
        md::Node::Text(md::Text {
            value: s.into(),
            position: None,
        })
    }
    fn para(children: Vec<md::Node>) -> md::Node {
        md::Node::Paragraph(md::Paragraph {
            children,
            position: None,
        })
    }
    fn item(children: Vec<md::Node>) -> md::Node {
        md::Node::ListItem(md::ListItem {
            children,
            position: None,
            spread: false,
            checked: None,
        })
    }
    fn list(ordered: bool, items: Vec<md::Node>) -> md::Node {
        md::Node::List(md::List {
            children: items,
            position: None,
            ordered,
            start: ordered.then_some(1),
            spread: false,
        })
    }
    fn rich(b: &Block) -> &Rich {
        match b {
            Block::Para(r) | Block::Heading { text: r, .. } => r,
            _ => panic!("not a paragraph"),
        }
    }

    #[test]
    fn only_blocks_that_start_right_to_left_are_ours() {
        assert!(block_of(&para(vec![text("שלום world")]), "").is_some());
        assert!(
            block_of(&para(vec![text("123 مرحبا")]), "").is_some(),
            "digits are not strong"
        );
        assert!(block_of(&para(vec![text("Hello שלום")]), "").is_none());
        let heading = md::Node::Heading(md::Heading {
            children: vec![text("כותרת")],
            position: None,
            depth: 2,
        });
        assert!(matches!(
            block_of(&heading, "  \n"),
            Some(Block::Heading {
                level: 2,
                first: true,
                ..
            })
        ));
        assert!(matches!(
            block_of(&heading, "text\n\n"),
            Some(Block::Heading { first: false, .. })
        ));
        // a code block or a quote is not ours: the toolkit keeps it (its paragraphs come to us one by one)
        let code = md::Node::Code(md::Code {
            value: "שלום".into(),
            position: None,
            lang: None,
            meta: None,
        });
        assert!(block_of(&code, "").is_none());
    }

    #[test]
    fn marks_links_and_breaks_become_spans() {
        let link = md::Node::Link(md::Link {
            children: vec![text("קישור")],
            position: None,
            url: "https://e.com".into(),
            title: None,
        });
        let strong = md::Node::Strong(md::Strong {
            children: vec![text("חזק")],
            position: None,
        });
        let p = para(vec![
            text("ראו\nאת "),
            strong,
            text(" ו"),
            link,
            md::Node::Break(md::Break { position: None }),
            text("סוף  "),
        ]);
        let b = block_of(&p, "").unwrap();
        let r = rich(&b);
        // the soft break is a space, the hard break a new line, the trailing spaces gone
        assert_eq!(r.text, "ראו את חזק וקישור\nסוף");
        let piece = |m: fn(&Marks) -> bool| {
            r.spans
                .iter()
                .filter(|(_, k)| m(k))
                .map(|(x, _)| &r.text[x.clone()])
                .collect::<Vec<_>>()
        };
        assert_eq!(piece(|m| m.bold), ["חזק"]);
        assert_eq!(piece(|m| m.link == Some(0)), ["קישור"]);
        assert_eq!(r.links, ["https://e.com"]);
        // the spans cover the text, in order
        assert_eq!(r.spans.first().unwrap().0.start, 0);
        assert_eq!(r.spans.last().unwrap().0.end, r.text.len());
        assert!(r.spans.windows(2).all(|w| w[0].0.end == w[1].0.start));
        // copying gives the plain text: no direction marks
        assert_eq!(b.plain(), "ראו את חזק וקישור\nסוף");
        assert!(!b.plain().contains(['\u{202B}', '\u{202C}']));
    }

    #[test]
    fn a_right_to_left_list_is_ours_with_its_nested_list() {
        let l = list(
            false,
            vec![
                item(vec![
                    para(vec![text("פריט")]),
                    list(true, vec![item(vec![para(vec![text("תת")])])]),
                ]),
                item(vec![para(vec![text("English item")])]),
            ],
        );
        let Some(Block::List(got)) = block_of(&l, "") else {
            panic!("not ours")
        };
        assert_eq!(got.marker(0), "•");
        let Block::List(sub) = &got.items[0].blocks[1] else {
            panic!("no nested list")
        };
        // a nested numbered list counts in letters, as the toolkit's; the full stop is laid out right to left
        assert_eq!(sub.marker(0), format!("{RLE}A.{PDF}"));
        assert_eq!(Block::List(got.clone()).plain(), "פריט\nתת\nEnglish item");
        // a list that starts left to right stays the toolkit's
        assert!(block_of(&list(false, vec![item(vec![para(vec![text("one")])])]), "").is_none());
        // a code block in an item is ours too; a block we do not draw (a quote) leaves the list to the toolkit
        let code = md::Node::Code(md::Code {
            value: "x".into(),
            position: None,
            lang: None,
            meta: None,
        });
        assert!(
            block_of(
                &list(false, vec![item(vec![para(vec![text("פריט")]), code])]),
                ""
            )
            .is_some()
        );
        let quote = md::Node::Blockquote(md::Blockquote {
            children: vec![],
            position: None,
        });
        assert!(
            block_of(
                &list(false, vec![item(vec![para(vec![text("פריט")]), quote])]),
                ""
            )
            .is_none()
        );
        let top = List {
            ordered: true,
            start: Some(3),
            depth: 0,
            items: got.items.clone(),
        };
        assert_eq!(top.marker(1), format!("{RLE}4.{PDF}"));
    }

    /// One unit per letter, so that the rows can be counted by hand.
    fn letters(text: &str) -> impl Fn(Range<usize>) -> f32 + '_ {
        move |r| text[r].chars().count() as f32
    }

    #[test]
    fn rows_are_cut_in_reading_order_between_words() {
        let t = "שלום עולם ומה שלומך";
        let rows = cut_rows(t, 10.0, letters(t));
        assert_eq!(
            rows.iter().map(|r| &t[r.clone()]).collect::<Vec<_>>(),
            ["שלום עולם", "ומה שלומך"]
        );
        // everything fits: one row; a hard break starts a row of its own
        assert_eq!(cut_rows(t, 100.0, letters(t)), vec![0..t.len()]);
        let t2 = "אב גד\nהו";
        assert_eq!(
            cut_rows(t2, 100.0, letters(t2))
                .iter()
                .map(|r| &t2[r.clone()])
                .collect::<Vec<_>>(),
            ["אב גד", "הו"]
        );
        // an empty text is one empty row
        assert_eq!(cut_rows("", 10.0, letters("")), vec![0..0]);
    }

    #[test]
    fn a_word_wider_than_the_row_is_cut_between_letters() {
        let t = "קישור https://example.com/a/b סוף";
        let rows = cut_rows(t, 8.0, letters(t));
        let got: Vec<&str> = rows.iter().map(|r| &t[r.clone()]).collect();
        assert_eq!(got, ["קישור", "https://", "example.", "com/a/b", "סוף"]);
        assert!(
            rows.iter()
                .all(|r| t.is_char_boundary(r.start) && t.is_char_boundary(r.end))
        );
        // no letter is lost or doubled
        assert_eq!(got.concat().replace(' ', ""), t.replace(' ', ""));
    }

    #[test]
    fn runs_cover_a_row_and_its_direction_marks() {
        let r = Rich {
            text: "אב גד הו".into(),
            spans: vec![
                (0..5, Marks::default()),
                (
                    5..9,
                    Marks {
                        bold: true,
                        ..Default::default()
                    },
                ),
                (9..13, Marks::default()),
            ],
            links: vec![],
            at: 0,
        };
        let base = TextRun {
            len: 0,
            font: font("x"),
            color: Hsla::default(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let c = Colors {
            text: Hsla::default(),
            link: Hsla::default(),
            muted: Hsla::default(),
            code_bg: Hsla::default(),
        };
        let row = 3..13;
        let got = runs(&r, row.clone(), &base, c, true);
        assert_eq!(
            got.iter().map(|x| x.len).sum::<usize>(),
            RLE.len() + row.len() + PDF.len()
        );
        assert_eq!(
            got.iter().map(|x| x.font.weight).collect::<Vec<_>>(),
            [
                FontWeight::default(),
                FontWeight::BOLD,
                FontWeight::default()
            ]
        );
        assert_eq!(
            runs(&r, row.clone(), &base, c, false)
                .iter()
                .map(|x| x.len)
                .sum::<usize>(),
            row.len()
        );
    }

    #[test]
    fn a_marked_piece_is_found_where_it_stands_in_a_right_to_left_row() {
        // "אב גד" laid out right to left: א at the right (x 40), then ב, the space, ג, and ד at the left (x 0); RLE and PDF draw
        // nothing; each letter is 10 wide but the space, 5
        let glyphs = [(10, 0.0), (8, 10.0), (7, 20.0), (5, 25.0), (3, 35.0)];
        let (w, rle) = (45.0, RLE.len());
        // the word גד (bytes 6..10 of the text, after the RLE): the two leftmost glyphs, side by side
        assert_eq!(pieces_x(&glyphs, w, rle + 5..rle + 9), vec![0.0..20.0]);
        // א alone: the rightmost glyph, to the row's end
        assert_eq!(pieces_x(&glyphs, w, rle..rle + 2), vec![35.0..45.0]);
        // nothing of it on the row
        assert!(pieces_x(&glyphs, w, 100..120).is_empty());
        // a range whose letters do not stand together comes in two pieces
        let mixed = [(0, 0.0), (5, 10.0), (1, 20.0)];
        assert_eq!(pieces_x(&mixed, 30.0, 0..2), vec![0.0..10.0, 20.0..30.0]);
    }

    #[test]
    fn a_point_in_a_right_to_left_row_finds_the_gap_between_letters_it_is_nearest() {
        // three two-byte letters drawn right to left: the first one (bytes 0..2) at the right
        let g = [(4, 0.0), (2, 10.0), (0, 20.0)];
        let rtl = |_: usize| Some(true);
        assert_eq!(
            row_caret(&g, 30., 25., true, 0, 6, rtl),
            0,
            "the right half of the first letter is before it"
        );
        assert_eq!(
            row_caret(&g, 30., 22., true, 0, 6, rtl),
            2,
            "its left half after it"
        );
        assert_eq!(row_caret(&g, 30., 3., true, 0, 6, rtl), 6);
        assert_eq!(
            row_caret(&g, 30., -5., true, 0, 6, rtl),
            6,
            "left of the letters is the row's end"
        );
        assert_eq!(
            row_caret(&g, 30., 35., true, 0, 6, rtl),
            0,
            "right of them its start"
        );
        // a left-to-right row
        let g = [(0, 0.0), (1, 10.0)];
        let ltr = |_: usize| Some(false);
        assert_eq!(row_caret(&g, 20., 4., false, 0, 2, ltr), 0);
        assert_eq!(row_caret(&g, 20., 6., false, 0, 2, ltr), 1);
        assert_eq!(row_caret(&g, 20., 25., false, 0, 2, ltr), 2);
    }

    #[test]
    fn a_double_click_takes_the_word_and_a_triple_click_the_paragraph() {
        let text = "שלום עולם.";
        assert_eq!(&text[unit_at(text, 2, 2)], "שלום");
        assert_eq!(&text[unit_at(text, 9, 2)], "עולם");
        assert_eq!(unit_at(text, 2, 3), 0..text.len());
    }

    #[test]
    fn a_table_whose_text_reads_right_to_left_is_ours_and_copies_row_by_row() {
        let cell = |t: &str| {
            md::Node::TableCell(md::TableCell {
                children: vec![text(t)],
                position: None,
            })
        };
        let row = |cells: Vec<md::Node>| {
            md::Node::TableRow(md::TableRow {
                children: cells,
                position: None,
            })
        };
        let table = |rows: Vec<md::Node>| {
            md::Node::Table(md::Table {
                children: rows,
                position: None,
                align: vec![],
            })
        };
        let he = table(vec![
            row(vec![cell("רכיב"), cell("דגם")]),
            row(vec![cell("CPU"), cell("Intel")]),
        ]);
        let Some(b @ Block::Table(_)) = block_of(&he, "") else {
            panic!("not ours")
        };
        assert_eq!(b.plain(), "רכיב\tדגם\nCPU\tIntel");
        let en = table(vec![row(vec![cell("Part"), cell("רכיב")])]);
        assert!(
            block_of(&en, "").is_none(),
            "a table that starts in English stays the toolkit's"
        );
    }

    #[test]
    fn in_a_text_with_right_to_left_letters_its_other_blocks_with_text_are_ours_too() {
        let en = para(vec![text("English paragraph")]);
        assert!(
            block_of_in(&en, "", false).is_none(),
            "a text without right-to-left letters stays the toolkit's"
        );
        assert!(matches!(block_of_in(&en, "", true), Some(Block::Para(_))));
        let pic = para(vec![md::Node::Image(md::Image {
            alt: "a".into(),
            url: "x.png".into(),
            title: None,
            position: None,
        })]);
        assert!(
            block_of_in(&pic, "", true).is_none(),
            "a picture stays the toolkit's"
        );
        let code = md::Node::Code(md::Code {
            value: "a\tb\nשלום".into(),
            lang: Some("text".into()),
            meta: None,
            position: None,
        });
        let Some(b @ Block::Code { .. }) = block_of_in(&code, "", true) else {
            panic!("not ours")
        };
        assert_eq!(b.plain(), "a    b\nשלום");
        let l = list(true, vec![item(vec![para(vec![text("one")])])]);
        let Some(Block::List(l)) = block_of_in(&l, "", true) else {
            panic!("not ours")
        };
        assert_eq!(
            l.marker(0),
            "1.",
            "a left-to-right list numbers without direction marks"
        );
    }
}
