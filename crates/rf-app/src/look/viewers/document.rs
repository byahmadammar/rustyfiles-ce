//! Documents shown without the program that made them: Word, Excel, PowerPoint and
//! OpenDocument files, RTF and HTML as formatted text; SQLite databases, crash dumps and
//! prefetch files as a summary (`rf_win::docs` turns them into Markdown or HTML). Text and
//! structure only: no fonts, pictures or page layout.
//!
//! The file is read on a background thread; "Opening…" shows until it is ready.

use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::*;

use crate::look::viewer::{Prepared, Probe, Viewer};
use crate::t;
use rf_win::docs::{Doc, Kind};

#[derive(Default)]
pub struct DocumentViewer {
    view: Option<Entity<DocView>>,
}

struct DocView {
    /// None while the file is being read.
    doc: Option<Result<Doc, String>>,
    /// The document as rendered text, once it is read (kept so that Ctrl+A can select all of it).
    text: Option<Entity<TextViewState>>,
}

impl Render for DocView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let p = crate::theme::Palette::for_window(window);
        let page = div()
            .id("dl-doc-scroll")
            .size_full()
            .overflow_y_scroll()
            .bg(p.content_bg)
            .text_color(p.text)
            .px_8()
            .py_6();
        match (&self.doc, &self.text) {
            (Some(Err(e)), _) => div()
                .size_full()
                .p_4()
                .text_color(p.danger)
                .child(crate::i18n::td(e))
                .into_any_element(),
            // (a document comes as Markdown: its right-to-left paragraphs are drawn by `rtl_markdown`, as a Markdown file's)
            (_, Some(text)) => page
                .child(
                    TextView::new(text)
                        .selectable(true)
                        .markdown_extensions(super::rtl_markdown::extensions())
                        .on_link_click(|url, ev, window, cx| {
                            if super::rtl_markdown::click_opens(ev) {
                                super::rtl_markdown::open_link(url, window, cx)
                            }
                        }),
                )
                .into_any_element(),
            _ => div()
                .size_full()
                .p_6()
                .text_sm()
                .text_color(p.text_secondary)
                .child(t!("Açılıyor…"))
                .into_any_element(),
        }
    }
}

fn kind(f: &Probe) -> Option<Kind> {
    if !f.is_file() {
        return None;
    }
    rf_win::docs::kind_of(&f.ext, &f.head)
}

impl Viewer for DocumentViewer {
    fn name(&self) -> &'static str {
        "document"
    }
    fn priority(&self) -> i32 {
        // ahead of the archive viewer (a docx is a zip) and the text viewer (HTML, RTF)
        -4
    }
    fn can_handle(&self, f: &Probe) -> bool {
        kind(f).is_some()
    }
    fn prepare(&mut self, f: &Probe, cx: &mut App) -> Prepared {
        let (path, kind) = (f.path.clone(), kind(f));
        self.view = Some(cx.new(|cx| {
            if let Some(kind) = kind {
                let task = cx.background_spawn(async move {
                    rf_win::docs::read(&path, kind, &|s| crate::i18n::t(s).to_string())
                        .map_err(|e| format!("{e:#}"))
                });
                cx.spawn(async move |this, cx| {
                    let doc = task.await;
                    let _ = this.update(cx, |v: &mut DocView, cx| {
                        let md = match &doc {
                            Ok(Doc::Markdown(md)) => Some(md.clone()),
                            // (as Markdown: the toolkit's HTML parser closes the app on many pages, see `html_page_as_text`, issue 802)
                            Ok(Doc::Html(html)) => Some(super::markdown::html_page_as_text(html)),
                            Err(_) => None,
                        };
                        v.text = md.map(|md| cx.new(|cx| TextViewState::markdown(&md, cx)));
                        v.doc = Some(doc);
                        cx.notify();
                    });
                })
                .detach();
            }
            DocView {
                doc: None,
                text: None,
            }
        }));
        Prepared::new((900.0, 760.0), super::file_name(&f.path))
    }
    fn render(&mut self, _window: &mut Window, _cx: &mut App) -> AnyElement {
        match &self.view {
            Some(v) => v.clone().into_any_element(),
            None => div().into_any_element(),
        }
    }
    fn on_key(&mut self, key: &str, mods: &Modifiers, _window: &mut Window, cx: &mut App) -> bool {
        let text = self.view.as_ref().and_then(|v| v.read(cx).text.clone());
        super::markdown::select_all_key(text.as_ref(), key, mods, cx)
    }
    fn cleanup(&mut self) {
        self.view = None;
    }
}
