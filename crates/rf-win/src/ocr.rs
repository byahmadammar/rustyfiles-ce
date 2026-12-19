//! The text in a picture, read by Windows' own OCR engine (Windows.Media.Ocr, part of Windows 10 and 11): no extra library, and nothing
//! leaves the PC. The engine reads the languages the user has installed with their "optical character recognition" part (a language
//! pack brings it); the first of the user's own languages it knows is used.
//!
//! WinRT calls block (`.join()`): use a worker thread, never the UI thread.

use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;

use crate::thumbs::Bgra;

/// One word the engine read, and where it is on the picture that was given (pixels, from the top left corner).
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Word {
    /// How far a point is from the word's box (0 inside it).
    fn distance(&self, x: f32, y: f32) -> f32 {
        let dx = (self.x - x).max(x - (self.x + self.w)).max(0.0);
        let dy = (self.y - y).max(y - (self.y + self.h)).max(0.0);
        (dx * dx + dy * dy).sqrt()
    }
}

/// A word's place in the reading order: its line, then its place in the line.
pub type At = (usize, usize);

/// What the engine read: the lines in reading order, each with its words.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Text {
    pub lines: Vec<Vec<Word>>,
    /// Whether the words of a line are written with spaces between them. Japanese and Chinese are not: the engine gives their
    /// characters as words, and a space between each would have to be taken out again by hand.
    pub spaced: bool,
}

impl Text {
    pub fn is_empty(&self) -> bool {
        self.lines.iter().all(Vec::is_empty)
    }

    /// Every word with its place, in reading order.
    pub fn words(&self) -> impl Iterator<Item = (At, &Word)> {
        self.lines.iter().enumerate().flat_map(|(l, words)| {
            words
                .iter()
                .enumerate()
                .map(move |(w, word)| ((l, w), word))
        })
    }

    /// The first and the last word, for "select all". `None` when nothing was read.
    pub fn bounds(&self) -> Option<(At, At)> {
        let first = self.words().next()?.0;
        let last = self.words().last()?.0;
        Some((first, last))
    }

    /// All of it: a line of the picture is a line of the text.
    pub fn all(&self) -> String {
        self.bounds()
            .map(|(a, b)| self.between(a, b))
            .unwrap_or_default()
    }

    /// The text from word `a` to word `b` (either way round), both included.
    pub fn between(&self, a: At, b: At) -> String {
        let (from, to) = if a <= b { (a, b) } else { (b, a) };
        let gap = if self.spaced { " " } else { "" };
        let mut out = Vec::new();
        for (l, words) in self.lines.iter().enumerate().take(to.0 + 1).skip(from.0) {
            let start = if l == from.0 { from.1 } else { 0 };
            let end = if l == to.0 {
                (to.1 + 1).min(words.len())
            } else {
                words.len()
            };
            if start < end {
                out.push(
                    words[start..end]
                        .iter()
                        .map(|w| w.text.as_str())
                        .collect::<Vec<_>>()
                        .join(gap),
                );
            }
        }
        out.join("\r\n")
    }

    /// Whether word `at` lies between `a` and `b` (either way round), both included.
    pub fn is_between(at: At, a: At, b: At) -> bool {
        let (from, to) = if a <= b { (a, b) } else { (b, a) };
        from <= at && at <= to
    }

    /// The word under a point of the picture, allowing `margin` pixels around each word.
    pub fn word_under(&self, x: f32, y: f32, margin: f32) -> Option<At> {
        self.words()
            .filter(|(_, w)| w.distance(x, y) <= margin)
            .min_by(|a, b| a.1.distance(x, y).total_cmp(&b.1.distance(x, y)))
            .map(|(at, _)| at)
    }

    /// The word nearest to a point of the picture: where a selection being dragged ends. The line comes first (the one the point is
    /// level with, else the nearest above or below), then its word nearest to the point: past the end of a line is its last word, as in
    /// a text box, even when a word of another line is closer.
    pub fn nearest(&self, x: f32, y: f32) -> Option<At> {
        let off_line = |words: &[Word]| {
            let top = words.iter().map(|w| w.y).fold(f32::INFINITY, f32::min);
            let bottom = words
                .iter()
                .map(|w| w.y + w.h)
                .fold(f32::NEG_INFINITY, f32::max);
            (top - y).max(y - bottom).max(0.0)
        };
        let (l, words) = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.is_empty())
            .min_by(|a, b| off_line(a.1).total_cmp(&off_line(b.1)))?;
        let w = words
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.distance(x, y).total_cmp(&b.1.distance(x, y)))?
            .0;
        Some((l, w))
    }
}

