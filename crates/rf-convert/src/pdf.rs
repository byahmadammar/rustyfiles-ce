//! Our own PDF writer: a [`Document`] laid out on A4 pages (headings, wrapped paragraphs with bold / italic / code / links, lists, code
//! blocks, quotes, tables that run over pages, rules, pictures, page numbers) and pictures one to a page. Nothing outside the tree
//! writes the file: the fonts are TrueType files of the system (Segoe UI, Consolas, with Arial and DejaVu as stand-ins), each cut down
//! to the glyphs used and embedded as a composite font, so Turkish and all of Latin, Greek and Cyrillic read and copy as they are.
//!
//! Left out on purpose, and said in the result when it happens: characters the fonts have no glyph for (shown as the font's empty
//! box), right-to-left scripts (not shaped), and the page layout of the source (the text flows in one column on A4).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write as _;

use anyhow::{Context, bail, ensure};

use crate::doc::{Block, Document, Image, Span};

// ---------------------------------------------------------------------------------------------------------------------------
// fonts
// ---------------------------------------------------------------------------------------------------------------------------

/// The font files the writer takes: TrueType (glyf) files. Only `regular` must be there.
#[derive(Default)]
pub struct FontFiles {
    pub regular: Vec<u8>,
    pub bold: Option<Vec<u8>>,
    pub italic: Option<Vec<u8>>,
    pub bold_italic: Option<Vec<u8>>,
    pub mono: Option<Vec<u8>>,
    /// Arrows, check marks and the like, for what the main font lacks.
    pub symbols: Option<Vec<u8>>,
}

/// The fonts the system has: Segoe UI with Consolas on Windows, else Arial or DejaVu where they are. `None` when no usable regular
/// font was found.
pub fn system_fonts() -> Option<FontFiles> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    for var in ["WINDIR", "SystemRoot"] {
        if let Some(w) = std::env::var_os(var) {
            dirs.push(std::path::Path::new(&w).join("Fonts"));
        }
    }
    dirs.extend(
        [
            "C:/Windows/Fonts",
            "/Library/Fonts",
            "/System/Library/Fonts/Supplemental",
            "/usr/share/fonts/truetype/dejavu",
            "/usr/share/fonts/dejavu",
        ]
        .iter()
        .map(std::path::PathBuf::from),
    );
    let read = |name: &str| -> Option<Vec<u8>> {
        dirs.iter()
            .find_map(|d| std::fs::read(d.join(name)).ok())
            .filter(|b| is_truetype(b))
    };
    const FAMILIES: [[&str; 4]; 3] = [
        [
            "segoeui.ttf",
            "segoeuib.ttf",
            "segoeuii.ttf",
            "segoeuiz.ttf",
        ],
        ["arial.ttf", "arialbd.ttf", "ariali.ttf", "arialbi.ttf"],
        [
            "DejaVuSans.ttf",
            "DejaVuSans-Bold.ttf",
            "DejaVuSans-Oblique.ttf",
            "DejaVuSans-BoldOblique.ttf",
        ],
    ];
    for fam in FAMILIES {
        if let Some(regular) = read(fam[0]) {
            return Some(FontFiles {
                regular,
                bold: read(fam[1]),
                italic: read(fam[2]),
                bold_italic: read(fam[3]),
                mono: ["consola.ttf", "cour.ttf", "DejaVuSansMono.ttf"]
                    .iter()
                    .find_map(|n| read(n)),
                symbols: ["seguisym.ttf", "DejaVuSans.ttf"]
                    .iter()
                    .find_map(|n| read(n)),
            });
        }
    }
    None
}

fn is_truetype(b: &[u8]) -> bool {
    b.len() > 12 && (b[..4] == [0, 1, 0, 0] || &b[..4] == b"true")
}

fn be16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*d.get(at)?, *d.get(at + 1)?]))
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes([
        *d.get(at)?,
        *d.get(at + 1)?,
        *d.get(at + 2)?,
        *d.get(at + 3)?,
    ]))
}

fn table_checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    for c in data.chunks(4) {
        let mut w = [0u8; 4];
        w[..c.len()].copy_from_slice(c);
        sum = sum.wrapping_add(u32::from_be_bytes(w));
    }
    sum
}

/// A TrueType file cut down to the glyphs in `keep` (and what composite glyphs among them are made of): the glyph numbers stay the
/// same, the others are empty. Tables that a PDF viewer does not need to draw a composite font (cmap, name, OS/2, post…) are left out.
fn subset_truetype(data: &[u8], keep: &BTreeSet<u16>) -> Option<Vec<u8>> {
    let num_tables = be16(data, 4)? as usize;
    let mut tables: BTreeMap<[u8; 4], &[u8]> = BTreeMap::new();
    for i in 0..num_tables {
        let rec = 12 + i * 16;
        let tag: [u8; 4] = data.get(rec..rec + 4)?.try_into().ok()?;
        let off = be32(data, rec + 8)? as usize;
        let len = be32(data, rec + 12)? as usize;
        tables.insert(tag, data.get(off..off.checked_add(len)?)?);
    }
    let head = tables.get(b"head")?;
    let loca = tables.get(b"loca")?;
    let glyf = tables.get(b"glyf")?;
    let maxp = tables.get(b"maxp")?;
    let num_glyphs = be16(maxp, 4)? as usize;
    let long = be16(head, 50)? != 0;
    let offset_of = |g: usize| -> Option<usize> {
        if long {
            Some(be32(loca, g * 4)? as usize)
        } else {
            Some(be16(loca, g * 2)? as usize * 2)
        }
    };
    let glyph = |g: usize| -> Option<&[u8]> {
        if g >= num_glyphs {
            return None;
        }
        glyf.get(offset_of(g)?..offset_of(g + 1)?)
    };
    // the glyphs to keep, with the parts of composite ones
    let mut wanted: BTreeSet<u16> = keep
        .iter()
        .copied()
        .filter(|g| (*g as usize) < num_glyphs)
        .collect();
    wanted.insert(0);
    let mut queue: Vec<u16> = wanted.iter().copied().collect();
    while let Some(g) = queue.pop() {
        let Some(d) = glyph(g as usize) else { continue };
        if d.len() < 10 || (be16(d, 0)? as i16) >= 0 {
            continue;
        }
        let mut at = 10;
        loop {
            let flags = be16(d, at)?;
            let part = be16(d, at + 2)?;
            if wanted.insert(part) {
                queue.push(part);
            }
            at += 4 + if flags & 0x1 != 0 { 4 } else { 2 };
            at += if flags & 0x8 != 0 {
                2
            } else if flags & 0x40 != 0 {
                4
            } else if flags & 0x80 != 0 {
                8
            } else {
                0
            };
            if flags & 0x20 == 0 {
                break;
            }
        }
    }
    let mut new_glyf: Vec<u8> = Vec::new();
    let mut new_loca: Vec<u8> = Vec::with_capacity((num_glyphs + 1) * 4);
    for g in 0..num_glyphs {
        new_loca.extend_from_slice(&(new_glyf.len() as u32).to_be_bytes());
        if wanted.contains(&(g as u16)) {
            if let Some(d) = glyph(g) {
                new_glyf.extend_from_slice(d);
                while new_glyf.len() % 4 != 0 {
                    new_glyf.push(0);
                }
            }
        }
    }
    new_loca.extend_from_slice(&(new_glyf.len() as u32).to_be_bytes());
    let mut new_head = head.to_vec();
    // (the checksum adjustment is filled in below; the offsets are long now)
    new_head.get_mut(8..12)?.copy_from_slice(&[0; 4]);
    new_head
        .get_mut(50..52)?
        .copy_from_slice(&1i16.to_be_bytes());
    let mut out_tables: BTreeMap<[u8; 4], Vec<u8>> = BTreeMap::new();
    out_tables.insert(*b"glyf", new_glyf);
    out_tables.insert(*b"loca", new_loca);
    out_tables.insert(*b"head", new_head);
    for tag in [b"hhea", b"hmtx", b"maxp", b"cvt ", b"fpgm", b"prep"] {
        if let Some(t) = tables.get(tag) {
            out_tables.insert(*tag, t.to_vec());
        }
    }
    let n = out_tables.len();
    let mut pow = 1usize;
    let mut log = 0u16;
    while pow * 2 <= n {
        pow *= 2;
        log += 1;
    }
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 1, 0, 0]);
    out.extend_from_slice(&(n as u16).to_be_bytes());
    out.extend_from_slice(&((pow * 16) as u16).to_be_bytes());
    out.extend_from_slice(&log.to_be_bytes());
    out.extend_from_slice(&((n * 16 - pow * 16) as u16).to_be_bytes());
    let mut offset = 12 + n * 16;
    let mut body: Vec<u8> = Vec::new();
    let mut head_at = 0;
    for (tag, t) in &out_tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&table_checksum(t).to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(t.len() as u32).to_be_bytes());
        if tag == b"head" {
            head_at = offset;
        }
        body.extend_from_slice(t);
        while body.len() % 4 != 0 {
            body.push(0);
        }
        offset = 12 + n * 16 + body.len();
    }
    out.extend_from_slice(&body);
    let adjust = 0xB1B0_AFBAu32.wrapping_sub(table_checksum(&out));
    out.get_mut(head_at + 8..head_at + 12)?
        .copy_from_slice(&adjust.to_be_bytes());
    Some(out)
}

