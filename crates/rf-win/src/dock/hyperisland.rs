//! HyperIsland's rules: which activity the Dock's middle island shows above its icons, for how long, and in which form. Pure: the
//! time is an argument, so the rules are the same on any machine and in tests. Design: notes/design/2026-12-13-hyperisland.md.
//!
//! * AN ACTIVITY is something that happened (the volume changed, a headset connected...). One of each kind is kept: a new one of a
//!   kind already there replaces it and starts its time again, so a volume key held down is ONE alert that follows the level and ends
//!   a moment after the last change, never a stack of alerts.
//! * THE FORMS follow Apple's Dynamic Island: the newest activity in the compact place, the one before it as a small circle beside it
//!   (never more than two on screen; a double click brings the others round), and the expanded form on the user's click, which stays
//!   until it is put back (the times start again then, so nothing vanishes the moment it is let go).
//! * THE TIMES (design, "My calls"): volume and brightness 1.5 s after the last change, the other phase-1 alerts 3 s.

/// Something HyperIsland shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Activity {
    /// The output volume, 0.0 to 1.0.
    Volume { level: f32, muted: bool },
    /// The screen's brightness, 0.0 to 1.0.
    Brightness { level: f32 },
    /// A Bluetooth headset connected (its battery when it reports one).
    Headset { name: String, battery: Option<u8> },
    /// The charger was plugged or unplugged, or the battery is low.
    Power {
        plugged: bool,
        percent: Option<u8>,
        low: bool,
    },
    /// The keyboard language changed: its short code (TR, EN...).
    Language { code: String },
    /// A drive may be pulled out now.
    SafeToRemove { letter: char, label: String },
    /// The music changed: a new track, or it was paused or played again (any program with a Windows media session: Spotify, a
    /// browser, the Media Player).
    Music {
        title: String,
        artist: String,
        app: String,
        playing: bool,
    },
}

/// The kind of an activity: one of each kind is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Volume,
    Brightness,
    Headset,
    Power,
    Language,
    SafeToRemove,
    Music,
}

impl Activity {
    pub fn kind(&self) -> Kind {
        match self {
            Activity::Volume { .. } => Kind::Volume,
            Activity::Brightness { .. } => Kind::Brightness,
            Activity::Headset { .. } => Kind::Headset,
            Activity::Power { .. } => Kind::Power,
            Activity::Language { .. } => Kind::Language,
            Activity::SafeToRemove { .. } => Kind::SafeToRemove,
            Activity::Music { .. } => Kind::Music,
        }
    }
}

/// How long an activity of `kind` stays after it last changed, in ms.
pub fn duration_ms(kind: Kind) -> u64 {
    match kind {
        Kind::Volume | Kind::Brightness => 1500,
        Kind::Headset | Kind::Power | Kind::Language | Kind::SafeToRemove | Kind::Music => 3000,
    }
}

/// What is on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    Hidden,
    /// One activity.
    Compact,
    /// One activity and, beside it, the circle of the one before it.
    CompactAndMinimal,
    /// The compact one opened on the user's click.
    Expanded,
}

/// The activities and the form. Newest first.
#[derive(Debug, Clone, Default)]
pub struct Island {
    live: Vec<(Activity, u64)>,
    expanded: bool,
    /// The user closed it with a double click: the activities stay (and their times run), nothing shows until the next double click
    /// or the next news.
    closed: bool,
    /// How many double clicks have brought the next activity round since the last news: after the last one comes "closed".
    turns: usize,
}

impl Island {
    pub fn new() -> Island {
        Island::default()
    }

    /// `a` happened at `now_ms`: it takes the compact place (replacing one of its kind) and its time starts again.
    pub fn push(&mut self, a: Activity, now_ms: u64) {
        let kind = a.kind();
        self.live.retain(|(x, _)| x.kind() != kind);
        self.live.insert(0, (a, now_ms + duration_ms(kind)));
        self.closed = false;
        self.turns = 0;
    }