/// Why no text came out of a picture.
#[derive(Debug, PartialEq, Eq)]
pub enum OcrError {
    /// Windows knows no OCR language here (none of the installed language packs has its "optical character recognition" part).
    NoLanguage,
    /// The engine failed (the message is for the log).
    Failed(String),
}

impl std::fmt::Display for OcrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OcrError::NoLanguage => f.write_str("no OCR language is installed"),
            OcrError::Failed(e) => write!(f, "OCR failed: {e}"),
        }
    }
}

impl std::error::Error for OcrError {}

impl From<windows::core::Error> for OcrError {
    fn from(e: windows::core::Error) -> Self {
        OcrError::Failed(e.message().to_string())
    }
}

/// Languages whose words are written without spaces between them.
fn spaced_language(tag: &str) -> bool {
    let primary = tag
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    !matches!(primary.as_str(), "ja" | "zh" | "th" | "lo" | "km" | "my")
}

/// WinRT needs the calling thread in an apartment; a worker thread may have none yet.
fn ensure_apartment() {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    // S_FALSE / RPC_E_CHANGED_MODE (already initialized, maybe as STA) are fine for WinRT
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// The engine for the first of the user's languages that has OCR, else for any language that has it.
fn engine() -> Result<OcrEngine, OcrError> {
    if let Ok(e) = OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(e);
    }
    let languages = OcrEngine::AvailableRecognizerLanguages()?;
    let first: Option<Language> = languages.into_iter().next();
    let first = first.ok_or(OcrError::NoLanguage)?;
    OcrEngine::TryCreateFromLanguage(&first).map_err(|_| OcrError::NoLanguage)
}

/// The scale the picture is read at. A picture larger than the engine takes is made smaller. A smaller one is read larger, up to
/// [`UPSCALE`] times and [`UPSCALE_TO`] pixels: screen text (10 to 16 pixels high) read at its own size came out with more than
/// twice the mistakes (lines drawn in 7 fonts at 8 sizes: 1909 wrong characters at x1, 882 at x2, 673 at x2.5, 746 at x3).
fn read_scale(width: u32, height: u32, max_side: u32) -> f32 {
    let longest = width.max(height).max(1) as f32;
    let max_side = max_side.max(1) as f32;
    if longest > max_side {
        return max_side / longest;
    }
    (UPSCALE_TO.min(max_side) / longest).clamp(1.0, UPSCALE)
}

const UPSCALE: f32 = 2.5;
/// (larger costs time for nothing: the text of a whole 1920 px screen is read at about x2)
const UPSCALE_TO: f32 = 4000.0;

/// The pixels as the engine reads them: see-through ones laid on white (black text on a see-through background would otherwise be
/// black on black), and at `scale`.
fn prepared(img: &Bgra, scale: f32) -> Option<Bgra> {
    let mut data = img.data.clone();
    for px in data.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a < 255 {
            for c in &mut px[..3] {
                *c = ((*c as u32 * a + 255 * (255 - a)) / 255) as u8;
            }
            px[3] = 255;
        }
    }
    if (scale - 1.0).abs() < f32::EPSILON {
        return Some(Bgra {
            width: img.width,
            height: img.height,
            data,
        });
    }
    use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer, images};
    let nw = ((img.width as f32 * scale).round() as u32).max(1);
    let nh = ((img.height as f32 * scale).round() as u32).max(1);
    let src = images::ImageRef::new(img.width, img.height, &data, PixelType::U8x4).ok()?;
    let mut dst = images::Image::new(nw, nh, PixelType::U8x4);
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
        .use_alpha(false);
    Resizer::new().resize(&src, &mut dst, &options).ok()?;
    Some(Bgra {
        width: nw,
        height: nh,
        data: dst.into_vec(),
    })
}

/// Reads the text of a picture (B G R A, top row first). Blocks for tens to hundreds of milliseconds: a worker thread only.
pub fn recognize(img: &Bgra) -> Result<Text, OcrError> {
    if img.width == 0
        || img.height == 0
        || img.data.len() != img.width as usize * img.height as usize * 4
    {
        return Err(OcrError::Failed(
            "the picture is not the size it says".into(),
        ));
    }
    ensure_apartment();
    let scale = read_scale(
        img.width,
        img.height,
        OcrEngine::MaxImageDimension().unwrap_or(2600),
    );
    read_at(img, scale)
}