// ---------------------------------------------------------------------------------------------------------------------------
// the PDF file
// ---------------------------------------------------------------------------------------------------------------------------

#[derive(Default)]
struct PdfFile {
    objs: Vec<Vec<u8>>,
}

impl PdfFile {
    /// Reserves an object number.
    fn alloc(&mut self) -> usize {
        self.objs.push(Vec::new());
        self.objs.len()
    }

    fn set(&mut self, id: usize, body: Vec<u8>) {
        self.objs[id - 1] = body;
    }

    fn add(&mut self, body: Vec<u8>) -> usize {
        let id = self.alloc();
        self.set(id, body);
        id
    }

    /// A stream object (compressed unless `raw`), `dict` being the dictionary entries besides the length and filter.
    fn stream(&mut self, dict: &str, data: &[u8], filter: Option<&str>) -> anyhow::Result<usize> {
        let (payload, f): (Vec<u8>, String) = match filter {
            Some(f) => (data.to_vec(), format!(" /Filter /{f}")),
            None => (deflate(data)?, " /Filter /FlateDecode".to_string()),
        };
        let mut body = format!("<< /Length {}{f} {dict} >>\nstream\n", payload.len()).into_bytes();
        body.extend_from_slice(&payload);
        body.extend_from_slice(b"\nendstream");
        Ok(self.add(body))
    }

    fn finish(self, root: usize, info: usize) -> Vec<u8> {
        let mut out = b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n".to_vec();
        let mut offsets = Vec::with_capacity(self.objs.len());
        for (i, o) in self.objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(o);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", self.objs.len() + 1).as_bytes(),
        );
        for o in offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root {root} 0 R /Info {info} 0 R >>\nstartxref\n{xref}\n%%EOF\n", self.objs.len() + 1).as_bytes());
        out
    }
}

fn deflate(data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data)?;
    Ok(e.finish()?)
}

/// A PDF text string: UTF-16 with its mark, in hex.
fn pdf_text(s: &str) -> String {
    let mut out = String::from("<FEFF");
    for u in s.encode_utf16() {
        let _ = write!(out, "{u:04X}");
    }
    out.push('>');
    out
}

/// A PDF literal string of ASCII (bytes outside it, and the signs a literal cares about, written as escapes).
fn pdf_ascii(s: &str) -> String {
    let mut out = String::from("(");
    for b in s.bytes() {
        match b {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(b as char);
            }
            0x21..=0x7E | b' ' => out.push(b as char),
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out.push(')');
    out
}

/// A number the way content streams want it: two decimals at most.
fn n(v: f32) -> String {
    let s = format!("{v:.2}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" || s == "-0" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

// ---------------------------------------------------------------------------------------------------------------------------
// layout
// ---------------------------------------------------------------------------------------------------------------------------

const PW: f32 = 595.28;
const PH: f32 = 841.89;
const ML: f32 = 57.0;
const MT: f32 = 62.0;
const MB: f32 = 68.0;
const CONTENT_W: f32 = PW - 2.0 * ML;
const MAX_PAGES: usize = 5000;

const R: usize = 0;
const B: usize = 1;
const I: usize = 2;
const BI: usize = 3;
const MONO: usize = 4;
const SYM: usize = 5;

struct Slot<'a> {
    face: ttf_parser::Face<'a>,
    data: &'a [u8],
    upem: f32,
    asc: f32,
    desc: f32,
    /// glyph → the character it was used for (for copying text out of the PDF)
    used: BTreeMap<u16, char>,
}

impl Slot<'_> {
    fn adv(&self, gid: u16) -> f32 {
        self.face
            .glyph_hor_advance(ttf_parser::GlyphId(gid))
            .map_or(self.upem * 0.5, f32::from)
            / self.upem
    }
}

#[derive(Clone)]
struct Seg {
    slot: usize,
    size: f32,
    gids: Vec<u16>,
    width: f32,
    color: [f32; 3],
    link: Option<usize>,
}

enum Tok {
    Word(Vec<Seg>, f32),
    Space(f32),
    Break(f32),
}

struct Line {
    segs: Vec<(f32, Seg)>,
    max_size: f32,
}

#[derive(Clone, Copy)]
struct Look {
    size: f32,
    bold: bool,
    color: [f32; 3],
    /// everything in the monospaced font
    mono: bool,
}

const BLACK: [f32; 3] = [0.08, 0.08, 0.08];
const LINK: [f32; 3] = [0.03, 0.4, 0.75];
const GREY: [f32; 3] = [0.35, 0.35, 0.35];

#[derive(Default)]
struct PageBuf {
    ops: String,
    annots: Vec<([f32; 4], usize)>,
    fonts: BTreeSet<usize>,
    images: BTreeSet<usize>,
}

struct Gen<'a> {
    slots: Vec<Option<Slot<'a>>>,
    pages: Vec<PageBuf>,
    y: f32,
    links: Vec<String>,
    images: Vec<Image>,
    missing: usize,
    rtl: bool,
    too_long: bool,
}

