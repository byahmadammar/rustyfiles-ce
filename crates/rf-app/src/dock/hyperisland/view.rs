//! HyperIsland's window content: the capsule (`super::capsule_now`: where it is at this frame) with the activity in front (a symbol,
//! its words, a level bar for the volume and the brightness), the small circle of the one before it, and the expanded form the
//! user's click opens. Each frame the glass's shape and the window's region follow the capsule (sent from the message loop, as a
//! growing panel's are).

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_win::dock::hyperisland::{Activity, Form};

use super::super::panel_parts::Look;
use super::Event;
use crate::glass_watch::{self, PopupGlass};
use crate::t;

pub struct HyperView {
    hwnd: isize,
    popup: Option<PopupGlass>,
    _watch: Option<Task<()>>,
    shown: bool,
    focus: FocusHandle,
    /// A first click waits out the double-click time before it opens the expanded form: a double click only cycles.
    pending_expand: Option<Task<()>>,
    _activation: Option<Subscription>,
    /// The capsule's shape last sent to the glass and the region (window device px, x y w h): nothing is sent while it stands.
    sent: Option<[f32; 4]>,
    /// The playing track's cover as a picture GPUI draws, with the number of the cover it was made from (made once per cover).
    cover: Option<(u64, std::sync::Arc<RenderImage>)>,
}

impl HyperView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        // a click elsewhere (another program takes the foreground) puts the expanded form back
        let activation = cx.observe_window_activation(window, |_, window, cx| {
            if !window.is_window_active()
                && super::model(cx).is_some_and(|m| m.form() == Form::Expanded)
            {
                cx.defer(|cx| super::apply(Event::Collapse, cx));
            }
        });
        HyperView {
            hwnd: crate::look::window::hwnd_of(window),
            popup: None,
            _watch: None,
            shown: false,
            focus: cx.focus_handle(),
            pending_expand: None,
            _activation: Some(activation),
            sent: None,
            cover: None,
        }
    }

    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    /// The window is on the screen: its glass is a shape that follows the capsule.
    pub fn on_shown(&mut self, dark: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.shown = true;
        self.sent = None;
        if self.popup.is_none() {
            let (shape, radius) = super::capsule_now(cx)
                .map_or(([0.0, 0.0, 1.0, 1.0], 0.5), |(r, _, s)| {
                    ([r[0] * s, r[1] * s, r[2] * s, r[3] * s], r[3] * s / 2.0)
                });
            self.popup = Some(PopupGlass::start_dock_panel_shaped(
                self.hwnd, dark, shape, radius,
            ));
            self._watch = Some(glass_watch::watch(cx, |this: &mut Self| {
                this.popup.as_mut()
            }));
        }
        cx.notify();
    }

    /// The glass's shape and the window's region become the capsule's (device px in the window), from the message loop.
    fn follow(&mut self, shape: [f32; 4], dark: bool, cx: &mut Context<Self>) {
        if self.sent == Some(shape) {
            return;
        }
        self.sent = Some(shape);
        let hwnd = self.hwnd;
        let radius = (shape[3] / 2.0).max(0.0);
        cx.spawn(async move |_, _| {
            rf_win::glass::set_options(
                hwnd,
                rf_win::glass::GlassOptions {
                    dark,
                    radius_px: Some(radius),
                    cut_corners: true,
                    shape: Some(shape),
                    shadow: None,
                },
            );
            let mut rc = windows::Win32::Foundation::RECT::default();
            let _ = unsafe {
                windows::Win32::UI::WindowsAndMessaging::GetClientRect(
                    windows::Win32::Foundation::HWND(hwnd as *mut _),
                    &mut rc,
                )
            };
            rf_win::dock::hit::set_region(
                hwnd,
                &rf_win::dock::hit::parts(
                    shape,
                    radius,
                    &[],
                    rc.right - rc.left,
                    rc.bottom - rc.top,
                ),
            );
        })
        .detach();
    }

    /// The cover of a music activity's track, when Windows gave one: made into a picture once per cover.
    fn cover_of(&mut self, a: &Activity) -> Option<std::sync::Arc<RenderImage>> {
        let Activity::Music { title, .. } = a else {
            return None;
        };
        let art = super::sources::cover_for(title)?;
        if self.cover.as_ref().map(|c| c.0) != Some(art.id) {
            self.cover = super::super::control_centre::art_image(&art).map(|i| (art.id, i));
        }
        self.cover.as_ref().map(|c| c.1.clone())
    }

    pub fn on_hidden(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.shown = false;
        self.popup = None;
        self._watch = None;
        cx.notify();
    }
}