/// [`recognize`] at a given scale.
fn read_at(img: &Bgra, scale: f32) -> Result<Text, OcrError> {
    let engine = engine()?;
    let spaced = engine
        .RecognizerLanguage()
        .and_then(|l| l.LanguageTag())
        .map(|t| spaced_language(&t.to_string()))
        .unwrap_or(true);
    let pixels = prepared(img, scale)
        .ok_or_else(|| OcrError::Failed("the picture could not be resized".into()))?;
    let writer = DataWriter::new()?;
    writer.WriteBytes(&pixels.data)?;
    let buffer = writer.DetachBuffer()?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        pixels.width as i32,
        pixels.height as i32,
    )?;
    drop(pixels);
    let result = engine.RecognizeAsync(&bitmap)?.join()?;
    let mut lines = Vec::new();
    for line in result.Lines()? {
        let mut words = Vec::new();
        for word in line.Words()? {
            let r = word.BoundingRect()?;
            // (the boxes come back in the pixels that were read: back to the picture's own)
            words.push(Word {
                text: word.Text()?.to_string(),
                x: r.X / scale,
                y: r.Y / scale,
                w: r.Width / scale,
                h: r.Height / scale,
            });
        }
        if !words.is_empty() {
            lines.push(words);
        }
    }
    Ok(Text { lines, spaced })
}