    /// Lets the times run to `now_ms`: what is over goes. True when something went. Nothing goes while expanded.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        if self.expanded {
            return false;
        }
        let before = self.live.len();
        self.live.retain(|(_, until)| *until > now_ms);
        if self.live.is_empty() {
            self.closed = false;
            self.turns = 0;
        }
        self.live.len() != before
    }

    /// Something is there, shown or closed by the user (a double click on the middle island then belongs to HyperIsland).
    pub fn has_live(&self) -> bool {
        !self.live.is_empty()
    }

    pub fn form(&self) -> Form {
        match (self.live.len(), self.expanded) {
            (0, _) => Form::Hidden,
            _ if self.closed => Form::Hidden,
            (_, true) => Form::Expanded,
            (1, false) => Form::Compact,
            _ => Form::CompactAndMinimal,
        }
    }

    pub fn compact(&self) -> Option<&Activity> {
        self.live.first().map(|(a, _)| a)
    }

    pub fn minimal(&self) -> Option<&Activity> {
        if self.expanded {
            None
        } else {
            self.live.get(1).map(|(a, _)| a)
        }
    }

    /// The double click goes round: each activity in turn takes the compact place (with its full time), and after the last one the
    /// island is closed; the next double click opens it again from the newest (user, 2026-12-13: "music open, a double click closes
    /// it, another opens it; with more open, it goes between them, closed included").
    pub fn cycle(&mut self, now_ms: u64) {
        if self.live.is_empty() {
            return;
        }
        self.expanded = false;
        if self.closed {
            self.closed = false;
            self.turns = 0;
        } else if self.turns + 1 >= self.live.len() {
            // (back to the order it had before the turns: the newest first, as it opens again)
            let back = self.turns % self.live.len();
            self.live.rotate_right(back);
            self.closed = true;
            self.turns = 0;
            return;
        } else {
            self.live.rotate_left(1);
            self.turns += 1;
        }
        let kind = self.live[0].0.kind();
        self.live[0].1 = self.live[0].1.max(now_ms + duration_ms(kind));
    }

    /// The user's click: the compact activity opens and nothing times out until [`Island::collapse`].
    pub fn expand(&mut self) {
        if !self.live.is_empty() {
            self.expanded = true;
        }
    }

    /// Put back (Escape, a click elsewhere): every activity gets its full time from `now_ms`.
    pub fn collapse(&mut self, now_ms: u64) {
        if !self.expanded {
            return;
        }
        self.expanded = false;
        for (a, until) in &mut self.live {
            *until = now_ms + duration_ms(a.kind());
        }
    }

    /// When the next activity is over (`None`: nothing will change by itself: empty, or expanded).
    pub fn next_deadline(&self) -> Option<u64> {
        if self.expanded {
            None
        } else {
            self.live.iter().map(|(_, until)| *until).min()
        }
    }

    /// Everything goes at once (the switch turned off, the Dock closing).
    pub fn clear(&mut self) {
        self.live.clear();
        self.expanded = false;
        self.closed = false;
        self.turns = 0;
    }
}

// ---------------------------------------------------------------- sizes

use super::layout::Rect;

/// The compact island's height, logical px (times the Dock's unit).
pub const COMPACT_H: f32 = 36.0;
/// The minimal circle's diameter.
pub const MINIMAL_D: f32 = 36.0;
/// The room between the middle island and HyperIsland, and between the compact island and its circle.
pub const GAP: f32 = 8.0;
/// The expanded form's width.
pub const EXPANDED_W: f32 = 360.0;
/// How far above the monitor's bottom edge the full-screen form stands (no Dock under it then).
pub const FULL_SCREEN_LIFT: f32 = 24.0;

/// The compact width of an activity of `kind` when nothing else is known: a level bar needs room, a language code little.
pub fn compact_width(kind: Kind) -> f32 {
    match kind {
        Kind::Volume | Kind::Brightness => 220.0,
        Kind::Language => 96.0,
        Kind::Headset | Kind::Power | Kind::SafeToRemove => 240.0,
        Kind::Music => 320.0,
    }
}