/// The symbol of an activity.
fn icon_of(a: &Activity) -> L {
    match a {
        Activity::Volume { muted: true, .. } => L::VolumeX,
        Activity::Volume { level, .. } if *level < 0.5 => L::Volume,
        Activity::Volume { .. } => L::Volume2,
        Activity::Brightness { .. } => L::Sun,
        Activity::Headset { .. } => L::Headphones,
        Activity::Power { plugged: true, .. } => L::BatteryCharging,
        Activity::Power { .. } => L::BatteryLow,
        Activity::Language { .. } => L::Keyboard,
        Activity::SafeToRemove { .. } => L::Usb,
        Activity::Music { .. } => L::Music,
    }
}

/// What the island says: its main words, the quieter second line (the artist, the drive...) and the level (0 to 1) when it has one.
fn words_of(a: &Activity) -> (String, Option<String>, Option<f32>) {
    let pct = |v: f32| format!("{}%", (v.clamp(0.0, 1.0) * 100.0).round() as i32);
    match a {
        Activity::Volume { muted: true, .. } => (t!("Sessiz").to_string(), None, Some(0.0)),
        Activity::Volume { level, .. } => (pct(*level), None, Some(*level)),
        Activity::Brightness { level } => (pct(*level), None, Some(*level)),
        Activity::Headset { name, battery } => {
            (name.clone(), battery.map(|b| format!("{b}%")), None)
        }
        Activity::Power {
            plugged: true,
            percent,
            ..
        } => (
            t!("Şarj oluyor").to_string(),
            percent.map(|p| format!("{p}%")),
            None,
        ),
        Activity::Power {
            low: true, percent, ..
        } => (
            t!("Pil azaldı").to_string(),
            percent.map(|p| format!("{p}%")),
            None,
        ),
        Activity::Power { percent, .. } => (
            t!("Pilde").to_string(),
            percent.map(|p| format!("{p}%")),
            None,
        ),
        Activity::Language { code } => (code.clone(), None, None),
        Activity::SafeToRemove { letter, label } => (
            t!("Çıkarılabilir").to_string(),
            Some(format!("{label} ({letter}:)")),
            None,
        ),
        Activity::Music { title, artist, .. } => (
            title.clone(),
            (!artist.is_empty()).then(|| artist.clone()),
            None,
        ),
    }
}

/// The colours of the island, from the middle island's palette of the moment.
#[derive(Clone, Copy)]
struct Ink {
    text: Hsla,
    quiet: Hsla,
    accent: Hsla,
    /// The capsule: a deep, nearly black glass on a dark Dock, a faint shade on a light one.
    capsule: Hsla,
    track: Hsla,
}