/// [`recognize`] for an encoded picture (a PNG from the clipboard or a snip).
pub fn recognize_encoded(bytes: &[u8]) -> Result<Text, OcrError> {
    let img = image::load_from_memory(bytes)
        .map_err(|e| OcrError::Failed(e.to_string()))?
        .into_rgba8();
    let (width, height) = img.dimensions();
    let mut data = img.into_raw();
    for px in data.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    recognize(&Bgra {
        width,
        height,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, x: f32, y: f32) -> Word {
        Word {
            text: text.into(),
            x,
            y,
            w: 40.0,
            h: 12.0,
        }
    }

    fn sample(spaced: bool) -> Text {
        Text {
            lines: vec![
                vec![
                    word("Bonjour", 10.0, 10.0),
                    word("le", 60.0, 10.0),
                    word("monde", 110.0, 10.0),
                ],
                vec![word("Deuxième", 10.0, 30.0), word("ligne", 60.0, 30.0)],
            ],
            spaced,
        }
    }

    #[test]
    fn a_selection_reads_in_order_whichever_way_it_was_dragged_with_one_line_per_line() {
        let t = sample(true);
        assert_eq!(t.between((0, 1), (1, 0)), "le monde\r\nDeuxième");
        assert_eq!(t.between((1, 0), (0, 1)), "le monde\r\nDeuxième");
        assert_eq!(t.between((0, 2), (0, 2)), "monde");
        assert_eq!(t.all(), "Bonjour le monde\r\nDeuxième ligne");
        assert_eq!(t.bounds(), Some(((0, 0), (1, 1))));
        assert!(Text::is_between((0, 2), (1, 0), (0, 1)));
        assert!(!Text::is_between((1, 1), (0, 1), (1, 0)));
    }

    #[test]
    fn words_of_languages_without_spaces_are_joined_without_them() {
        let t = Text {
            lines: vec![vec![
                word("日", 0.0, 0.0),
                word("本", 40.0, 0.0),
                word("語", 80.0, 0.0),
            ]],
            spaced: false,
        };
        assert_eq!(t.all(), "日本語");
        assert!(!spaced_language("ja"));
        assert!(!spaced_language("zh-Hans-CN"));
        assert!(spaced_language("fr-FR"));
        assert!(spaced_language("tr"));
        assert!(spaced_language(""));
    }

    #[test]
    fn nothing_read_is_empty_and_selects_nothing() {
        let t = Text {
            lines: vec![],
            spaced: true,
        };
        assert!(t.is_empty());
        assert_eq!(t.bounds(), None);
        assert_eq!(t.all(), "");
        assert_eq!(t.nearest(0.0, 0.0), None);
    }

    #[test]
    fn the_word_under_the_pointer_and_the_nearest_one() {
        let t = sample(true);
        assert_eq!(t.word_under(70.0, 15.0, 0.0), Some((0, 1)));
        // between two lines, in no word: only with a margin
        assert_eq!(t.word_under(70.0, 25.0, 0.0), None);
        assert_eq!(t.word_under(70.0, 25.0, 4.0), Some((0, 1)));
        // far right of the second line: the last word of that line, though a word of the first one is closer
        assert_eq!(t.nearest(400.0, 36.0), Some((1, 1)));
        // between the lines: the line nearer to the point
        assert_eq!(t.nearest(70.0, 25.0), Some((0, 1)));
        assert_eq!(t.nearest(70.0, 28.0), Some((1, 1)));
        // above everything: the first line
        assert_eq!(t.nearest(0.0, -50.0), Some((0, 0)));
        assert_eq!(t.word_under(400.0, 36.0, 4.0), None);
    }

    #[test]
    fn small_pictures_are_read_larger_and_large_ones_smaller() {
        assert_eq!(read_scale(600, 200, 10_000), 2.5);
        assert_eq!(read_scale(1600, 300, 10_000), 2.5);
        assert_eq!(read_scale(2000, 1000, 10_000), 2.0);
        assert_eq!(read_scale(4000, 3000, 10_000), 1.0);
        assert_eq!(read_scale(6000, 3000, 10_000), 1.0);
        assert_eq!(read_scale(5200, 1000, 2600), 0.5);
        // a small picture is not made larger than the engine takes
        assert_eq!(read_scale(1000, 100, 1500), 1.5);
        assert_eq!(read_scale(1500, 100, 1500), 1.0);
        assert_eq!(read_scale(0, 0, 0), 1.0);
    }

    #[test]
    fn see_through_pixels_are_laid_on_white() {
        let img = Bgra {
            width: 2,
            height: 1,
            data: vec![0, 0, 0, 0, 10, 20, 30, 255],
        };
        let p = prepared(&img, 1.0).unwrap();
        assert_eq!(p.data, vec![255, 255, 255, 255, 10, 20, 30, 255]);
        let half = Bgra {
            width: 1,
            height: 1,
            data: vec![0, 0, 0, 128],
        };
        assert_eq!(prepared(&half, 1.0).unwrap().data, vec![127, 127, 127, 255]);
        let big = prepared(&img, 2.0).unwrap();
        assert_eq!((big.width, big.height, big.data.len()), (4, 2, 32));
    }

    /// Draws `lines` in black Segoe UI on white, `size` pixels high, the way a screen shows text.
    fn drawn(lines: &[&str], size: f32) -> Bgra {
        use resvg::{tiny_skia, usvg};
        let (w, line_h) = (900u32, size * 1.6);
        let h = (line_h * lines.len() as f32 + size).ceil() as u32;
        let texts: String = lines
            .iter()
            .enumerate()
            .map(|(i, l)| {
                format!(
                    r#"<text x="12" y="{}" font-family="Segoe UI" font-size="{size}">{l}</text>"#,
                    size + line_h * i as f32
                )
            })
            .collect();
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}"><rect width="100%" height="100%" fill="white"/>{texts}</svg>"#
        );
        let mut opt = usvg::Options::default();
        opt.fontdb_mut().load_system_fonts();
        let tree = usvg::Tree::from_str(&svg, &opt).unwrap();
        let mut pix = tiny_skia::Pixmap::new(w, h).unwrap();
        resvg::render(&tree, tiny_skia::Transform::identity(), &mut pix.as_mut());
        let mut data = pix.take();
        for px in data.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Bgra {
            width: w,
            height: h,
            data,
        }
    }

    /// Windows' own engine on text drawn here, at the size of a screen's text: runs only where an OCR language is installed (a build
    /// machine may have none).
    #[test]
    #[ignore = "needs an OCR language installed in Windows"]
    fn reads_screen_sized_text() {
        // (no "l" beside an "I": in Segoe UI the two are the same stroke, and the engine may take either for the other)
        let lines = ["Copy the text of a snip", "Invoice 2026-12-06 sum 1234.50"];
        let text = recognize(&drawn(&lines, 15.0)).unwrap();
        assert_eq!(text.lines.len(), 2, "{text:?}");
        assert_eq!(text.all(), lines.join("\r\n"));
        // the boxes are on the picture that was given, not on the larger one that was read
        let first = &text.lines[0][0];
        assert!(
            first.x >= 8.0 && first.x <= 16.0 && first.y >= 2.0 && first.y <= 15.0,
            "{first:?}"
        );
    }
}