/// The narrowest and the widest compact island (logical px): never a sliver, never wider than a glance takes in.
pub const MIN_W: f32 = 96.0;
pub const MAX_W: f32 = 380.0;

/// The compact width of `a`, from what it says: the symbol's plate and the padding, the words at about 7.5 px a letter (the
/// island's 13 px semibold), the level bar for the volume and the brightness. The island grows to its content, as the iPhone's does.
pub fn content_width(a: &Activity) -> f32 {
    let letters = |s: &str| s.chars().count() as f32;
    // plate (24) + gaps and padding (8 + 10 + 16)
    let chrome = 58.0;
    let w = match a {
        Activity::Volume { .. } | Activity::Brightness { .. } => compact_width(a.kind()),
        Activity::Language { code } => chrome + letters(code) * 9.0,
        Activity::Headset { name, battery } => {
            chrome + letters(name) * 7.5 + battery.map_or(0.0, |_| 44.0)
        }
        Activity::Power {
            percent,
            low,
            plugged,
        } => chrome + if *plugged || *low { 92.0 } else { 46.0 } + percent.map_or(0.0, |_| 40.0),
        Activity::SafeToRemove { label, .. } => chrome + 90.0 + letters(label) * 6.5,
        Activity::Music { title, artist, .. } => {
            chrome + letters(title) * 7.5 + letters(artist) * 6.5 + 24.0
        }
    };
    w.clamp(MIN_W, MAX_W)
}

/// The expanded form's height for `kind`.
pub fn expanded_height(kind: Kind) -> f32 {
    match kind {
        Kind::Volume | Kind::Brightness => 96.0,
        Kind::Headset | Kind::Power | Kind::Language | Kind::SafeToRemove => 120.0,
        Kind::Music => 128.0,
    }
}

/// Where HyperIsland stands in `form`, device px. In the Dock `anchor` is the middle island's glass rectangle and the island stands
/// centred above it with [`GAP`] between them, so the icons are never under it; in full screen `anchor` is the monitor and the island
/// stands centred [`FULL_SCREEN_LIFT`] above its bottom edge. `Hidden` is the compact rectangle squeezed to no height on the same
/// bottom edge: the spring grows the island out of the middle island's top from there.
pub fn rect_for(
    form: Form,
    kind: Option<Kind>,
    anchor: Rect,
    unit: f32,
    full_screen: bool,
) -> Rect {
    let kind = kind.unwrap_or(Kind::Volume);
    rect_sized(form, kind, compact_width(kind), anchor, unit, full_screen)
}

/// [`rect_for`] with the compact width given (from [`content_width`]).
pub fn rect_sized(
    form: Form,
    kind: Kind,
    compact_w: f32,
    anchor: Rect,
    unit: f32,
    full_screen: bool,
) -> Rect {
    let px = |v: f32| (v * unit).round() as i32;
    let bottom = if full_screen {
        anchor.bottom - px(FULL_SCREEN_LIFT)
    } else {
        anchor.top - px(GAP)
    };
    let (w, h) = match form {
        Form::Hidden => (px(compact_w), 0),
        Form::Compact => (px(compact_w), px(COMPACT_H)),
        Form::CompactAndMinimal => (px(compact_w) + px(GAP) + px(MINIMAL_D), px(COMPACT_H)),
        Form::Expanded => (px(EXPANDED_W), px(expanded_height(kind))),
    };
    let centre = (anchor.left + anchor.right) / 2;
    let left = centre - w / 2;
    Rect::new(left, bottom - h, left + w, bottom)
}