impl Render for HyperView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((cap, moving, scale)) = super::capsule_now(cx).filter(|_| self.shown) else {
            return div().size_full().into_any_element();
        };
        if moving {
            window.request_animation_frame();
        }
        let Some(island) = super::super::host::island_glass(super::super::host::Kind::Middle, cx)
        else {
            return div().size_full().into_any_element();
        };
        let (pal, _) = super::super::host::frame_palette(&island, window);
        let look = Look::of(pal);
        self.follow(
            [
                cap[0] * scale,
                cap[1] * scale,
                cap[2] * scale,
                cap[3] * scale,
            ],
            look.dark,
            cx,
        );
        let plain = self.popup.as_ref().is_none_or(|g| g.fallback());
        let fill = glass_watch::dock_panel_fill(look.dark, plain);
        let ink = Ink {
            text: look.pal.text().hsla(),
            quiet: look.pal.text_secondary().hsla(),
            accent: look.accent,
            // (the capsule IS the glass now: a faint deepening of it, so the island reads as one object on any wallpaper)
            capsule: if look.dark {
                gpui_kit::black().opacity(0.28)
            } else {
                gpui_kit::white().opacity(0.35)
            },
            track: look.pal.text_secondary().hsla().opacity(0.25),
        };
        let (form, compact, minimal) = super::model(cx).map_or((Form::Hidden, None, None), |m| {
            (m.form(), m.compact().cloned(), m.minimal().cloned())
        });
        let Some(a) = compact else {
            return div().size_full().into_any_element();
        };
        let cover = self.cover_of(&a);
        let body = if form == Form::Expanded {
            expanded(&a, cover, ink, cx)
        } else {
            capsule(&a, cover, minimal.as_ref(), ink)
        };
        div()
            .id("hyperisland")
            .relative()
            .size_full()
            .child(
                div()
                    .absolute()
                    .left(px(cap[0]))
                    .top(px(cap[1]))
                    .w(px(cap[2]))
                    .h(px(cap[3]))
                    .rounded(px(cap[3] / 2.0))
                    .bg(fill)
                    .bg(ink.capsule),
            )
            .text_size(px(13.))
            .text_color(ink.text)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.defer(|cx| super::apply(Event::Collapse, cx));
                }
            }))
            .child(
                // (the content fades in as the capsule opens: nothing is squeezed while it is still a pill)
                div()
                    .absolute()
                    .left(px(cap[0]))
                    .top(px(cap[1]))
                    .w(px(cap[2]))
                    .h(px(cap[3]))
                    .overflow_hidden()
                    .opacity(if cap[3] < 20.0 { 0.0 } else { 1.0 })
                    .child(body)
                    .id("hyperisland-body")
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            if ev.click_count >= 2 {
                                // (the first click's opening is called off: a double click only brings the next activity round)
                                this.pending_expand = None;
                                cx.defer(|cx| super::apply(Event::Cycle, cx));
                                return;
                            }
                            let expanded =
                                super::model(cx).is_some_and(|m| m.form() == Form::Expanded);
                            if expanded {
                                cx.defer(|cx| super::apply(Event::Collapse, cx));
                                return;
                            }
                            let wait = unsafe {
                                windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime()
                            };
                            this.pending_expand =
                                Some(cx.spawn_in(window, async move |this, cx| {
                                    cx.background_executor()
                                        .timer(std::time::Duration::from_millis(u64::from(wait)))
                                        .await;
                                    let _ = this.update_in(cx, |this, window, cx| {
                                        this.pending_expand = None;
                                        // (the expanded form takes the keyboard, so that Escape puts it back)
                                        rf_win::window::bring_to_front_quietly(this.hwnd);
                                        window.focus(&this.focus, cx);
                                        cx.defer(|cx| super::apply(Event::Expand, cx));
                                    });
                                }));
                        }),
                    ),
            )
            .into_any_element()
    }
}

/// The level as a line: the part that is filled in the accent colour. `None` width: it takes the room it is given.
fn level_line(level: f32, width: Option<f32>, ink: Ink) -> Div {
    let fill = div().h_full().rounded_full().bg(ink.accent);
    let line = div().h(px(5.)).rounded_full().bg(ink.track);
    match width {
        Some(w) => line.w(px(w)).child(fill.w(px(w * level.clamp(0.0, 1.0)))),
        None => line
            .flex_1()
            .min_w(px(40.))
            .child(fill.w(relative(level.clamp(0.0, 1.0)))),
    }
}