impl<'a> Gen<'a> {
    fn new(fonts: &'a FontFiles) -> anyhow::Result<Gen<'a>> {
        let load = |d: &'a [u8]| -> Option<Slot<'a>> {
            let face = ttf_parser::Face::parse(d, 0).ok()?;
            let upem = face.units_per_em() as f32;
            if upem <= 0.0 || face.tables().glyf.is_none() {
                return None;
            }
            Some(Slot {
                upem,
                asc: face.ascender() as f32 / upem,
                desc: -(face.descender() as f32) / upem,
                face,
                data: d,
                used: BTreeMap::new(),
            })
        };
        let slots = vec![
            load(&fonts.regular),
            fonts.bold.as_deref().and_then(load),
            fonts.italic.as_deref().and_then(load),
            fonts.bold_italic.as_deref().and_then(load),
            fonts.mono.as_deref().and_then(load),
            fonts.symbols.as_deref().and_then(load),
        ];
        ensure!(slots[R].is_some(), "the regular font could not be read");
        let mut g = Gen {
            slots,
            pages: Vec::new(),
            y: MT,
            links: Vec::new(),
            images: Vec::new(),
            missing: 0,
            rtl: false,
            too_long: false,
        };
        g.pages.push(PageBuf::default());
        Ok(g)
    }

    fn style_slot(&self, bold: bool, italic: bool, mono: bool) -> usize {
        let want = if mono {
            MONO
        } else {
            [R, B, I, BI][usize::from(bold) + 2 * usize::from(italic)]
        };
        if self.slots[want].is_some() { want } else { R }
    }

    /// The font and glyph that show `ch`: the wanted font's own, else the regular font's, the symbols', the mono's.
    fn glyph(&mut self, slot: usize, ch: char) -> (usize, u16) {
        // (these scripts run right to left and join; the glyphs are drawn one after another as they come, which is not how they read)
        if (0x590..=0x8FF).contains(&(ch as u32))
            || (0xFB1D..=0xFDFF).contains(&(ch as u32))
            || (0xFE70..=0xFEFF).contains(&(ch as u32))
        {
            self.rtl = true;
        }
        for s in [slot, R, SYM, MONO] {
            if let Some(sl) = &mut self.slots[s] {
                if let Some(g) = sl.face.glyph_index(ch) {
                    sl.used.entry(g.0).or_insert(ch);
                    return (s, g.0);
                }
            }
        }
        self.missing += 1;
        (slot, 0)
    }

    fn space_width(&self, slot: usize, size: f32) -> f32 {
        let sl = self.slots[slot].as_ref().unwrap();
        sl.face.glyph_index(' ').map_or(0.3, |g| sl.adv(g.0)) * size
    }

    /// The words and spaces of spans, each character in the look its span has (`look` is the paragraph's own).
    fn tokens(&mut self, spans: &[Span], look: Look) -> Vec<Tok> {
        let mut toks: Vec<Tok> = Vec::new();
        let mut word: Vec<Seg> = Vec::new();
        let flush = |g: &Self, word: &mut Vec<Seg>, toks: &mut Vec<Tok>| {
            if !word.is_empty() {
                let w = word.iter().map(|s| s.width).sum();
                toks.push(Tok::Word(std::mem::take(word), w));
            }
            let _ = g;
        };
        for span in spans {
            if span.text == "\n" {
                flush(self, &mut word, &mut toks);
                toks.push(Tok::Break(look.size));
                continue;
            }
            let mono = look.mono || span.code;
            let size = if span.code && !look.mono {
                look.size * 0.92
            } else {
                look.size
            };
            let slot = self.style_slot(look.bold || span.bold, span.italic, mono);
            let color = if span.link.is_some() {
                LINK
            } else {
                look.color
            };
            let link = span.link.as_ref().map(|u| {
                self.links.push(u.clone());
                self.links.len() - 1
            });
            for ch in span.text.chars() {
                match ch {
                    '\u{ad}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\r' => continue,
                    '\n' => {
                        flush(self, &mut word, &mut toks);
                        toks.push(Tok::Break(size));
                        continue;
                    }
                    c if c.is_whitespace() && c != '\u{a0}' => {
                        flush(self, &mut word, &mut toks);
                        if !matches!(toks.last(), Some(Tok::Space(_))) {
                            toks.push(Tok::Space(self.space_width(slot, size)));
                        }
                        continue;
                    }
                    c if c.is_control() => continue,
                    _ => {}
                }
                let ch = if ch == '\u{a0}' { ' ' } else { ch };
                let (s, gid) = self.glyph(slot, ch);
                let w = self.slots[s].as_ref().unwrap().adv(gid) * size;
                match word.last_mut() {
                    Some(last)
                        if last.slot == s
                            && last.size == size
                            && last.link == link
                            && last.color == color =>
                    {
                        last.gids.push(gid);
                        last.width += w;
                    }
                    _ => word.push(Seg {
                        slot: s,
                        size,
                        gids: vec![gid],
                        width: w,
                        color,
                        link,
                    }),
                }
            }
            // a word goes on across spans (bold**ed**): it is only ended by a space
        }
        flush(self, &mut word, &mut toks);
        toks
    }

    fn wrap(&self, toks: &[Tok], width: f32, base_size: f32) -> Vec<Line> {
        let mut lines: Vec<Line> = Vec::new();
        let mut cur = Line {
            segs: Vec::new(),
            max_size: 0.0,
        };
        let mut cur_w = 0.0f32;
        let mut space = 0.0f32;
        let finish = |cur: &mut Line, lines: &mut Vec<Line>, cur_w: &mut f32, size: f32| {
            let mut l = std::mem::replace(
                cur,
                Line {
                    segs: Vec::new(),
                    max_size: 0.0,
                },
            );
            if l.max_size == 0.0 {
                l.max_size = size;
            }
            lines.push(l);
            *cur_w = 0.0;
        };
        for t in toks {
            match t {
                Tok::Space(w) => {
                    if cur_w > 0.0 {
                        space = *w;
                    }
                }
                Tok::Break(size) => {
                    finish(&mut cur, &mut lines, &mut cur_w, *size);
                    space = 0.0;
                }
                Tok::Word(segs, w) => {
                    let fits = cur_w + space + w <= width + 0.01;
                    if !fits && cur_w > 0.0 {
                        finish(&mut cur, &mut lines, &mut cur_w, base_size);
                        space = 0.0;
                    }
                    let mut x = if cur_w > 0.0 { cur_w + space } else { 0.0 };
                    // a word wider than the line is broken where the line ends
                    if x + w > width + 0.01 {
                        for seg in segs {
                            let sl = self.slots[seg.slot].as_ref().unwrap();
                            let mut part = Seg {
                                gids: Vec::new(),
                                width: 0.0,
                                ..seg.clone()
                            };
                            for &g in &seg.gids {
                                let gw = sl.adv(g) * seg.size;
                                if x + part.width + gw > width + 0.01
                                    && (!part.gids.is_empty() || x > 0.0)
                                {
                                    if !part.gids.is_empty() {
                                        cur.max_size = cur.max_size.max(part.size);
                                        cur.segs.push((
                                            x,
                                            std::mem::replace(
                                                &mut part,
                                                Seg {
                                                    gids: Vec::new(),
                                                    width: 0.0,
                                                    ..seg.clone()
                                                },
                                            ),
                                        ));
                                    }
                                    finish(&mut cur, &mut lines, &mut cur_w, base_size);
                                    x = 0.0;
                                }
                                part.gids.push(g);
                                part.width += gw;
                            }
                            if !part.gids.is_empty() {
                                cur.max_size = cur.max_size.max(part.size);
                                let pw = part.width;
                                cur.segs.push((x, part));
                                x += pw;
                            }
                        }
                        cur_w = x;
                    } else {
                        for seg in segs {
                            cur.max_size = cur.max_size.max(seg.size);
                            let sw = seg.width;
                            cur.segs.push((x, seg.clone()));
                            x += sw;
                        }
                        cur_w = x;
                    }
                    space = 0.0;
                }
            }
        }
        if cur_w > 0.0 || !cur.segs.is_empty() || lines.is_empty() {
            finish(&mut cur, &mut lines, &mut cur_w, base_size);
        }
        lines
    }

    // --- pages -----------------------------------------------------------------------------------------------------------------

    fn new_page(&mut self) {
        if self.pages.len() >= MAX_PAGES {
            self.too_long = true;
            // (the rest is written onto the last page's buffer and thrown away at the end)
            return;
        }
        self.pages.push(PageBuf::default());
        self.y = MT;
    }

    fn bottom(&self) -> f32 {
        PH - MB
    }

    fn ensure(&mut self, h: f32) {
        if self.y + h > self.bottom() + 0.01 && self.y > MT + 0.5 {
            self.new_page();
        }
    }

    fn page(&mut self) -> &mut PageBuf {
        self.pages.last_mut().unwrap()
    }

    fn rect(&mut self, x: f32, top: f32, w: f32, h: f32, color: [f32; 3]) {
        let ops = format!(
            "{} {} {} rg {} {} {} {} re f\n",
            n(color[0]),
            n(color[1]),
            n(color[2]),
            n(x),
            n(PH - top - h),
            n(w),
            n(h)
        );
        self.page().ops.push_str(&ops);
    }

    fn bars_rect(&mut self, top: f32, h: f32, bars: &[f32]) {
        for &bx in bars {
            self.rect(bx, top, 2.5, h, [0.75, 0.75, 0.75]);
        }
    }

    /// Space of height `h` between blocks (a quote's bar runs through it). None at the top of a page.
    fn gap(&mut self, h: f32, bars: &[f32]) {
        if self.y <= MT + 0.5 {
            return;
        }
        if self.y + h > self.bottom() {
            self.y = self.bottom();
            return;
        }
        let top = self.y;
        self.bars_rect(top, h, bars);
        self.y += h;
    }

    /// A box of height `h` in the flow: gives its top.
    fn line_box(&mut self, h: f32, bars: &[f32]) -> f32 {
        self.ensure(h);
        let top = self.y;
        self.bars_rect(top, h, bars);
        self.y += h;
        top
    }

    fn baseline(&self, top: f32, lh: f32, size: f32) -> f32 {
        let sl = self.slots[R].as_ref().unwrap();
        let content = (sl.asc + sl.desc) * size;
        top + (lh - content) / 2.0 + sl.asc * size
    }

    fn draw_line(&mut self, line: &Line, x: f32, top: f32, lh: f32) {
        let baseline = self.baseline(top, lh, line.max_size);
        for (dx, seg) in &line.segs {
            let hex: String = seg.gids.iter().map(|g| format!("{g:04X}")).collect();
            let sx = x + dx;
            let sl = self.slots[seg.slot].as_ref().unwrap();
            let (asc, desc) = (sl.asc * seg.size, sl.desc * seg.size);
            let ops = format!(
                "BT /F{} {} Tf {} {} {} rg 1 0 0 1 {} {} Tm <{hex}> Tj ET\n",
                seg.slot,
                n(seg.size),
                n(seg.color[0]),
                n(seg.color[1]),
                n(seg.color[2]),
                n(sx),
                n(PH - baseline)
            );
            let page = self.page();
            page.ops.push_str(&ops);
            page.fonts.insert(seg.slot);
            if let Some(link) = seg.link {
                page.annots.push((
                    [
                        sx,
                        PH - baseline - desc,
                        sx + seg.width,
                        PH - baseline + asc,
                    ],
                    link,
                ));
                self.rect(sx, baseline + 1.2, seg.width, 0.6, seg.color);
            }
        }
    }

    /// Lines laid down one after the other, from page to page. `lh_factor` is the line height as a multiple of the size.
    fn place(
        &mut self,
        lines: &[Line],
        x: f32,
        bars: &[f32],
        lh_factor: f32,
        base_size: f32,
        marker: Option<(&Line, f32)>,
    ) {
        if lines.len() >= 2 {
            let lh = lines[0].max_size.max(base_size) * lh_factor;
            self.ensure(lh * 2.0);
        }
        for (i, line) in lines.iter().enumerate() {
            let lh = line.max_size.max(base_size) * lh_factor;
            let top = self.line_box(lh, bars);
            if i == 0 {
                if let Some((m, mx)) = marker {
                    self.draw_line(m, mx, top, lh);
                }
            }
            self.draw_line(line, x, top, lh);
        }
    }

    // --- blocks ----------------------------------------------------------------------------------------------------------------

    fn blocks(
        &mut self,
        blocks: &[Block],
        x: f32,
        w: f32,
        bars: &[f32],
        color: [f32; 3],
        tight: bool,
    ) {
        for (i, b) in blocks.iter().enumerate() {
            if self.too_long {
                return;
            }
            let last = i + 1 == blocks.len();
            self.block(b, x, w, bars, color, tight && last);
        }
    }

    fn block(&mut self, b: &Block, x: f32, w: f32, bars: &[f32], color: [f32; 3], tight: bool) {
        let gap_after = if tight { 2.0 } else { 7.0 };
        match b {
            Block::Heading(level, spans) => {
                let size = [22.0, 18.0, 15.0, 13.0, 12.0, 11.0][(*level).clamp(1, 6) as usize - 1];
                let look = Look {
                    size,
                    bold: true,
                    color: BLACK,
                    mono: false,
                };
                let toks = self.tokens(spans, look);
                let lines = self.wrap(&toks, w, size);
                self.gap(size * 0.8, bars);
                // (a heading is not left alone at the foot of a page)
                self.ensure(size * 1.3 * 3.0);
                self.place(&lines, x, bars, 1.3, size, None);
                self.gap(5.0, bars);
            }
            Block::Para(spans) => {
                let look = Look {
                    size: 11.0,
                    bold: false,
                    color,
                    mono: false,
                };
                let toks = self.tokens(spans, look);
                let lines = self.wrap(&toks, w, 11.0);
                self.place(&lines, x, bars, 1.38, 11.0, None);
                self.gap(gap_after, bars);
            }
            Block::Code(code) => {
                let look = Look {
                    size: 9.5,
                    bold: false,
                    color: BLACK,
                    mono: true,
                };
                let pad = 6.0;
                let spans: Vec<Span> = code
                    .split('\n')
                    .enumerate()
                    .flat_map(|(i, l)| {
                        if i == 0 {
                            vec![Span::plain(l)]
                        } else {
                            vec![Span::line_break(), Span::plain(l)]
                        }
                    })
                    .collect();
                // (spaces count in code: each is kept as the glyph of a space, not collapsed into one)
                let toks = self.code_tokens(&spans, look);
                let lines = self.wrap_code(&toks, w - 2.0 * pad);
                let lh = 9.5 * 1.32;
                self.ensure(lh * 3.0 + 8.0);
                let top = self.y;
                self.rect(x, top, w, 4.0, [0.95, 0.95, 0.95]);
                self.bars_rect(top, 4.0, bars);
                self.y += 4.0;
                for line in &lines {
                    self.ensure(lh);
                    let t = self.y;
                    self.rect(x, t, w, lh, [0.95, 0.95, 0.95]);
                    self.bars_rect(t, lh, bars);
                    self.y += lh;
                    self.draw_line(line, x + pad, t, lh);
                }
                self.ensure(4.0);
                let t = self.y;
                self.rect(x, t, w, 4.0, [0.95, 0.95, 0.95]);
                self.bars_rect(t, 4.0, bars);
                self.y += 4.0;
                self.gap(gap_after + 1.0, bars);
            }
            Block::Quote(inner) => {
                let mut nb = bars.to_vec();
                nb.push(x + 2.0);
                self.blocks(inner, x + 14.0, w - 14.0, &nb, GREY, false);
            }
            Block::Rule => {
                self.gap(4.0, bars);
                let t = self.line_box(1.0, bars);
                self.rect(x, t, w, 0.8, [0.7, 0.7, 0.7]);
                self.gap(8.0, bars);
            }
            Block::Image(img) => self.image(img, x, w, bars),
            Block::Table { rows, header } => self.table(rows, *header, x, w, bars),
            Block::List {
                ordered,
                start,
                items,
            } => {
                for (n_item, item) in items.iter().enumerate() {
                    let depth_marker = if *ordered {
                        format!("{}.", *start as usize + n_item)
                    } else {
                        ["\u{2022}", "\u{25E6}", "\u{25AA}"][bars.len() % 3].to_string()
                    };
                    let look = Look {
                        size: 11.0,
                        bold: false,
                        color,
                        mono: false,
                    };
                    let mt = self.tokens(&[Span::plain(depth_marker)], look);
                    let mlines = self.wrap(&mt, 200.0, 11.0);
                    let mw = mlines
                        .first()
                        .and_then(|l| l.segs.last().map(|(dx, s)| dx + s.width))
                        .unwrap_or(8.0);
                    let indent = (mw + 7.0).max(19.0);
                    let tx = x + indent;
                    let last_item = n_item + 1 == items.len();
                    match item.first() {
                        Some(Block::Para(spans)) => {
                            let toks = self.tokens(spans, look);
                            let lines = self.wrap(&toks, w - indent, 11.0);
                            self.place(
                                &lines,
                                tx,
                                bars,
                                1.38,
                                11.0,
                                mlines.first().map(|m| (m, x + indent - 6.0 - mw)),
                            );
                            self.gap(2.5, bars);
                            self.blocks(&item[1..], tx, w - indent, bars, color, true);
                        }
                        _ => {
                            // an item that does not begin with text: the marker on a line of its own
                            self.place(&[], tx, bars, 1.38, 11.0, None);
                            let top = self.line_box(11.0 * 1.38, bars);
                            if let Some(m) = mlines.first() {
                                self.draw_line(m, x + indent - 6.0 - mw, top, 11.0 * 1.38);
                            }
                            self.blocks(item, tx, w - indent, bars, color, true);
                        }
                    }
                    if last_item {
                        self.gap(gap_after, bars);
                    }
                }
            }
        }
    }

    /// Code keeps every space: each is a word of its own width.
    fn code_tokens(&mut self, spans: &[Span], look: Look) -> Vec<Tok> {
        let mut toks = Vec::new();
        for span in spans {
            if span.text == "\n" {
                toks.push(Tok::Break(look.size));
                continue;
            }
            let slot = self.style_slot(false, false, true);
            let mut cur: Vec<Seg> = Vec::new();
            for ch in span.text.chars() {
                if ch.is_control() || matches!(ch, '\u{200b}' | '\u{feff}' | '\u{ad}') {
                    continue;
                }
                let (s, gid) = self.glyph(slot, ch);
                let w = self.slots[s].as_ref().unwrap().adv(gid) * look.size;
                match cur.last_mut() {
                    Some(l) if l.slot == s => {
                        l.gids.push(gid);
                        l.width += w;
                    }
                    _ => cur.push(Seg {
                        slot: s,
                        size: look.size,
                        gids: vec![gid],
                        width: w,
                        color: look.color,
                        link: None,
                    }),
                }
            }
            if !cur.is_empty() {
                let w = cur.iter().map(|s| s.width).sum();
                toks.push(Tok::Word(cur, w));
            }
        }
        toks
    }

    /// Code lines: broken where the width ends, never at a space.
    fn wrap_code(&self, toks: &[Tok], width: f32) -> Vec<Line> {
        let mut lines = Vec::new();
        let mut cur = Line {
            segs: Vec::new(),
            max_size: 9.5,
        };
        let mut x = 0.0f32;
        for t in toks {
            match t {
                Tok::Break(_) => {
                    lines.push(std::mem::replace(
                        &mut cur,
                        Line {
                            segs: Vec::new(),
                            max_size: 9.5,
                        },
                    ));
                    x = 0.0;
                }
                Tok::Word(segs, _) => {
                    for seg in segs {
                        let sl = self.slots[seg.slot].as_ref().unwrap();
                        let mut part = Seg {
                            gids: Vec::new(),
                            width: 0.0,
                            ..seg.clone()
                        };
                        for &g in &seg.gids {
                            let gw = sl.adv(g) * seg.size;
                            if x + part.width + gw > width + 0.01
                                && (x > 0.0 || !part.gids.is_empty())
                            {
                                if !part.gids.is_empty() {
                                    cur.segs.push((
                                        x,
                                        std::mem::replace(
                                            &mut part,
                                            Seg {
                                                gids: Vec::new(),
                                                width: 0.0,
                                                ..seg.clone()
                                            },
                                        ),
                                    ));
                                }
                                lines.push(std::mem::replace(
                                    &mut cur,
                                    Line {
                                        segs: Vec::new(),
                                        max_size: 9.5,
                                    },
                                ));
                                x = 0.0;
                            }
                            part.gids.push(g);
                            part.width += gw;
                        }
                        if !part.gids.is_empty() {
                            let pw = part.width;
                            cur.segs.push((x, part));
                            x += pw;
                        }
                    }
                }
                Tok::Space(_) => {}
            }
        }
        lines.push(cur);
        lines
    }

    fn image(&mut self, img: &Image, x: f32, w: f32, bars: &[f32]) {
        let (mut iw, mut ih) = (img.width as f32 * 0.75, img.height as f32 * 0.75);
        let max_h = (self.bottom() - MT) * 0.92;
        let scale = (w / iw).min(max_h / ih).min(1.0);
        iw *= scale;
        ih *= scale;
        self.ensure(ih + 6.0);
        if self.y + ih > self.bottom() + 0.01 {
            self.new_page();
        }
        let top = self.y;
        self.bars_rect(top, ih, bars);
        self.images.push(img.clone());
        let idx = self.images.len() - 1;
        let ops = format!(
            "q {} 0 0 {} {} {} cm /Im{idx} Do Q\n",
            n(iw),
            n(ih),
            n(x),
            n(PH - top - ih)
        );
        let page = self.page();
        page.ops.push_str(&ops);
        page.images.insert(idx);
        self.y += ih;
        self.gap(8.0, bars);
    }

    fn table(&mut self, rows: &[Vec<Vec<Span>>], header: bool, x: f32, w: f32, bars: &[f32]) {
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let (size, padx, pady) = (10.0f32, 5.0f32, 3.5f32);
        let lh = size * 1.32;
        // the tokens of every cell, and the narrowest and widest each column can be
        let mut cells: Vec<Vec<Vec<Tok>>> = Vec::new();
        let mut minw = vec![0.0f32; cols];
        let mut maxw = vec![0.0f32; cols];
        for (ri, row) in rows.iter().enumerate() {
            let look = Look {
                size,
                bold: header && ri == 0,
                color: BLACK,
                mono: false,
            };
            let mut r = Vec::new();
            for ci in 0..cols {
                let toks = row
                    .get(ci)
                    .map(|c| self.tokens(c, look))
                    .unwrap_or_default();
                let mut total = 0.0f32;
                let mut longest = 0.0f32;
                let mut line_w = 0.0f32;
                let mut space = 0.0f32;
                for t in &toks {
                    match t {
                        Tok::Word(_, ww) => {
                            line_w += space + ww;
                            space = 0.0;
                            longest = longest.max(*ww);
                            total = total.max(line_w);
                        }
                        Tok::Space(sw) => space = *sw,
                        Tok::Break(_) => {
                            line_w = 0.0;
                            space = 0.0;
                        }
                    }
                }
                minw[ci] = minw[ci].max(longest + 2.0 * padx);
                maxw[ci] = maxw[ci].max(total + 2.0 * padx);
                r.push(toks);
            }
            cells.push(r);
        }
        let sum_max: f32 = maxw.iter().sum();
        let sum_min: f32 = minw.iter().sum();
        let widths: Vec<f32> = if sum_max <= w {
            // (the extra width goes to the columns by their size)
            maxw.iter()
                .map(|m| m + (w - sum_max) * m / sum_max.max(1.0))
                .collect()
        } else if sum_min >= w {
            minw.iter().map(|m| m * w / sum_min).collect()
        } else {
            let extra = w - sum_min;
            let room = (sum_max - sum_min).max(0.001);
            minw.iter()
                .zip(&maxw)
                .map(|(mn, mx)| mn + extra * (mx - mn) / room)
                .collect()
        };
        let border = [0.62, 0.62, 0.62];
        for (ri, row) in cells.iter().enumerate() {
            let head = header && ri == 0;
            let wrapped: Vec<Vec<Line>> = row
                .iter()
                .enumerate()
                .map(|(ci, toks)| self.wrap(toks, (widths[ci] - 2.0 * padx).max(8.0), size))
                .collect();
            let total_lines = wrapped.iter().map(Vec::len).max().unwrap_or(1).max(1);
            let mut done = 0;
            while done < total_lines {
                let first = done == 0;
                // as many lines of the row as the page has room for (at least one, on a fresh page)
                let room = self.bottom() - self.y - if first { pady } else { 0.0 };
                let fit = (room / lh).floor() as i64;
                if fit < 1 && self.y > MT + 0.5 {
                    self.new_page();
                    continue;
                }
                let take = (fit.max(1) as usize).min(total_lines - done);
                let last = done + take == total_lines;
                let h = take as f32 * lh
                    + if first { pady } else { 0.0 }
                    + if last { pady } else { 0.0 };
                let top = self.y;
                self.bars_rect(top, h, bars);
                let mut cx = x;
                for (ci, lines) in wrapped.iter().enumerate() {
                    let cw = widths[ci];
                    if head {
                        self.rect(cx, top, cw, h, [0.9, 0.9, 0.9]);
                    }
                    let mut ly = top + if first { pady } else { 0.0 };
                    for line in lines.iter().skip(done).take(take) {
                        self.draw_line(line, cx + padx, ly, lh);
                        ly += lh;
                    }
                    cx += cw;
                }
                // the lines of the grid
                let mut vx = x;
                for cw in std::iter::once(&0.0f32).chain(widths.iter()) {
                    vx += cw;
                    self.rect(vx - 0.3, top, 0.6, h, border);
                }
                if first {
                    self.rect(x, top - 0.3, w, 0.6, border);
                }
                self.rect(x, top + h - 0.3, w, 0.6, border);
                self.y += h;
                done += take;
            }
        }
        self.gap(9.0, bars);
    }

    // --- the file --------------------------------------------------------------------------------------------------------------

    fn finish(mut self, title: &str) -> anyhow::Result<Vec<u8>> {
        // page numbers, when there is more than one page
        let total = self.pages.len();
        if total > 1 {
            for i in 0..total {
                let text = format!("{} / {}", i + 1, total);
                let look = Look {
                    size: 8.5,
                    bold: false,
                    color: GREY,
                    mono: false,
                };
                let toks = self.tokens(&[Span::plain(text)], look);
                let lines = self.wrap(&toks, 200.0, 8.5);
                if let Some(line) = lines.first() {
                    let lw = line.segs.last().map_or(0.0, |(dx, s)| dx + s.width);
                    // (drawn on page i: draw_line writes to the last page, so swap it to the end for a moment)
                    let page = self.pages.remove(i);
                    self.pages.push(page);
                    self.draw_line(line, (PW - lw) / 2.0, PH - MB + 26.0, 12.0);
                    let page = self.pages.pop().unwrap();
                    self.pages.insert(i, page);
                }
            }
        }
        let mut pdf = PdfFile::default();
        let catalog = pdf.alloc();
        let pages_id = pdf.alloc();
        let info = pdf.alloc();
        // fonts
        let mut font_ids: BTreeMap<usize, usize> = BTreeMap::new();
        for s in 0..self.slots.len() {
            let Some(slot) = &self.slots[s] else { continue };
            if slot.used.is_empty() {
                continue;
            }
            let keep: BTreeSet<u16> = slot.used.keys().copied().collect();
            let subset = subset_truetype(slot.data, &keep)
                .context("a font could not be cut down for the PDF")?;
            let tag: String = (0..6)
                .map(|i| (b'A' + ((s * 7 + i * 3 + keep.len()) % 26) as u8) as char)
                .collect();
            let base = slot
                .face
                .names()
                .into_iter()
                .find(|nm| nm.name_id == 6 && nm.is_unicode())
                .and_then(|nm| nm.to_string())
                .map(|st| {
                    st.chars()
                        .filter(char::is_ascii_alphanumeric)
                        .collect::<String>()
                })
                .filter(|st| !st.is_empty())
                .unwrap_or_else(|| format!("Font{s}"));
            let font_name = format!("{tag}+{base}");
            let file = pdf.stream(&format!("/Length1 {}", subset.len()), &subset, None)?;
            let bb = slot.face.global_bounding_box();
            let k = 1000.0 / slot.upem;
            let desc = pdf.add(
                format!(
                    "<< /Type /FontDescriptor /FontName /{font_name} /Flags 4 /FontBBox [{} {} {} {}] /ItalicAngle {} /Ascent {} /Descent {} /CapHeight {} /StemV 80 /FontFile2 {file} 0 R >>",
                    (bb.x_min as f32 * k) as i32,
                    (bb.y_min as f32 * k) as i32,
                    (bb.x_max as f32 * k) as i32,
                    (bb.y_max as f32 * k) as i32,
                    slot.face.italic_angle(),
                    (slot.asc * 1000.0) as i32,
                    -((slot.desc * 1000.0) as i32),
                    (slot.face.capital_height().map_or(slot.asc, |c| c as f32 / slot.upem) * 1000.0) as i32
                )
                .into_bytes(),
            );
            let mut w = String::from("[");
            for g in &keep {
                let _ = write!(w, " {g} [{}]", (slot.adv(*g) * 1000.0).round() as i32);
            }
            w.push_str(" ]");
            let cid = pdf.add(
                format!("<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{font_name} /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor {desc} 0 R /CIDToGIDMap /Identity /DW 1000 /W {w} >>").into_bytes(),
            );
            let mut cmap = String::from(
                "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
            );
            let entries: Vec<(&u16, &char)> = slot.used.iter().collect();
            for chunk in entries.chunks(100) {
                let _ = writeln!(cmap, "{} beginbfchar", chunk.len());
                for (g, c) in chunk {
                    let mut buf = [0u16; 2];
                    let hex: String = c
                        .encode_utf16(&mut buf)
                        .iter()
                        .map(|u| format!("{u:04X}"))
                        .collect();
                    let _ = writeln!(cmap, "<{g:04X}> <{hex}>");
                }
                cmap.push_str("endbfchar\n");
            }
            cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
            let tounicode = pdf.stream("", cmap.as_bytes(), None)?;
            let font = pdf.add(format!("<< /Type /Font /Subtype /Type0 /BaseFont /{font_name} /Encoding /Identity-H /DescendantFonts [{cid} 0 R] /ToUnicode {tounicode} 0 R >>").into_bytes());
            font_ids.insert(s, font);
        }
        // pictures
        let mut image_ids: Vec<Option<usize>> = vec![None; self.images.len()];
        let used_images: BTreeSet<usize> = self
            .pages
            .iter()
            .flat_map(|p| p.images.iter().copied())
            .collect();
        for &idx in &used_images {
            image_ids[idx] = Some(embed_image(&mut pdf, &self.images[idx])?);
        }
        // pages
        let mut page_ids = Vec::new();
        for page in &self.pages {
            let content = pdf.stream("", page.ops.as_bytes(), None)?;
            let mut annots = String::new();
            for (rect, link) in &page.annots {
                let url = &self.links[*link];
                let a = pdf.add(
                    format!("<< /Type /Annot /Subtype /Link /Rect [{} {} {} {}] /Border [0 0 0] /A << /S /URI /URI {} >> >>", n(rect[0]), n(rect[1]), n(rect[2]), n(rect[3]), pdf_ascii(url)).into_bytes(),
                );
                let _ = write!(annots, " {a} 0 R");
            }
            let mut res = String::from("<< /ProcSet [/PDF /Text /ImageB /ImageC] ");
            if !page.fonts.is_empty() {
                res.push_str("/Font << ");
                for f in &page.fonts {
                    if let Some(id) = font_ids.get(f) {
                        let _ = write!(res, "/F{f} {id} 0 R ");
                    }
                }
                res.push_str(">> ");
            }
            if !page.images.is_empty() {
                res.push_str("/XObject << ");
                for i in &page.images {
                    if let Some(id) = image_ids[*i] {
                        let _ = write!(res, "/Im{i} {id} 0 R ");
                    }
                }
                res.push_str(">> ");
            }
            res.push_str(">>");
            let annot_entry = if annots.is_empty() {
                String::new()
            } else {
                format!("/Annots [{annots} ]")
            };
            let id = pdf.add(format!("<< /Type /Page /Parent {pages_id} 0 R /MediaBox [0 0 {} {}] /Resources {res} /Contents {content} 0 R {annot_entry} >>", n(PW), n(PH)).into_bytes());
            page_ids.push(id);
        }
        let kids: String = page_ids.iter().map(|i| format!("{i} 0 R ")).collect();
        pdf.set(
            pages_id,
            format!(
                "<< /Type /Pages /Kids [{kids}] /Count {} >>",
                page_ids.len()
            )
            .into_bytes(),
        );
        pdf.set(
            catalog,
            format!("<< /Type /Catalog /Pages {pages_id} 0 R /PageMode /UseNone >>").into_bytes(),
        );
        pdf.set(
            info,
            format!(
                "<< /Title {} /Producer (rustyfiles) /Creator (rustyfiles) >>",
                pdf_text(title)
            )
            .into_bytes(),
        );
        Ok(pdf.finish(catalog, info))
    }
}

/// A picture as an image XObject: JPEG as it is, PNG as its pixels (with a soft mask when it is see-through).
fn embed_image(pdf: &mut PdfFile, img: &Image) -> anyhow::Result<usize> {
    if img.ext == "jpg" {
        if let Some((w, h, comps)) = crate::doc_read::jpeg_info(&img.data) {
            let cs = if comps == 1 {
                "/DeviceGray"
            } else {
                "/DeviceRGB"
            };
            return pdf.stream(&format!("/Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace {cs} /BitsPerComponent 8"), &img.data, Some("DCTDecode"));
        }
    }
    let rgba = image::load_from_memory(&img.data)
        .context("a picture of the document could not be read")?
        .to_rgba8();
    rgba_xobject(pdf, rgba.width(), rgba.height(), rgba.as_raw())
}

/// An image XObject from 8-bit RGBA (lossless: deflated RGB, and a soft mask when any pixel is see-through).
fn rgba_xobject(pdf: &mut PdfFile, w: u32, h: u32, rgba: &[u8]) -> anyhow::Result<usize> {
    let mut rgb = Vec::with_capacity(rgba.len() / 4 * 3);
    let mut alpha = Vec::with_capacity(rgba.len() / 4);
    let mut see_through = false;
    for p in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&p[..3]);
        alpha.push(p[3]);
        see_through |= p[3] != 255;
    }
    let mask = if see_through {
        Some(pdf.stream(&format!("/Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceGray /BitsPerComponent 8"), &alpha, None)?)
    } else {
        None
    };
    let smask = mask.map(|m| format!(" /SMask {m} 0 R")).unwrap_or_default();
    pdf.stream(&format!("/Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB /BitsPerComponent 8{smask}"), &rgb, None)
}