/// The monitor HyperIsland shows on: the one that holds the centre of the window in front (the user is looking there), else the
/// primary one. `monitors` are the monitors that have a Dock. Pure.
pub fn target_monitor(front: Option<Rect>, monitors: &[Rect], primary: Rect) -> Rect {
    let Some(f) = front else { return primary };
    let (x, y) = ((f.left + f.right) / 2, (f.top + f.bottom) / 2);
    monitors
        .iter()
        .copied()
        .find(|m| x >= m.left && x < m.right && y >= m.top && y < m.bottom)
        .unwrap_or(primary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_volume_alert_lasts_a_second_and_a_half_after_the_last_change() {
        let mut i = Island::new();
        i.push(
            Activity::Volume {
                level: 0.5,
                muted: false,
            },
            0,
        );
        i.push(
            Activity::Volume {
                level: 0.6,
                muted: false,
            },
            1000,
        );
        assert!(!i.tick(2400));
        assert_eq!(i.form(), Form::Compact);
        assert!(i.tick(2500));
        assert_eq!(i.form(), Form::Hidden);
    }

    #[test]
    fn the_newer_kind_takes_the_compact_place_and_the_older_becomes_minimal() {
        let mut i = Island::new();
        i.push(
            Activity::Power {
                plugged: true,
                percent: Some(40),
                low: false,
            },
            0,
        );
        i.push(
            Activity::Volume {
                level: 0.3,
                muted: false,
            },
            100,
        );
        assert_eq!(i.form(), Form::CompactAndMinimal);
        assert_eq!(i.compact().map(Activity::kind), Some(Kind::Volume));
        assert_eq!(i.minimal().map(Activity::kind), Some(Kind::Power));
        i.tick(1600);
        assert_eq!(i.compact().map(Activity::kind), Some(Kind::Power));
        assert_eq!(i.form(), Form::Compact);
    }

    #[test]
    fn never_more_than_two_on_screen_and_cycle_brings_the_others() {
        let mut i = Island::new();
        i.push(Activity::Language { code: "TR".into() }, 0);
        i.push(
            Activity::Power {
                plugged: false,
                percent: Some(80),
                low: false,
            },
            10,
        );
        i.push(
            Activity::Volume {
                level: 0.2,
                muted: false,
            },
            20,
        );
        assert_eq!(i.form(), Form::CompactAndMinimal);
        i.cycle(30);
        assert_eq!(i.compact().map(Activity::kind), Some(Kind::Power));
    }

    #[test]
    fn an_expanded_island_does_not_time_out_until_collapsed() {
        let mut i = Island::new();
        i.push(Activity::Brightness { level: 0.7 }, 0);
        i.expand();
        assert!(!i.tick(10_000));
        assert_eq!(i.form(), Form::Expanded);
        i.collapse(10_000);
        i.tick(10_000 + 1500);
        assert_eq!(i.form(), Form::Hidden);
    }

    #[test]
    fn a_double_click_goes_round_the_activities_and_closed() {
        let mut i = Island::new();
        i.push(Activity::Language { code: "TR".into() }, 0);
        i.push(
            Activity::Volume {
                level: 0.2,
                muted: false,
            },
            10,
        );
        assert_eq!(i.compact().map(Activity::kind), Some(Kind::Volume));
        i.cycle(20);
        assert_eq!(i.compact().map(Activity::kind), Some(Kind::Language));
        i.cycle(30);
        assert_eq!(i.form(), Form::Hidden, "after the last one: closed");
        assert!(
            i.has_live(),
            "closed by the user, the activities are still there"
        );
        i.cycle(40);
        assert_eq!(
            i.compact().map(Activity::kind),
            Some(Kind::Volume),
            "and round again"
        );
    }

    #[test]
    fn one_activity_closes_and_opens_on_a_double_click_and_news_opens_it() {
        let mut i = Island::new();
        i.push(
            Activity::Headset {
                name: "Buds".into(),
                battery: None,
            },
            0,
        );
        i.cycle(10);
        assert_eq!(i.form(), Form::Hidden);
        i.cycle(20);
        assert_eq!(i.form(), Form::Compact);
        i.cycle(30);
        i.push(
            Activity::Volume {
                level: 0.5,
                muted: false,
            },
            40,
        );
        assert_eq!(
            i.form(),
            Form::CompactAndMinimal,
            "new news opens a closed island"
        );
    }

    #[test]
    fn the_island_follows_the_monitor_of_the_window_in_front() {
        let (a, b) = (
            Rect::new(0, 0, 2560, 1440),
            Rect::new(2560, -400, 4480, 680),
        );
        assert_eq!(
            target_monitor(Some(Rect::new(2700, -300, 3800, 500)), &[a, b], a),
            b
        );
        assert_eq!(
            target_monitor(Some(Rect::new(100, 100, 900, 700)), &[a, b], a),
            a
        );
        assert_eq!(target_monitor(None, &[a, b], a), a);
        assert_eq!(
            target_monitor(Some(Rect::new(9000, 0, 9100, 100)), &[a, b], a),
            a,
            "off every monitor: the primary"
        );
    }

    #[test]
    fn a_new_track_shows_for_three_seconds() {
        let mut i = Island::new();
        i.push(
            Activity::Music {
                title: "Song".into(),
                artist: "Band".into(),
                app: "Spotify".into(),
                playing: true,
            },
            0,
        );
        assert_eq!(i.compact().map(Activity::kind), Some(Kind::Music));
        assert!(!i.tick(2999));
        assert!(i.tick(3000));
        assert_eq!(compact_width(Kind::Music), 320.0);
    }

    #[test]
    fn the_island_is_as_wide_as_what_it_says() {
        let short = content_width(&Activity::Language { code: "TR".into() });
        let long = content_width(&Activity::Music {
            title: "A rather long song title".into(),
            artist: "Some Band".into(),
            app: "Spotify".into(),
            playing: true,
        });
        assert_eq!(short, MIN_W, "a language code: the narrowest island");
        assert!(long > 300.0 && long <= MAX_W, "{long}");
        let huge = content_width(&Activity::Music {
            title: "x".repeat(200),
            artist: String::new(),
            app: String::new(),
            playing: true,
        });
        assert_eq!(huge, MAX_W, "never wider than the widest");
        assert_eq!(
            content_width(&Activity::Volume {
                level: 0.5,
                muted: false
            }),
            220.0
        );
    }

    #[test]
    fn nothing_left_means_no_deadline() {
        assert_eq!(Island::new().next_deadline(), None);
    }

    #[test]
    fn the_compact_island_stands_centred_above_the_middle_island_and_never_overlaps_it() {
        let mid = Rect::new(800, 1350, 1760, 1430);
        let r = rect_for(Form::Compact, Some(Kind::Volume), mid, 1.0, false);
        assert_eq!(r.bottom, mid.top - 8);
        assert_eq!((r.left + r.right) / 2, (mid.left + mid.right) / 2);
        assert_eq!(r.width(), 220);
        assert_eq!(r.height(), 36);
    }

    #[test]
    fn in_full_screen_it_stands_at_the_bottom_centre_of_the_monitor() {
        let mon = Rect::new(0, 0, 2560, 1440);
        let r = rect_for(Form::Compact, Some(Kind::Brightness), mon, 1.25, true);
        assert_eq!(r.bottom, 1440 - 30);
        assert_eq!((r.left + r.right) / 2, 1280);
    }

    #[test]
    fn hidden_is_a_zero_height_strip_where_the_compact_island_stands() {
        let mid = Rect::new(800, 1350, 1760, 1430);
        let h = rect_for(Form::Hidden, Some(Kind::Volume), mid, 1.0, false);
        assert_eq!(h.height(), 0);
        assert_eq!(h.bottom, mid.top - 8);
    }

    #[test]
    fn the_minimal_circle_widens_the_island_to_the_right() {
        let mid = Rect::new(800, 1350, 1760, 1430);
        let a = rect_for(Form::Compact, Some(Kind::Volume), mid, 1.0, false);
        let b = rect_for(Form::CompactAndMinimal, Some(Kind::Volume), mid, 1.0, false);
        assert_eq!(b.width(), a.width() + 8 + 36);
    }
}