/// The compact form: the activity's symbol on a small round plate, then either its level as a line across the capsule with the
/// number at its end (the volume, the brightness), or its words, centred; the activity before it as a small circle at the end.
fn capsule(
    a: &Activity,
    cover: Option<std::sync::Arc<RenderImage>>,
    minimal: Option<&Activity>,
    ink: Ink,
) -> AnyElement {
    let (main, second, level) = words_of(a);
    let plate = match cover {
        // (the track's cover, when it has one, in place of the symbol)
        Some(c) => gpui_kit::img(c)
            .size(px(24.))
            .flex_shrink_0()
            .rounded(px(6.))
            .into_any_element(),
        None => div()
            .size(px(24.))
            .flex_shrink_0()
            .rounded_full()
            .bg(ink.accent.opacity(0.20))
            .flex()
            .items_center()
            .justify_center()
            .child(Icon::new(icon_of(a)).size(px(13.)).text_color(ink.accent))
            .into_any_element(),
    };
    let mut row = h_flex()
        .size_full()
        .pl(px(6.))
        .pr(px(14.))
        .gap(px(10.))
        .items_center()
        .justify_center()
        .child(plate);
    // (the end box keeps 36px as a floor for a percent value and grows to a wider word such as the muted word of #3421
    // while the level bar gives up the room: a fixed 36px box wrapped that word onto two lines)
    row = match level {
        Some(l) => row.child(level_line(l, None, ink)).child(
            div()
                .min_w(px(36.))
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_right()
                .font_weight(FontWeight::SEMIBOLD)
                .child(main),
        ),
        None => row.child(
            h_flex()
                .flex_1()
                .min_w_0()
                .justify_center()
                .gap(px(6.))
                .items_baseline()
                .child(
                    div()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(main),
                )
                .children(second.map(|s| {
                    div()
                        .truncate()
                        .text_size(px(11.))
                        .text_color(ink.quiet)
                        .child(s)
                })),
        ),
    };
    row.children(minimal.map(|m| {
        div()
            .size(px(22.))
            .flex_shrink_0()
            .rounded_full()
            .bg(ink.track)
            .flex()
            .items_center()
            .justify_center()
            .child(Icon::new(icon_of(m)).size(px(11.)).text_color(ink.quiet))
    }))
    .into_any_element()
}

/// The expanded form: the activity larger and centred; the music gets its three buttons, a level its full-width line.
fn expanded(
    a: &Activity,
    cover: Option<std::sync::Arc<RenderImage>>,
    ink: Ink,
    cx: &mut Context<HyperView>,
) -> AnyElement {
    let (main, second, level) = words_of(a);
    let symbol = match cover {
        Some(c) => gpui_kit::img(c)
            .size(px(44.))
            .flex_shrink_0()
            .rounded(px(9.))
            .into_any_element(),
        None => div()
            .size(px(32.))
            .flex_shrink_0()
            .rounded_full()
            .bg(ink.accent.opacity(0.18))
            .flex()
            .items_center()
            .justify_center()
            .child(Icon::new(icon_of(a)).size(px(17.)).text_color(ink.accent))
            .into_any_element(),
    };
    let head = h_flex()
        .gap(px(10.))
        .items_center()
        .justify_center()
        .child(symbol)
        .child(
            v_flex()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .text_size(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(main),
                )
                .children(second.map(|s| {
                    div()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(ink.quiet)
                        .child(s)
                })),
        );
    let button = |id: &'static str, icon: L, t: rf_win::sysstatus::media::Transport, big: bool| {
        let d = if big { 36.0 } else { 30.0 };
        div()
            .id(id)
            .size(px(d))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            // (play / pause: a white disc with a black symbol, as the switches' white knob, readable on any accent and any cover;
            // the accent fill with a white symbol was faint on light accents)
            .when(big, |b| b.bg(gpui_kit::white()))
            .hover(move |s| {
                s.bg(if big {
                    gpui_kit::white().opacity(0.85)
                } else {
                    ink.track
                })
            })
            .child(
                Icon::new(icon)
                    .size(px(if big { 17. } else { 15. }))
                    .text_color(if big { gpui_kit::black() } else { ink.text }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    super::transport(t, cx);
                }),
            )
    };
    let mut col = v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap(px(12.))
        .px(px(18.))
        .child(head);
    if let Activity::Music { playing, .. } = a {
        use rf_win::sysstatus::media::Transport;
        col = col.child(
            h_flex()
                .gap(px(14.))
                .items_center()
                .child(button("hi-prev", L::SkipBack, Transport::Previous, false))
                .child(button(
                    "hi-toggle",
                    if *playing { L::Pause } else { L::Play },
                    Transport::PlayPause,
                    true,
                ))
                .child(button("hi-next", L::SkipForward, Transport::Next, false)),
        );
    }
    if let Some(l) = level {
        col = col.child(level_line(l, Some(280.0), ink));
    }
    col.into_any_element()
}