/// A document as a PDF file's bytes. `notes` gets what the PDF could not keep.
pub fn document_pdf(
    doc: &Document,
    fonts: &FontFiles,
    notes: &mut Vec<String>,
) -> anyhow::Result<Vec<u8>> {
    let mut g = Gen::new(fonts)?;
    g.blocks(&doc.blocks, ML, CONTENT_W, &[], BLACK, false);
    if g.too_long {
        bail!("the document would make more than {MAX_PAGES} pages; split it first");
    }
    if g.missing > 0 {
        notes.push(format!(
            "{} character(s) have no glyph in the fonts and show as empty boxes",
            g.missing
        ));
    }
    if g.rtl {
        notes.push("right-to-left text is not shaped: Arabic and Hebrew letters are not joined or reversed".to_string());
    }
    g.finish(&doc.title)
}

// ---------------------------------------------------------------------------------------------------------------------------
// pictures, one to a page
// ---------------------------------------------------------------------------------------------------------------------------

/// Pictures written one to a page (the page is the picture's size, at most A4's long side). Each picture is added and let go of at
/// once, so a hundred photographs never wait in memory together.
pub struct PicturePdf {
    pdf: PdfFile,
    catalog: usize,
    pages_id: usize,
    info: usize,
    pages: Vec<usize>,
}

impl Default for PicturePdf {
    fn default() -> Self {
        Self::new()
    }
}

impl PicturePdf {
    pub fn new() -> Self {
        let mut pdf = PdfFile::default();
        let (catalog, pages_id, info) = (pdf.alloc(), pdf.alloc(), pdf.alloc());
        PicturePdf {
            pdf,
            catalog,
            pages_id,
            info,
            pages: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.pages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// Adds a picture (8-bit RGBA) as a page. `lossless` keeps every pixel (deflated); otherwise it is stored as a JPEG of `quality`
    /// (1 to 100), see-through parts on white.
    pub fn add(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        lossless: bool,
        quality: u8,
    ) -> anyhow::Result<()> {
        ensure!(
            width > 0 && height > 0 && rgba.len() as u64 == width as u64 * height as u64 * 4,
            "the picture's data does not fit its size"
        );
        let xobj = if lossless {
            rgba_xobject(&mut self.pdf, width, height, rgba)?
        } else {
            let jpeg = crate::encode_picture(
                crate::Picture {
                    width,
                    height,
                    rgba,
                },
                crate::PictureFormat::Jpeg,
                &crate::PictureOptions {
                    quality,
                    max_side: None,
                    ..Default::default()
                },
            )?;
            self.pdf.stream(&format!("/Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /DeviceRGB /BitsPerComponent 8"), &jpeg, Some("DCTDecode"))?
        };
        // 96 dots an inch, the long side no longer than A4's
        let (mut pw, mut ph) = (width as f32 * 0.75, height as f32 * 0.75);
        let long = pw.max(ph);
        if long > 841.89 {
            let k = 841.89 / long;
            pw *= k;
            ph *= k;
        }
        let (pw, ph) = (pw.max(8.0), ph.max(8.0));
        let content = self.pdf.stream(
            "",
            format!("q {} 0 0 {} 0 0 cm /Im0 Do Q\n", n(pw), n(ph)).as_bytes(),
            None,
        )?;
        let page = self.pdf.add(
            format!(
                "<< /Type /Page /Parent {} 0 R /MediaBox [0 0 {} {}] /Resources << /ProcSet [/PDF /ImageC] /XObject << /Im0 {xobj} 0 R >> >> /Contents {content} 0 R >>",
                self.pages_id,
                n(pw),
                n(ph)
            )
            .into_bytes(),
        );
        self.pages.push(page);
        Ok(())
    }

    pub fn finish(mut self, title: &str) -> Vec<u8> {
        let kids: String = self.pages.iter().map(|i| format!("{i} 0 R ")).collect();
        self.pdf.set(
            self.pages_id,
            format!(
                "<< /Type /Pages /Kids [{kids}] /Count {} >>",
                self.pages.len()
            )
            .into_bytes(),
        );
        self.pdf.set(
            self.catalog,
            format!("<< /Type /Catalog /Pages {} 0 R >>", self.pages_id).into_bytes(),
        );
        self.pdf.set(
            self.info,
            format!(
                "<< /Title {} /Producer (rustyfiles) /Creator (rustyfiles) >>",
                pdf_text(title)
            )
            .into_bytes(),
        );
        self.pdf.finish(self.catalog, self.info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every object's offset in the cross-reference table points at "N 0 obj", and the file ends as a PDF does.
    fn check_structure(pdf: &[u8]) -> usize {
        assert!(pdf.starts_with(b"%PDF-1.5"));
        assert!(pdf.ends_with(b"%%EOF\n"));
        let text = String::from_utf8_lossy(pdf);
        let xref_at: usize = text
            .rsplit("startxref\n")
            .next()
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(pdf[xref_at..].starts_with(b"xref\n"));
        let table = String::from_utf8_lossy(&pdf[xref_at..]);
        let mut lines = table.lines().skip(1);
        let count: usize = lines
            .next()
            .unwrap()
            .split(' ')
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        lines.next(); // the free entry
        for i in 1..count {
            let off: usize = lines.next().unwrap()[..10].parse().unwrap();
            assert!(
                pdf[off..].starts_with(format!("{i} 0 obj").as_bytes()),
                "object {i} is not at {off}"
            );
        }
        count - 1
    }

    fn fonts() -> Option<FontFiles> {
        system_fonts()
    }

    #[test]
    fn a_document_makes_a_well_formed_pdf_with_many_pages() {
        let Some(f) = fonts() else { return };
        let mut md = String::from("# Rapor ÇŞĞİÖÜ çşğıöü\n\n");
        for i in 0..120 {
            md.push_str(&format!("Paragraf {i}: Hızlı kahverengi tilki tembel köpeğin üzerinden atladı, **kalın** ve *eğik* ve `kod` ile [bağlantı](https://example.com/{i}). Aynı satırda çok uzun bir sözcük: {}\n\n", "x".repeat(150)));
        }
        md.push_str("- bir\n- iki\n  - içte\n\n1. a\n2. b\n\n```\nfn main() {\n    println!(\"hi\");\n}\n```\n\n> alıntı\n\n| a | b |\n|---|---|\n| 1 | 2 |\n");
        let doc = crate::doc_read::markdown(&md, None);
        let mut notes = Vec::new();
        let pdf = document_pdf(&doc, &f, &mut notes).unwrap();
        let objects = check_structure(&pdf);
        assert!(objects > 20);
        let text = String::from_utf8_lossy(&pdf);
        let pages = text.matches("/Type /Page ").count();
        assert!(pages >= 4, "{pages} pages");
        assert!(text.contains(&format!("/Count {pages}")));
        assert!(text.contains("/URI (https://example.com/5)"));
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    fn the_cut_down_font_still_has_its_glyphs() {
        let Some(f) = fonts() else { return };
        let face = ttf_parser::Face::parse(&f.regular, 0).unwrap();
        let keep: BTreeSet<u16> = "Aİğş"
            .chars()
            .map(|c| face.glyph_index(c).unwrap().0)
            .collect();
        let small = subset_truetype(&f.regular, &keep).unwrap();
        assert!(
            small.len() < f.regular.len() / 4,
            "{} of {}",
            small.len(),
            f.regular.len()
        );
        let cut = ttf_parser::Face::parse(&small, 0).unwrap();
        for c in "Aİğş".chars() {
            let g = face.glyph_index(c).unwrap();
            assert_eq!(cut.glyph_hor_advance(g), face.glyph_hor_advance(g));
            assert!(
                cut.outline_glyph(g, &mut Counter(0)).is_some(),
                "{c} has an outline"
            );
        }
        let other = face.glyph_index('Z').unwrap();
        assert!(
            cut.outline_glyph(other, &mut Counter(0)).is_none(),
            "a glyph not kept is empty"
        );
    }

    struct Counter(usize);
    impl ttf_parser::OutlineBuilder for Counter {
        fn move_to(&mut self, _: f32, _: f32) {
            self.0 += 1;
        }
        fn line_to(&mut self, _: f32, _: f32) {}
        fn quad_to(&mut self, _: f32, _: f32, _: f32, _: f32) {}
        fn curve_to(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32) {}
        fn close(&mut self) {}
    }

    #[test]
    fn pictures_make_one_page_each() {
        let mut p = PicturePdf::new();
        let rgba: Vec<u8> = (0..40 * 20)
            .flat_map(|i| [(i % 255) as u8, 80, 160, if i % 7 == 0 { 0 } else { 255 }])
            .collect();
        p.add(&rgba, 40, 20, true, 90).unwrap();
        p.add(&rgba, 40, 20, false, 90).unwrap();
        let pdf = p.finish("pictures");
        check_structure(&pdf);
        let text = String::from_utf8_lossy(&pdf);
        assert_eq!(text.matches("/Type /Page ").count(), 2);
        assert!(text.contains("/DCTDecode") && text.contains("/SMask"));
        assert!(text.contains("/MediaBox [0 0 30 15]"));
    }

    #[test]
    fn a_missing_glyph_and_right_to_left_text_are_said() {
        let Some(f) = fonts() else { return };
        let doc = Document {
            blocks: vec![Block::Para(vec![Span::plain(
                "ok \u{05D0}\u{05D1} \u{4E2D}",
            )])],
            ..Document::default()
        };
        let mut notes = Vec::new();
        document_pdf(&doc, &f, &mut notes).unwrap();
        assert!(
            notes.iter().any(|n| n.contains("right-to-left")),
            "{notes:?}"
        );
    }
}
