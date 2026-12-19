//! Pointer motion blur: fading copies of the pointer's own picture along its recent path while the mouse moves fast, on every screen
//! and over every program (the design: notes/design/2026-12-13-imlec-bulanikligi.md). It runs in a helper process of its own,
//! `rustyfiles.exe --cursor-blur`, which rf-app's `cursor_blur` starts, feeds and watches: a crash or a hang here takes only the effect
//! away, never the Dock or a file window.
//!
//! WHAT IT NEVER DOES. It never touches the real pointer (no SetSystemCursor, no hiding it, no scheme change: the user asked that the
//! mouse itself stays as it is) and never sits in the input's way (no WH_MOUSE_LL hook: a hook that stalls freezes the mouse of the
//! whole PC). It only reads where the pointer is and which picture it has, and draws copies in a window of its own that clicks fall
//! through.
//!
//! IDLE IS FREE. Raw Input (RIDEV_INPUTSINK) wakes a message-only window when the mouse moves; with the mouse still the thread sleeps in
//! GetMessage, no timer. A move starts a frame loop paced by DwmFlush (the screen's own refresh), which ends once the trail has faded
//! and no mouse input has come for a tenth of a second.
//!
//! CHEAP DRAWING. Not a layer over the screen: one small layered window the size of the trail's box, moved, sized and filled by one
//! UpdateLayeredWindow a frame. The copies are blended here in plain Rust into a reused buffer, their number and the box capped, so a
//! wild fling costs no more than a set ceiling. No Direct2D / Direct3D (loading D3D alone holds tens of MB).
//!
//! The pure parts (settings line, speed threshold, trail, layout, blending) are at the top and tested; the Win32 parts below them.

/// The helper's argument: `rustyfiles.exe --cursor-blur`.
pub const ARG: &str = "--cursor-blur";

/// At most this many copies a frame, however long the trail (the cost ceiling of one frame).
pub const MAX_COPIES: usize = 100;
/// The trail's box is at most this wide and high: the copies farthest from the pointer are left out until the rest fit.
pub const MAX_BOX: i32 = 1024;
/// The trail follows at most this many milliseconds of the pointer's path, and at least [`MIN_LENGTH`].
pub const MAX_LENGTH: u8 = 150;
pub const MIN_LENGTH: u8 = 10;
/// At most this many points of the path are kept, whatever the screen's refresh (a 1000 Hz screen over 250 ms is 250).
const MAX_POINTS: usize = 512;

/// What the user set in Settings, sent on stdin as one line (`opacity=50 length=10 minspeed=29`, see [`Params::line`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    /// How strong the copy nearest the pointer is, percent (0-100).
    pub opacity: u8,
    /// How much of the pointer's path the trail follows, in milliseconds (10-150). Time, not frames: counted in frames, the trail
    /// was a fifth as long on the user's 300 Hz screen as on a 60 Hz one.
    pub length: u8,
    /// From what speed on there is a trail, in centimetres a second (0-200), as the Windhawk mod the look comes from counts it.
    /// Nominal centimetres: Windows' 96 px to the inch at 100 % scale, times the monitor's scale (see [`threshold_px_per_s`]).
    pub min_speed: u8,
    /// Whether the real pointer is swapped for an invisible one while the mouse is very fast, so that only the blur shows (the Windhawk
    /// mod's way, which the user asked for on 2026-12-13 after seeing the blur behind a pointer that stays: "other pointers behind it").
    pub hide: bool,
    /// From what speed on the pointer is hidden, centimetres a second, as `min_speed` (10-120).
    pub hide_speed: u8,
    /// The motion blur itself (its switch in Settings); the helper also runs for `shake` alone.
    pub blur: bool,
    /// Shake to find: the pointer grows while the mouse is shaken, as on a Mac (see [`Shake`]; the user, 2026-12-13: "it gets lost").
    pub shake: bool,
}

impl Default for Params {
    /// The Windhawk mod's defaults, the look the user picked: 50 %, 25 ms, about 29 cm/s, and the real pointer hidden above 30 cm/s.
    /// A short trail of dense copies reads as blur, a long one of fading copies as other pointers following. (35 % was tried, at the
    /// user's word; with the pointer hidden they wanted it "as visible as the mod's", 2026-12-13.)
    fn default() -> Self {
        Params {
            opacity: 50,
            length: 25,
            min_speed: 29,
            hide: true,
            hide_speed: 30,
            blur: true,
            shake: false,
        }
    }
}

impl Params {
    /// The line the parent writes on the helper's stdin (without the newline).
    pub fn line(&self) -> String {
        format!(
            "opacity={} length={} minspeed={} hide={} hidespeed={} blur={} shake={}",
            self.opacity,
            self.length,
            self.min_speed,
            u8::from(self.hide),
            self.hide_speed,
            u8::from(self.blur),
            u8::from(self.shake)
        )
    }

    /// The settings of one stdin line, on top of `base`: words that are not `key=number` of a known key are ignored and numbers out
    /// of range are clamped, so a newer parent's extra words do not stop an older helper.
    pub fn parse(line: &str, base: Params) -> Params {
        let mut p = base;
        for word in line.split_whitespace() {
            let Some((key, value)) = word.split_once('=') else {
                continue;
            };
            let Ok(n) = value.trim().parse::<u32>() else {
                continue;
            };
            let n = n.min(255) as u8;
            match key {
                "opacity" => p.opacity = n.min(100),
                "length" => p.length = n.clamp(MIN_LENGTH, MAX_LENGTH),
                "minspeed" => p.min_speed = n.min(200),
                "hide" => p.hide = n != 0,
                "hidespeed" => p.hide_speed = n.clamp(10, 120),
                "blur" => p.blur = n != 0,
                "shake" => p.shake = n != 0,
                _ => {}
            }
        }
        p
    }

    fn pack(self) -> u64 {
        u64::from(self.opacity)
            | (u64::from(self.length) << 8)
            | (u64::from(self.min_speed) << 16)
            | (u64::from(self.hide) << 24)
            | (u64::from(self.hide_speed) << 32)
            | (u64::from(self.blur) << 40)
            | (u64::from(self.shake) << 41)
    }

    fn unpack(v: u64) -> Params {
        Params {
            opacity: v as u8,
            length: (v >> 8) as u8,
            min_speed: (v >> 16) as u8,
            hide: (v >> 24) & 1 != 0,
            hide_speed: (v >> 32) as u8,
            blur: (v >> 40) & 1 != 0,
            shake: (v >> 41) & 1 != 0,
        }
    }
}

/// The start speed in physical pixels a second on a monitor of `dpi` (96 = 100 %). The process is per-monitor DPI aware, so the
/// pointer's positions are physical pixels: the same hand speed covers more of them on a scaled monitor.
pub fn threshold_px_per_s(cm_per_s: f32, dpi: u32) -> f32 {
    cm_per_s / 2.54 * dpi.max(1) as f32
}

/// The pointer's recent positions and how visible the trail is now.
pub struct Trail {
    /// Newest first; those of the last `length` milliseconds. Its capacity is reserved once, so a frame allocates nothing.
    pts: Vec<(f32, f32)>,
    /// How long ago each of `pts` was seen, seconds.
    ages: Vec<f32>,
    /// 1 while the pointer is fast enough; falls to 0 over `length` milliseconds once it is not, so the trail fades instead of
    /// vanishing.
    fade: f32,
    /// Seconds since the pointer was last seen somewhere new (the newest point's own age).
    since: f32,
    /// The speed of the last move, pixels a second.
    speed: f32,
}

/// A frame that sees the pointer where it was, within this long of its last move, is a frame between two of the mouse's reports, not
/// a stop: a 125 Hz mouse or a touchpad reports every 8 ms, and a 144 Hz or faster screen draws more often than that, so most of its
/// frames see no move even while the mouse flies. Such a frame neither counts as speed 0 nor fades the trail.
const REPORT_GAP: f32 = 0.03;

impl Default for Trail {
    fn default() -> Self {
        Trail {
            pts: Vec::with_capacity(MAX_POINTS + 1),
            ages: Vec::with_capacity(MAX_POINTS + 1),
            fade: 0.0,
            since: 0.0,
            speed: 0.0,
        }
    }
}

impl Trail {
    /// Forgets the path (a new run of frames: the last position is from long ago and says nothing of the speed).
    pub fn reset(&mut self) {
        self.pts.clear();
        self.ages.clear();
        self.fade = 0.0;
        self.since = 0.0;
        self.speed = 0.0;
    }

    /// One frame: the pointer is at `pos`, `dt` seconds after the frame before. Whether there is anything to draw.
    pub fn step(&mut self, pos: (i32, i32), dt: f32, threshold: f32, length: u8) -> bool {
        let p = (pos.0 as f32, pos.1 as f32);
        self.since += dt.max(0.0);
        // The speed of a move is taken over the time since the pointer last moved, not over the last frame: with frames between the
        // mouse's reports, one frame's time would make a report's step look several times as fast as it was.
        let fast = match self.pts.first() {
            Some(&(x, y)) if (x, y) != p => {
                let speed = (p.0 - x).hypot(p.1 - y) / self.since.max(0.001);
                self.since = 0.0;
                self.speed = speed;
                Some(speed > 0.0 && speed >= threshold)
            }
            // where it was, soon after a move: a frame between two reports, which says nothing of the speed
            Some(_) if self.since < REPORT_GAP => None,
            Some(_) => Some(false),
            None => {
                self.since = 0.0;
                Some(false)
            }
        };
        let window = f32::from(length.clamp(MIN_LENGTH, MAX_LENGTH)) / 1000.0;
        for a in &mut self.ages {
            *a += dt.max(0.0);
        }
        self.pts.insert(0, p);
        self.ages.insert(0, 0.0);
        let keep = self
            .ages
            .iter()
            .take_while(|&&a| a <= window + 1e-4)
            .count()
            .min(MAX_POINTS);
        self.pts.truncate(keep);
        self.ages.truncate(keep);
        match fast {
            Some(true) => self.fade = 1.0,
            Some(false) => {
                self.fade = self.fade - dt.max(0.0) / window;
                // (the steps do not add up to exactly 1: a leftover crumb would keep a frame loop going)
                if self.fade < 1e-3 {
                    self.fade = 0.0;
                }
            }
            None => {}
        }
        self.visible()
    }

    /// The trail would show: it has not faded and the path has a length.
    pub fn visible(&self) -> bool {
        self.fade > 0.0 && self.arc() >= 1.0
    }

    /// The pointer did not move in the last frame. Not after the first frame of a run: one position says nothing yet.
    pub fn still(&self) -> bool {
        matches!((self.pts.first(), self.pts.get(1)), (Some(a), Some(b)) if a == b)
    }

    pub fn fade(&self) -> f32 {
        self.fade
    }

    /// The speed over the whole trail (its path over the time it spans, pixels a second); 0 while it spans under 4 ms. Steadier than
    /// one move's speed: mouse reports come unevenly, and a single one can read a third off either way.
    pub fn window_speed(&self) -> f32 {
        match self.ages.last() {
            Some(&span) if span >= 0.004 => self.arc() / span,
            _ => 0.0,
        }
    }

    /// Whether the real pointer should be hidden now (see [`Params::hide`]), `hidden` being whether it is: above `threshold` (px/s) it
    /// goes; it comes back below half of that, or once the pointer has not moved for a little over a mouse report's gap, so that it is
    /// there again the moment the hand stops or slows. The speed is the trail's ([`Trail::window_speed`]): on one move's speed a slow,
    /// steady sweep near the line flickered the pointer in and out (the user, 2026-12-13).
    pub fn hide_wanted(&self, hidden: bool, threshold: f32) -> bool {
        if self.since > REPORT_GAP {
            return false;
        }
        let v = self.window_speed();
        v > threshold || (hidden && v > threshold * 0.5)
    }

    /// The path's length in pixels.
    pub fn arc(&self) -> f32 {
        self.pts
            .windows(2)
            .map(|w| (w[0].0 - w[1].0).hypot(w[0].1 - w[1].1))
            .sum()
    }

    /// The copies along the path, oldest (faintest) first, into `out`: about `max` of them spread over the path (at least a pixel
    /// apart), each with its final opacity in `a`. A copy's strength comes from its age, not its place in the row: `peak` (0-1) times
    /// [`strength_at`] (age 0 at the pointer, 1 at `window` seconds back), or `head` (0-1) at the pointer falling to nothing over the
    /// first [`HEAD_SPAN`] of the trail, whichever is more. About `cover` / step copies overlap
    /// at a point (`cover`: the pixels of travel one copy of the shape covers), so each gets 1 - (1 - target)^(step / cover): stacked
    /// "over" each other they add up to the target, however dense they are.
    pub fn copies(
        &self,
        window: f32,
        cover: f32,
        peak: f32,
        head: f32,
        max: usize,
        out: &mut Vec<Ghost>,
    ) {
        out.clear();
        let arc = self.arc();
        if arc < 1.0 || max == 0 || (peak <= 0.0 && head <= 0.0) || window <= 0.0 {
            return;
        }
        let step = (arc / max as f32).max(1.0);
        let overlap = cover / step;
        for i in 1..self.pts.len() {
            let ((ax, ay), (bx, by)) = (self.pts[i - 1], self.pts[i]);
            let (aa, ab) = (self.ages[i - 1], self.ages[i]);
            let d = (bx - ax).hypot(by - ay);
            if d < 0.5 {
                continue;
            }
            let k = ((d / step) as usize).max(1);
            for c in 0..k {
                if out.len() >= 2 * max {
                    break;
                }
                let t = c as f32 / k as f32;
                let age = (aa + (ab - aa) * t) / window;
                if age >= 1.0 {
                    continue;
                }
                let target = (peak * strength_at(age))
                    .max(head * (1.0 - age / HEAD_SPAN))
                    .min(1.0);
                let a = if overlap > 1.0 {
                    1.0 - (1.0 - target).powf(1.0 / overlap)
                } else {
                    target
                };
                if a * 255.0 < 0.5 {
                    continue;
                }
                out.push(Ghost {
                    x: ax + (bx - ax) * t,
                    y: ay + (by - ay) * t,
                    a,
                });
            }
        }
        // made newest first; blended oldest first, the newest on top
        out.reverse();
    }
}

/// How strong the trail's head is while the real pointer is hidden (see `Trail::copies`): the pointer is the brightest end of the blur.
/// 95 %: 85 % was liked, and the user asked for the head nearer solid (2026-12-13).
pub const HEAD_STRENGTH: f32 = 0.95;
/// Over how much of the trail (0-1 of its age) that strong head fades into the plain blur.
pub const HEAD_SPAN: f32 = 0.35;

/// How much of the opacity a copy `age` (0 at the pointer, 1 at the tail) back gets: 1 - age², nearly all of it behind the pointer and
/// falling off toward the tail, as the Windhawk mod does (the user, 2026-12-13: "do it the way that add-on does"). A softer head and a
/// plain gradient were tried before; with the real pointer hidden while fast, the head of the trail IS the pointer and must be solid.
pub fn strength_at(age: f32) -> f32 {
    let a = age.clamp(0.0, 1.0);
    1.0 - a * a
}

/// One copy of the pointer: where its hotspot goes (screen pixels) and its share of the opacity (0-1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ghost {
    pub x: f32,
    pub y: f32,
    pub a: f32,
}

/// One copy placed in the box: its top-left corner in the box and its alpha (0-255).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    pub x: i32,
    pub y: i32,
    pub alpha: u8,
}

/// The trail's box on the screen (virtual-screen pixels, may be negative left of or above the main monitor).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoxRect {
    pub left: i32,
    pub top: i32,
    pub w: i32,
    pub h: i32,
}

/// Shake to find, as on a Mac: the mouse shaken back and forth, quickly, a few times. A turn of the pointer counts when the leg before it
/// was at least 80 px (at 100 %) and took at most `LEG_TIME`; six turns on one axis within `WINDOW` is a shake: a second of shaking, not
/// a quick wiggle (three turns of 40 px, then four of 60 px, set it off too early, the user said twice on 2026-12-13). A fast fling goes one
/// way and has no turns; moving to and fro while working has slower or shorter legs.
pub struct Shake {
    last: Option<(f32, f32)>,
    /// Seconds since the detector started (only differences of it are used).
    clock: f32,
    /// Per axis: the way the pointer goes now (-1, 0, 1), how far it has gone that way, and since when.
    dir: [i8; 2],
    leg: [f32; 2],
    leg_start: [f32; 2],
    /// Per axis: when the counted turns were, within `WINDOW`.
    turns: [Vec<f32>; 2],
}

impl Default for Shake {
    fn default() -> Self {
        Shake {
            last: None,
            clock: 0.0,
            dir: [0; 2],
            leg: [0.0; 2],
            leg_start: [0.0; 2],
            turns: [Vec::with_capacity(16), Vec::with_capacity(16)],
        }
    }
}

impl Shake {
    const WINDOW: f32 = 1.2;
    const LEG_TIME: f32 = 0.3;
    const TURNS: usize = 6;

    pub fn reset(&mut self) {
        self.last = None;
        self.dir = [0; 2];
        self.leg = [0.0; 2];
        self.turns.iter_mut().for_each(Vec::clear);
    }

    /// One frame: the pointer is at `pos`, `dt` seconds after the last, on a monitor of `dpi`. Whether it is being shaken.
    pub fn step(&mut self, pos: (i32, i32), dt: f32, dpi: u32) -> bool {
        self.clock += dt.max(0.0);
        let p = (pos.0 as f32, pos.1 as f32);
        let min_leg = 80.0 * dpi.max(1) as f32 / 96.0;
        if let Some(l) = self.last {
            let d = [p.0 - l.0, p.1 - l.1];
            for a in 0..2 {
                if d[a].abs() < 0.5 {
                    continue;
                }
                let way: i8 = if d[a] > 0.0 { 1 } else { -1 };
                if self.dir[a] == way {
                    self.leg[a] += d[a].abs();
                } else {
                    if self.dir[a] != 0
                        && self.leg[a] >= min_leg
                        && self.clock - self.leg_start[a] <= Self::LEG_TIME
                    {
                        self.turns[a].push(self.clock);
                    }
                    self.dir[a] = way;
                    self.leg[a] = d[a].abs();
                    self.leg_start[a] = self.clock;
                }
            }
        }
        self.last = Some(p);
        let since = self.clock - Self::WINDOW;
        for t in &mut self.turns {
            t.retain(|&at| at >= since);
        }
        self.turns.iter().any(|t| t.len() >= Self::TURNS)
    }
}

/// How many times its size the pointer grows to while shaken.
pub const SHAKE_SCALE: f32 = 3.5;

/// The pointer's size while it is shaken, on a spring (the user asked for one, 2026-12-13): it springs up past [`SHAKE_SCALE`] and settles
/// there while the shaking goes on and for `HOLD` after, then springs back, dipping a little under its size before it settles.
pub struct Grow {
    scale: f32,
    /// How fast the scale changes now, a second.
    speed: f32,
    /// Where the spring pulls: `SHAKE_SCALE` or 1.
    target: f32,
    calm: f32,
}

impl Default for Grow {
    fn default() -> Self {
        Grow {
            scale: 1.0,
            speed: 0.0,
            target: 1.0,
            calm: 0.0,
        }
    }
}

impl Grow {
    const HOLD: f32 = 0.35;
    /// The spring: stiffness, and damping at 0.6 of critical (2 * 0.6 * sqrt(STIFF)), so it goes about a tenth past the target once and
    /// settles in a quarter of a second; less damping wobbled, more lost the spring.
    const STIFF: f32 = 260.0;
    const DAMP: f32 = 19.3;

    pub fn step(&mut self, dt: f32, shaking: bool) -> f32 {
        let dt = dt.clamp(0.0, 0.1);
        if shaking {
            self.calm = 0.0;
            self.target = SHAKE_SCALE;
        } else {
            self.calm += dt;
            if self.calm > Self::HOLD {
                self.target = 1.0;
            }
        }
        // in steps of at most 4 ms, so a slow frame does not make the spring jump
        let n = (dt / 0.004).ceil().max(1.0) as usize;
        let h = dt / n as f32;
        for _ in 0..n {
            let pull = Self::STIFF * (self.target - self.scale) - Self::DAMP * self.speed;
            self.speed += pull * h;
            self.scale += self.speed * h;
        }
        if self.target == 1.0 && (self.scale - 1.0).abs() < 0.003 && self.speed.abs() < 0.05 {
            self.scale = 1.0;
            self.speed = 0.0;
        }
        self.scale
    }

    /// Not at rest at its own size: grown, growing, or springing back.
    pub fn active(&self) -> bool {
        self.target > 1.0 || self.scale != 1.0 || self.speed != 0.0
    }
}

/// `src` scaled by `f` into `out` (bilinear; premultiplied pixels stay premultiplied), the hotspot with it. `out`'s buffer is reused.
pub fn resample(src: &CursorImage, f: f32, out: &mut CursorImage) {
    let f = f.max(0.01);
    let (w, h) = (
        ((src.w as f32 * f).round() as usize).max(1),
        ((src.h as f32 * f).round() as usize).max(1),
    );
    out.w = w;
    out.h = h;
    out.hot_x = (src.hot_x as f32 * f).round() as i32;
    out.hot_y = (src.hot_y as f32 * f).round() as i32;
    out.px.clear();
    out.px.resize(w * h, 0);
    if src.w == 0 || src.h == 0 {
        return;
    }
    let at = |i: f32, n: usize| {
        let v = ((i + 0.5) / f - 0.5).clamp(0.0, (n - 1) as f32);
        let i0 = v.floor() as usize;
        (i0, (i0 + 1).min(n - 1), v - i0 as f32)
    };
    let mix = |a: u32, b: u32, t: f32| -> [f32; 4] {
        let c = |px: u32, s: u32| ((px >> s) & 0xFF) as f32;
        [24, 16, 8, 0].map(|s| c(a, s) * (1.0 - t) + c(b, s) * t)
    };
    for y in 0..h {
        let (y0, y1, ty) = at(y as f32, src.h);
        for x in 0..w {
            let (x0, x1, tx) = at(x as f32, src.w);
            let top = mix(src.px[y0 * src.w + x0], src.px[y0 * src.w + x1], tx);
            let bottom = mix(src.px[y1 * src.w + x0], src.px[y1 * src.w + x1], tx);
            let v: [u32; 4] = std::array::from_fn(|i| {
                (top[i] * (1.0 - ty) + bottom[i] * ty)
                    .round()
                    .clamp(0.0, 255.0) as u32
            });
            out.px[y * w + x] = (v[0] << 24) | (v[1] << 16) | (v[2] << 8) | v[3];
        }
    }
}

/// The pointer's picture, premultiplied BGRA (`0xAARRGGBB`), with its hotspot.
#[derive(Clone, Debug, Default)]
pub struct CursorImage {
    pub w: usize,
    pub h: usize,
    pub hot_x: i32,
    pub hot_y: i32,
    pub px: Vec<u32>,
}

impl CursorImage {
    /// The box of the pixels that are not fully transparent: left, top, right, bottom (exclusive).
    fn visible(&self) -> Option<(usize, usize, usize, usize)> {
        let (mut l, mut t, mut r, mut b) = (usize::MAX, usize::MAX, 0, 0);
        for (i, &px) in self.px.iter().enumerate() {
            if px >> 24 != 0 {
                let (x, y) = (i % self.w.max(1), i / self.w.max(1));
                (l, t, r, b) = (l.min(x), t.min(y), r.max(x + 1), b.max(y + 1));
            }
        }
        (l != usize::MAX).then_some((l, t, r, b))
    }

    /// The picture cut to its visible shape, the hotspot moved with it. Done once a shape: every copy of every frame then walks a
    /// 12 x 19 arrow, not the 32 x 32 (or at 200 %, 64 x 64) bitmap it sits in, most of which is empty.
    pub fn cropped(self) -> CursorImage {
        let Some((l, t, r, b)) = self.visible() else {
            return self;
        };
        let (w, h) = (r - l, b - t);
        let mut px = Vec::with_capacity(w * h);
        for y in t..b {
            px.extend_from_slice(&self.px[y * self.w + l..y * self.w + r]);
        }
        CursorImage {
            w,
            h,
            hot_x: self.hot_x - l as i32,
            hot_y: self.hot_y - t as i32,
            px,
        }
    }
}

/// Lays the copies out in their box: the copies nearest the pointer first, the farther ones as long as the box stays within `cap` on
/// both sides (a fling across two screens draws its newest part, not a box of millions of pixels). `strength` (0-1) is the opacity
/// times the fade. The placed copies go to `out`, oldest first (they are blended in that order, the newest on top); `None` with
/// nothing to draw.
pub fn layout(
    copies: &[Ghost],
    img: &CursorImage,
    cap: i32,
    strength: f32,
    out: &mut Vec<Placed>,
) -> Option<BoxRect> {
    out.clear();
    if img.w == 0 || img.h == 0 || strength <= 0.0 {
        return None;
    }
    let (w, h) = (img.w as i32, img.h as i32);
    let corner = |c: &Ghost| {
        (
            (c.x - img.hot_x as f32).round() as i32,
            (c.y - img.hot_y as f32).round() as i32,
        )
    };
    let (mut l, mut t, mut r, mut b) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    let mut first = copies.len();
    for (i, c) in copies.iter().enumerate().rev() {
        let (x, y) = corner(c);
        let (nl, nt, nr, nb) = (l.min(x), t.min(y), r.max(x + w), b.max(y + h));
        if nr - nl > cap || nb - nt > cap {
            break;
        }
        (l, t, r, b) = (nl, nt, nr, nb);
        first = i;
    }
    for c in &copies[first..] {
        let alpha = (c.a * strength * 255.0).round().clamp(0.0, 255.0) as u8;
        if alpha == 0 {
            continue;
        }
        let (x, y) = corner(c);
        out.push(Placed {
            x: x - l,
            y: y - t,
            alpha,
        });
    }
    if out.is_empty() {
        return None;
    }
    Some(BoxRect {
        left: l,
        top: t,
        w: r - l,
        h: b - t,
    })
}

/// A premultiplied pixel scaled by `a` (0-256), two channels at a time.
#[inline]
fn scale(px: u32, a: u32) -> u32 {
    let rb = ((px & 0x00FF_00FF) * a >> 8) & 0x00FF_00FF;
    let ag = (((px >> 8) & 0x00FF_00FF) * a) & 0xFF00_FF00;
    rb | ag
}

/// Draws one frame into `dst` (premultiplied BGRA, `stride` pixels a row): the `w` x `h` box cleared, then each copy blended over it
/// ("source over"), in the order given.
pub fn render(
    dst: &mut [u32],
    stride: usize,
    w: usize,
    h: usize,
    img: &CursorImage,
    copies: &[Placed],
) {
    for row in dst.chunks_mut(stride).take(h) {
        let n = w.min(row.len());
        row[..n].fill(0);
    }
    for c in copies {
        // 0-255 to 0-256, so that 255 is the picture as it is
        let a = u32::from(c.alpha) + u32::from(c.alpha >> 7);
        let x0 = c.x.max(0);
        let y0 = c.y.max(0);
        let x1 = (c.x + img.w as i32).min(w as i32);
        let y1 = (c.y + img.h as i32).min(h as i32);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        for y in y0..y1 {
            let src_row = &img.px[(y - c.y) as usize * img.w..][..img.w];
            let dst_row = &mut dst[y as usize * stride..];
            for x in x0..x1 {
                let s = src_row[(x - c.x) as usize];
                if s == 0 {
                    continue;
                }
                let s = scale(s, a);
                let d = &mut dst_row[x as usize];
                *d = s + scale(*d, 256 - (s >> 24));
            }
        }
    }
}

/// The pointer's picture from two drawings of it, one over black and one over white (what DrawIconEx gives for colour, alpha and
/// black-and-white mask pointers alike): the difference between them is the transparency, the drawing over black the premultiplied
/// colour. A pixel that is lighter over black than over white is one the pointer INVERTS (the text cursor, the old black-and-white
/// shapes): it has no colour of its own, and white copies of it would vanish over a white page, so it becomes an opaque mid grey that
/// shows over both.
pub fn from_two_backgrounds(black: &[u32], white: &[u32], out: &mut [u32]) {
    for ((o, &b), &wh) in out.iter_mut().zip(black).zip(white) {
        let ch = |v: u32, s: u32| ((v >> s) & 0xFF) as i32;
        let mut diff = 0;
        let mut inverts = false;
        for s in [0, 8, 16] {
            let d = ch(wh, s) - ch(b, s);
            if d < -32 {
                inverts = true;
            }
            diff = diff.max(d);
        }
        if inverts {
            *o = 0xFF80_8080;
            continue;
        }
        let a = (255 - diff).clamp(0, 255) as u32;
        let c = |s: u32| (ch(b, s) as u32).min(a) << s;
        *o = (a << 24) | c(16) | c(8) | c(0);
    }
}

#[cfg(windows)]
pub use win::{helper_main, restore_if_hidden};

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::io::BufRead;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows::Win32::Graphics::Dwm::DwmFlush;
    use windows::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
        CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush,
        GetMonitorInfoW, GetObjectW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO,
        MonitorFromPoint, MonitorFromWindow, SelectObject,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
        SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::Input::{
        RAWINPUTDEVICE, RIDEV_INPUTSINK, RIDEV_REMOVE, RegisterRawInputDevices,
    };
    use windows::Win32::UI::Shell::{
        QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
        SHQueryUserNotificationState,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, CreateCursor, CreateWindowExW, DI_NORMAL, DefWindowProcW,
        DestroyCursor, DispatchMessageW, DrawIconEx, GetClipCursor, GetCursorInfo,
        GetDesktopWindow, GetForegroundWindow, GetIconInfo, GetMessageW, GetShellWindow,
        GetSystemMetrics, GetWindowRect, HCURSOR, HICON, HWND_MESSAGE, HWND_TOPMOST, ICONINFO, MSG,
        MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, QS_ALLINPUT, RegisterClassExW,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        SPI_SETCURSORS, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SYSTEM_CURSOR_ID, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetSystemCursor, SetWindowPos,
        ShowWindow, SystemParametersInfoW, ULW_ALPHA, UpdateLayeredWindow, WM_INPUT, WM_QUIT,
        WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        IMAGE_CURSOR, LR_LOADFROMFILE, LoadCursorW, LoadImageW,
    };
    use windows::core::{PCWSTR, w};

    use super::*;

    /// The settings the stdin thread last read, packed (see `Params::pack`); the frame loop reads them each frame.
    static PARAMS: AtomicU64 = AtomicU64::new(0);

    // ---- hiding the real pointer (Params::hide) ----
    //
    // While the mouse is very fast the system's pointers are swapped for an invisible one, and put back (Windows' own scheme reloaded)
    // as soon as it slows or stops. A pointer left invisible would be the worst thing this effect could do, so the swap is guarded three
    // ways: a marker file says it is in place (a later start of the helper, or rustyfiles when the helper ends however it ends, puts the
    // pointers back if it finds one); every way out of the helper puts them back; and nothing is swapped before the blur has the current
    // shape's picture (from the invisible one it could not be taken).

    /// The marker of a swap in place: in the user's temp folder, so it is per user and needs no settings.
    fn marker() -> std::path::PathBuf {
        std::env::temp_dir().join("rustyfiles-cursor-blur-hidden")
    }

    /// Windows' pointers as the user's scheme has them (a reload of the scheme, which takes ~20 ms).
    fn reload_cursors() {
        unsafe {
            let _ = SystemParametersInfoW(
                SPI_SETCURSORS,
                0,
                None,
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
        }
    }

    /// Puts the user's pointers back if a swap was left in place (the helper was killed or crashed while hiding). Called when the
    /// helper starts and by rustyfiles each time a helper ends. Leaves the scheme alone otherwise: a reload would also undo pointers
    /// another program swapped in.
    pub fn restore_if_hidden() {
        if marker().exists() {
            reload_cursors();
            let _ = std::fs::remove_file(marker());
        }
    }

    /// The hider thread's wish (`true`: invisible) and its wake-up. The swap and the reload are slow, so they are not done on the frame
    /// loop.
    static HIDE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
    /// The swap is in place now.
    static HIDDEN: AtomicBool = AtomicBool::new(false);

    fn want_hidden(on: bool) {
        let mut w = HIDE.0.lock().unwrap_or_else(|e| e.into_inner());
        if *w != on {
            *w = on;
            HIDE.1.notify_one();
        }
    }

    fn hider() {
        // Every standard pointer, the busy ones too (32514 wait, 32650 working in the background): the mod left those animated two alone,
        // and with them the real busy pointer stayed beside the blur and did not grow when shaken (the user, 2026-12-13). The reload that
        // puts the pointers back loads the animated ones as well.
        const IDS: [u32; 17] = [
            32512, 32513, 32514, 32515, 32516, 32631, 32642, 32643, 32644, 32645, 32646, 32648,
            32649, 32650, 32651, 32671, 32672,
        ];
        // a 32 x 32 pointer whose AND mask keeps the screen and whose XOR mask adds nothing: invisible
        let and = [0xFFu8; 128];
        let xor = [0u8; 128];
        let mut on = false;
        loop {
            let want = {
                let mut w = HIDE.0.lock().unwrap_or_else(|e| e.into_inner());
                while *w == on {
                    w = HIDE.1.wait(w).unwrap_or_else(|e| e.into_inner());
                }
                *w
            };
            if want {
                // the marker first: if the process dies between the swap and the marker, nobody would know to put them back
                if std::fs::write(marker(), b"1").is_err() {
                    // Nothing changed, so the wait above returns at once: without a pause this loop took a whole core for as
                    // long as the temp folder could not be written.
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    continue;
                }
                for id in IDS {
                    unsafe {
                        if let Ok(c) = CreateCursor(
                            None,
                            0,
                            0,
                            32,
                            32,
                            and.as_ptr().cast(),
                            xor.as_ptr().cast(),
                        ) && SetSystemCursor(c, SYSTEM_CURSOR_ID(id)).is_err()
                        {
                            // (on success the system owns it)
                            let _ = DestroyCursor(c);
                        }
                    }
                }
            } else {
                reload_cursors();
                let _ = std::fs::remove_file(marker());
            }
            on = want;
            HIDDEN.store(on, Ordering::Relaxed);
        }
    }

    /// Ends the helper with the user's pointers in place.
    fn exit(code: i32) -> ! {
        restore_if_hidden();
        std::process::exit(code)
    }

    /// How often a running frame loop looks again whether a full-screen program came to the front (not every frame: the questions
    /// cost more than a frame's drawing).
    const PAUSE_CHECK: Duration = Duration::from_millis(500);

    /// A run of frames ends once no mouse input has come for this long (and the trail has faded). Not on the first frame that sees
    /// the pointer where it was: with a 125 Hz mouse on a 144 Hz or faster screen nearly every second frame does, and a run ended there
    /// would start again (forgetting its path) at the next report and never get to show a trail.
    const QUIET: Duration = Duration::from_millis(100);

    /// Runs the helper; the exit code of the process. Ends when stdin closes (the parent is gone or turned the effect off).
    pub fn helper_main() -> i32 {
        PARAMS.store(Params::default().pack(), Ordering::Relaxed);
        // an earlier helper was killed while the pointer was hidden
        restore_if_hidden();
        // Physical pixels on every monitor, so that positions, the pointer's picture and the window agree across mixed scales. (When the
        // exe's manifest says so already this fails, which is fine.)
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let reader = std::thread::Builder::new()
            .name("rf-cursor-blur-in".into())
            .spawn(|| {
                let stdin = std::io::stdin();
                let mut line = String::new();
                let mut lock = stdin.lock();
                loop {
                    line.clear();
                    match lock.read_line(&mut line) {
                        // the parent closed our input (the switch went off) or is gone: end, whatever the frame loop is doing
                        Ok(0) | Err(_) => exit(0),
                        Ok(_) => {
                            let now = Params::unpack(PARAMS.load(Ordering::Relaxed));
                            PARAMS.store(Params::parse(&line, now).pack(), Ordering::Relaxed);
                        }
                    }
                }
            });
        if reader.is_err() {
            return 1;
        }
        if std::thread::Builder::new()
            .name("rf-cursor-blur-hide".into())
            .spawn(hider)
            .is_err()
        {
            return 1;
        }
        let code = match Helper::new() {
            Some(mut h) => h.run(),
            None => 2,
        };
        exit(code)
    }

    struct Helper {
        /// The message-only window Raw Input wakes.
        sink: HWND,
        /// The trail's layered window.
        win: HWND,
        shown: bool,
        trail: Trail,
        copies: Vec<Ghost>,
        placed: Vec<Placed>,
        /// The picture being drawn and the pointer it is of.
        cursor: Option<(isize, CursorImage)>,
        /// Pictures of the shapes seen so far: while the real pointers are invisible a new shape cannot be read, but one seen before
        /// (the text cursor, the hand) is still drawn as itself. At most `MAX_SHAPES`.
        shapes: Vec<(isize, CursorImage)>,
        canvas: Canvas,
        shake: Shake,
        grow: Grow,
        /// The picture of the shape being shaken, taken `.2` times its size (sharper than the small one scaled up), and its pointer.
        big: Option<(isize, CursorImage, f32)>,
        /// `big` at the size of this frame.
        scaled: CursorImage,
    }

    const MAX_SHAPES: usize = 16;

    impl Helper {
        fn new() -> Option<Helper> {
            unsafe {
                let hinst = GetModuleHandleW(None).ok()?;
                let class = w!("rustyfiles.CursorBlur");
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(window_proc),
                    hInstance: hinst.into(),
                    lpszClassName: class,
                    ..Default::default()
                };
                RegisterClassExW(&wc);
                let sink = CreateWindowExW(
                    Default::default(),
                    class,
                    w!(""),
                    Default::default(),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    Some(hinst.into()),
                    None,
                )
                .ok()?;
                // clicks fall through (TRANSPARENT), never takes the focus or a taskbar button, above ordinary windows
                let ex = WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW;
                let win = CreateWindowExW(
                    ex,
                    class,
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                )
                .ok()?;
                let h = Helper {
                    sink,
                    win,
                    shown: false,
                    trail: Trail::default(),
                    copies: Vec::with_capacity(MAX_COPIES),
                    placed: Vec::with_capacity(MAX_COPIES),
                    cursor: None,
                    shapes: Vec::new(),
                    canvas: Canvas::default(),
                    shake: Shake::default(),
                    grow: Grow::default(),
                    big: None,
                    scaled: CursorImage::default(),
                };
                h.listen(true).then_some(h)
            }
        }

        /// Raw Input from the mouse to the sink window, also while another program is in front (INPUTSINK); `false` takes it away.
        fn listen(&self, on: bool) -> bool {
            let dev = RAWINPUTDEVICE {
                usUsagePage: 0x01, // generic desktop
                usUsage: 0x02,     // mouse
                dwFlags: if on { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
                hwndTarget: if on { self.sink } else { HWND::default() },
            };
            unsafe { RegisterRawInputDevices(&[dev], size_of::<RAWINPUTDEVICE>() as u32).is_ok() }
        }

        fn run(&mut self) -> i32 {
            loop {
                // idle: asleep until the mouse moves
                let mut msg = MSG::default();
                let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if r.0 <= 0 {
                    return 0;
                }
                unsafe { DispatchMessageW(&msg) };
                if msg.message != WM_INPUT {
                    continue;
                }
                if paused() {
                    self.wait_out_pause();
                    continue;
                }
                if self.frames() == Stop::Quit {
                    return 0;
                }
            }
        }

        /// A full-screen program is in front: no Raw Input meanwhile (a game's mouse would wake us a thousand times a second for
        /// nothing), a look twice a second whether it is still there.
        fn wait_out_pause(&mut self) {
            self.hide();
            self.listen(false);
            loop {
                unsafe {
                    MsgWaitForMultipleObjects(
                        None,
                        false,
                        PAUSE_CHECK.as_millis() as u32,
                        QS_ALLINPUT,
                    )
                };
                if drain().0 == Stop::Quit {
                    exit(0);
                }
                if !paused() {
                    break;
                }
            }
            self.listen(true);
        }

        /// The frame loop of one run of movement: until the trail has faded and no mouse input has come for `QUIET`.
        fn frames(&mut self) -> Stop {
            // (a run starts only after `QUIET` without input, or after a pause: the last path is from long ago)
            self.trail.reset();
            self.shake.reset();
            unsafe {
                let _ = SetWindowPos(
                    self.win,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            let mut last_check = Instant::now();
            let mut last = Instant::now();
            // the last mouse input (the first: the one that woke us)
            let mut last_input = Instant::now();
            loop {
                if last_check.elapsed() >= PAUSE_CHECK {
                    last_check = Instant::now();
                    if paused() {
                        self.hide();
                        return Stop::Idle;
                    }
                }
                let p = Params::unpack(PARAMS.load(Ordering::Relaxed));
                let mut ci = CURSORINFO {
                    cbSize: size_of::<CURSORINFO>() as u32,
                    ..Default::default()
                };
                let now = Instant::now();
                let dt = now.duration_since(last).as_secs_f32();
                last = now;
                if unsafe { GetCursorInfo(&mut ci) }.is_err()
                    || (ci.flags.0 & CURSOR_SHOWING.0) == 0
                    || ci.hCursor.is_invalid()
                {
                    // Hidden pointer (typing, a game in a window): nothing to copy. The loop stays while the mouse moves (a game's mouse
                    // would otherwise wake the idle wait a thousand times a second) and sleeps when it stops.
                    self.hide();
                    self.trail.reset();
                    if last_input.elapsed() >= QUIET {
                        return Stop::Idle;
                    }
                } else {
                    let pos = (ci.ptScreenPos.x, ci.ptScreenPos.y);
                    let dpi = monitor_dpi(ci.ptScreenPos);
                    let fast = self.trail.step(
                        pos,
                        dt,
                        threshold_px_per_s(f32::from(p.min_speed), dpi),
                        p.length,
                    );
                    let shaking = p.shake && self.shake.step(pos, dt, dpi);
                    let scale = self.grow.step(dt, shaking);
                    if self.grow.active() {
                        // Shaken: the real pointer hidden and drawn big in its place, until it has shrunk back. The big picture is taken
                        // while the real pointer still shows (from the invisible one it could not be).
                        if !HIDDEN.load(Ordering::Relaxed)
                            && self
                                .big
                                .as_ref()
                                .is_none_or(|(k, _, _)| *k != ci.hCursor.0 as isize)
                        {
                            self.big = big_picture(ci.hCursor)
                                .map(|(img, k)| (ci.hCursor.0 as isize, img, k));
                        }
                        want_hidden(self.big.is_some());
                        if !(HIDDEN.load(Ordering::Relaxed) && self.draw_big(pos, scale)) {
                            self.hide_window();
                        }
                        self.finish_frame();
                        match drain() {
                            (Stop::Quit, _) => return Stop::Quit,
                            (_, n) if n > 0 => last_input = Instant::now(),
                            _ => {}
                        }
                        continue;
                    }
                    // Hidden only while a blur of this very shape is drawn (`ready`), so the pointer never disappears; a hidden pointer
                    // always gets its blur, whatever the start speed.
                    let hide = p.blur
                        && p.hide
                        && p.opacity > 0
                        // (once hidden, the shape's handle may read differently; the picture drawn is the last real one)
                        && (HIDDEN.load(Ordering::Relaxed) || self.ready(ci.hCursor))
                        && self.trail.hide_wanted(HIDDEN.load(Ordering::Relaxed), threshold_px_per_s(f32::from(p.hide_speed), dpi));
                    want_hidden(hide);
                    let draw = p.blur && (fast || hide) && p.opacity > 0;
                    if !(draw && self.draw(ci.hCursor, dpi, p)) {
                        want_hidden(false);
                        self.hide();
                        if !self.trail.visible() && last_input.elapsed() >= QUIET {
                            return Stop::Idle;
                        }
                    }
                }
                if !self.shown {
                    want_hidden(false);
                }
                self.finish_frame();
                let (stop, n) = drain();
                if stop == Stop::Quit {
                    return Stop::Quit;
                }
                if n > 0 {
                    last_input = Instant::now();
                }
            }
        }

        /// Waits for the screen's next refresh: one frame a refresh. A DwmFlush that fails (no composition) must not make a busy loop.
        fn finish_frame(&self) {
            if unsafe { DwmFlush() }.is_err() {
                std::thread::sleep(Duration::from_millis(8));
            }
        }

        /// The shaken pointer, `scale` times its size, solid, its hotspot at `pos`.
        fn draw_big(&mut self, pos: (i32, i32), scale: f32) -> bool {
            let Some((_, big, k)) = &self.big else {
                return false;
            };
            resample(big, scale / k, &mut self.scaled);
            self.copies.clear();
            self.copies.push(Ghost {
                x: pos.0 as f32,
                y: pos.1 as f32,
                a: 1.0,
            });
            let Some(rect) = layout(&self.copies, &self.scaled, MAX_BOX, 1.0, &mut self.placed)
            else {
                return false;
            };
            let Some(stride) = self.canvas.fit(rect.w, rect.h) else {
                return false;
            };
            render(
                self.canvas.pixels(),
                stride,
                rect.w as usize,
                rect.h as usize,
                &self.scaled,
                &self.placed,
            );
            self.present(rect)
        }

        /// Whether the blur has the picture of this shape (and may hide the real pointer).
        fn ready(&self, cursor: HCURSOR) -> bool {
            self.cursor
                .as_ref()
                .is_some_and(|(k, _)| *k == cursor.0 as isize)
        }

        fn draw(&mut self, cursor: HCURSOR, dpi: u32, p: Params) -> bool {
            let key = cursor.0 as isize;
            if self.cursor.as_ref().is_none_or(|(k, _)| *k != key) {
                // a new shape (or the first): read its picture once, not every frame. One that reads as nothing is our own invisible
                // pointer (a shape first seen while hiding): the last picture goes on being drawn.
                if let Some(i) = self.shapes.iter().position(|(k, _)| *k == key) {
                    let (k, img) = self.shapes.swap_remove(i);
                    if let Some(old) = self.cursor.replace((k, img)) {
                        self.shapes.push(old);
                    }
                } else if let Some(img) =
                    capture(cursor).filter(|img| img.px.iter().any(|&px| px >> 24 != 0))
                {
                    if let Some(old) = self.cursor.replace((key, img)) {
                        if self.shapes.len() >= MAX_SHAPES {
                            self.shapes.remove(0);
                        }
                        self.shapes.push(old);
                    }
                }
            }
            let Some((_, img)) = &self.cursor else {
                return false;
            };
            // Dense copies whose strength follows their age (Trail::copies). Two looks were turned down on 2026-12-13: a copy each 6 px
            // fading evenly ("other pointers following this one"), and very faint copies each 1.5 px over 150 ms (a smear, "not blur").
            // One copy covers about 10 px of travel at 100 % (a 32 px pointer's shape), more on scaled screens.
            let cover = 10.0 * dpi as f32 / 96.0;
            let window = f32::from(p.length) / 1000.0;
            let peak = f32::from(p.opacity) / 100.0 * self.trail.fade();
            // While the real pointer is hidden the trail's head is stronger (HEAD_STRENGTH, fading into the blur), so the pointer is the
            // brightest end of the blur. At the plain 50 % the pointer could not be seen while fast; a solid pointer drawn on top was
            // tried and read as a pointer sitting inside the blur (the user, 2026-12-13, who chose this). Only once the swap is in place
            // (HIDDEN, not the wish): beside a real pointer still showing, a strong head would be a second pointer.
            let head = if HIDDEN.load(Ordering::Relaxed) {
                HEAD_STRENGTH * self.trail.fade()
            } else {
                0.0
            };
            self.trail
                .copies(window, cover, peak, head, MAX_COPIES, &mut self.copies);
            let strength = 1.0;
            let Some(rect) = layout(&self.copies, img, MAX_BOX, strength, &mut self.placed) else {
                return false;
            };
            let Some(stride) = self.canvas.fit(rect.w, rect.h) else {
                return false;
            };
            let buf = self.canvas.pixels();
            render(
                buf,
                stride,
                rect.w as usize,
                rect.h as usize,
                img,
                &self.placed,
            );
            self.present(rect)
        }

        /// Shows what the canvas holds in the trail's window, at `rect` on the screen.
        fn present(&mut self, rect: BoxRect) -> bool {
            unsafe {
                let _ = GdiFlush();
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let dst = POINT {
                    x: rect.left,
                    y: rect.top,
                };
                let size = SIZE {
                    cx: rect.w,
                    cy: rect.h,
                };
                let src = POINT { x: 0, y: 0 };
                if UpdateLayeredWindow(
                    self.win,
                    None,
                    Some(&dst),
                    Some(&size),
                    Some(self.canvas.dc),
                    Some(&src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
                .is_err()
                {
                    return false;
                }
                if !self.shown {
                    let _ = ShowWindow(self.win, SW_SHOWNOACTIVATE);
                    self.shown = true;
                }
            }
            true
        }

        fn hide(&mut self) {
            want_hidden(false);
            self.hide_window();
        }

        /// Takes the trail's window off the screen (the real pointer's state is left as it is).
        fn hide_window(&mut self) {
            if self.shown {
                unsafe {
                    let _ = ShowWindow(self.win, SW_HIDE);
                }
                self.shown = false;
            }
        }
    }

    /// Both windows only need what Windows does by itself (for WM_INPUT that is freeing the input's data).
    unsafe extern "system" fn window_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(h, m, w, l) }
    }

    #[derive(PartialEq)]
    enum Stop {
        Idle,
        Quit,
    }

    /// Hands every waiting message to its window (Raw Input's included: DefWindowProc frees what each WM_INPUT holds); how many of
    /// them were mouse input.
    fn drain() -> (Stop, usize) {
        let mut msg = MSG::default();
        let mut inputs = 0;
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                return (Stop::Quit, inputs);
            }
            inputs += usize::from(msg.message == WM_INPUT);
            unsafe { DispatchMessageW(&msg) };
        }
        (Stop::Idle, inputs)
    }

    fn monitor_dpi(pt: POINT) -> u32 {
        let (mut x, mut y) = (96, 96);
        unsafe {
            let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_err() {
                return 96;
            }
        }
        x
    }

    /// No trail now: a full-screen game or video, a presentation (Windows' own answer), or a program that covers its monitor and has
    /// hidden or caught the pointer (a borderless game, which Windows does not report as full screen).
    fn paused() -> bool {
        if let Ok(state) = unsafe { SHQueryUserNotificationState() }
            && (state == QUNS_BUSY
                || state == QUNS_RUNNING_D3D_FULL_SCREEN
                || state == QUNS_PRESENTATION_MODE)
        {
            return true;
        }
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_invalid() || fg == GetShellWindow() || fg == GetDesktopWindow() {
                return false;
            }
            let mut wr = RECT::default();
            if GetWindowRect(fg, &mut wr).is_err() {
                return false;
            }
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool()
            {
                return false;
            }
            let m = mi.rcMonitor;
            let covers = wr.left <= m.left
                && wr.top <= m.top
                && wr.right >= m.right
                && wr.bottom >= m.bottom;
            if !covers {
                return false;
            }
            let mut ci = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            let hidden = GetCursorInfo(&mut ci).is_ok() && (ci.flags.0 & CURSOR_SHOWING.0) == 0;
            let mut clip = RECT::default();
            let clipped = GetClipCursor(&mut clip).is_ok() && {
                let (vx, vy) = (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                );
                let (vw, vh) = (
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                );
                clip.left > vx || clip.top > vy || clip.right < vx + vw || clip.bottom < vy + vh
            };
            hidden || clipped
        }
    }

    /// A 32-bit top-down DIB section selected into its own memory DC.
    struct Dib {
        dc: HDC,
        bmp: HBITMAP,
        old: HGDIOBJ,
        bits: *mut u32,
        w: i32,
        h: i32,
    }

    impl Dib {
        fn new(w: i32, h: i32) -> Option<Dib> {
            unsafe {
                let dc = CreateCompatibleDC(None);
                if dc.is_invalid() {
                    return None;
                }
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w,
                        biHeight: -h,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits: *mut c_void = std::ptr::null_mut();
                let Ok(bmp) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                else {
                    let _ = DeleteDC(dc);
                    return None;
                };
                if bits.is_null() {
                    let _ = DeleteObject(HGDIOBJ(bmp.0));
                    let _ = DeleteDC(dc);
                    return None;
                }
                let old = SelectObject(dc, HGDIOBJ(bmp.0));
                Some(Dib {
                    dc,
                    bmp,
                    old,
                    bits: bits.cast(),
                    w,
                    h,
                })
            }
        }

        fn pixels(&mut self) -> &mut [u32] {
            unsafe { std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize) }
        }
    }

    impl Drop for Dib {
        fn drop(&mut self) {
            unsafe {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(HGDIOBJ(self.bmp.0));
                let _ = DeleteDC(self.dc);
            }
        }
    }

    /// The drawing buffer of the trail's window: grows (in 128 px steps, up to `MAX_BOX`) when a box does not fit, never shrinks, so
    /// frames reuse it.
    #[derive(Default)]
    struct Canvas {
        dib: Option<Dib>,
        dc: HDC,
    }

    impl Canvas {
        /// Room for a `w` x `h` box; the row length in pixels.
        fn fit(&mut self, w: i32, h: i32) -> Option<usize> {
            let fits = self.dib.as_ref().is_some_and(|d| d.w >= w && d.h >= h);
            if !fits {
                let round = |v: i32| ((v + 127) / 128 * 128).min(MAX_BOX);
                let (ow, oh) = self.dib.as_ref().map_or((0, 0), |d| (d.w, d.h));
                self.dib = None;
                self.dib = Dib::new(round(w.max(ow)), round(h.max(oh)));
            }
            let d = self.dib.as_ref()?;
            self.dc = d.dc;
            Some(d.w as usize)
        }

        fn pixels(&mut self) -> &mut [u32] {
            match self.dib.as_mut() {
                Some(d) => d.pixels(),
                None => &mut [],
            }
        }
    }

    /// The pointer's picture as it is drawn now (an animated pointer's current frame), premultiplied, with its hotspot.
    fn capture(cursor: HCURSOR) -> Option<CursorImage> {
        capture_at(cursor, 1).map(|(img, _)| img)
    }

    /// Windows' standard pointers and their names in the user's scheme (`HKCU\Control Panel\Cursors`).
    const SCHEME: [(u16, &str); 17] = [
        (32512, "Arrow"),
        (32513, "IBeam"),
        (32514, "Wait"),
        (32515, "Crosshair"),
        (32516, "UpArrow"),
        (32631, "NWPen"),
        (32642, "SizeNWSE"),
        (32643, "SizeNESW"),
        (32644, "SizeWE"),
        (32645, "SizeNS"),
        (32646, "SizeAll"),
        (32648, "No"),
        (32649, "Hand"),
        (32650, "AppStarting"),
        (32651, "Help"),
        (32671, "Pin"),
        (32672, "Person"),
    ];

    /// The file the user's scheme has for `cursor`, when it is one of Windows' standard pointers (the shared handle every program
    /// gets for it) and the scheme names a file for it.
    fn scheme_file(cursor: HCURSOR) -> Option<String> {
        let (_, name) = SCHEME.iter().find(|(id, _)| {
            unsafe { LoadCursorW(None, PCWSTR(usize::from(*id) as *const u16)) }
                .is_ok_and(|c| c == cursor)
        })?;
        crate::bench::reg_string(HKEY_CURRENT_USER, r"Control Panel\Cursors", name)
            .filter(|p| !p.trim().is_empty())
    }

    /// The shaken pointer's picture at its full grown size, and how many times the pointer's own size it is. Windows has no vector
    /// pointers, but a pointer file holds several sizes (the Windows scheme's: 32 to 128 px), so the file of the user's scheme is loaded
    /// again at the grown size: the 128 px image drawn down to 112 is sharp where the 32 px one scaled up was soft (the user asked for
    /// it "vector", 2026-12-13). A pointer of a program's own, or one with no file, is drawn four times its size by Windows instead.
    fn big_picture(cursor: HCURSOR) -> Option<(CursorImage, f32)> {
        let seen = |img: &CursorImage| img.px.iter().any(|&px| px >> 24 != 0);
        let (w, _, _, _) = icon_info(cursor)?;
        let size = ((w as f32 * SHAKE_SCALE).round() as i32).clamp(1, 256);
        if let Some(path) = scheme_file(cursor) {
            let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
            if let Ok(h) = unsafe {
                LoadImageW(
                    None,
                    PCWSTR(wide.as_ptr()),
                    IMAGE_CURSOR,
                    size,
                    size,
                    LR_LOADFROMFILE,
                )
            } {
                let big = HCURSOR(h.0);
                let got = capture_at(big, 1);
                unsafe {
                    let _ = DestroyCursor(big);
                }
                if let Some((img, _)) = got.filter(|(img, _)| seen(img)) {
                    return Some((img, size as f32 / w as f32));
                }
            }
        }
        capture_at(cursor, 4)
            .filter(|(img, _)| seen(img))
            .map(|(img, k)| (img, k as f32))
    }

    /// A pointer's size (its colour bitmap's, or for a black-and-white one half its mask's: the AND and XOR halves stacked) and
    /// hotspot.
    fn icon_info(cursor: HCURSOR) -> Option<(i32, i32, i32, i32)> {
        unsafe {
            let mut ii = ICONINFO::default();
            GetIconInfo(HICON(cursor.0), &mut ii).ok()?;
            let size_of_bmp = |b: HBITMAP| {
                let mut bm = BITMAP::default();
                (!b.is_invalid()
                    && GetObjectW(
                        HGDIOBJ(b.0),
                        size_of::<BITMAP>() as i32,
                        Some((&mut bm as *mut BITMAP).cast()),
                    ) != 0)
                    .then_some((bm.bmWidth, bm.bmHeight))
            };
            let size = size_of_bmp(ii.hbmColor)
                .or_else(|| size_of_bmp(ii.hbmMask).map(|(w, h)| (w, h / 2)));
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
            }
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
            }
            let (w, h) = size?;
            Some((w, h, ii.xHotspot as i32, ii.yHotspot as i32))
        }
    }

    /// The pointer's picture drawn `k` times its size (fewer if that would pass 256 px, the most Windows draws a pointer at: the
    /// factor used is given back). Windows draws it from the biggest image the pointer has, so a big one is sharper than a small one
    /// scaled up.
    fn capture_at(cursor: HCURSOR, k: i32) -> Option<(CursorImage, i32)> {
        unsafe {
            let icon = HICON(cursor.0);
            let (w, h, hot_x, hot_y) = icon_info(cursor)?;
            // (the largest pointer Windows offers is 256 px)
            let (w, h) = (w.clamp(1, 256), h.clamp(1, 256));
            let k = k.clamp(1, 256 / w.max(h));
            let (w, h) = (w * k, h * k);
            let mut black = Dib::new(w, h)?;
            let mut white = Dib::new(w, h)?;
            black.pixels().fill(0xFF00_0000);
            white.pixels().fill(0xFFFF_FFFF);
            DrawIconEx(black.dc, 0, 0, icon, w, h, 0, None, DI_NORMAL).ok()?;
            DrawIconEx(white.dc, 0, 0, icon, w, h, 0, None, DI_NORMAL).ok()?;
            let _ = GdiFlush();
            let mut px = vec![0u32; (w * h) as usize];
            from_two_backgrounds(black.pixels(), white.pixels(), &mut px);
            Some((
                CursorImage {
                    w: w as usize,
                    h: h as usize,
                    hot_x: hot_x * k,
                    hot_y: hot_y * k,
                    px,
                }
                .cropped(),
                k,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_line_round_trips() {
        let p = Params {
            opacity: 70,
            length: 140,
            min_speed: 40,
            hide: false,
            hide_speed: 50,
            blur: true,
            shake: true,
        };
        assert_eq!(
            p.line(),
            "opacity=70 length=140 minspeed=40 hide=0 hidespeed=50 blur=1 shake=1"
        );
        assert_eq!(Params::parse(&p.line(), Params::default()), p);
    }

    #[test]
    fn params_parse_clamps_and_ignores_unknown() {
        let base = Params::default();
        assert_eq!(Params::parse("", base), base);
        assert_eq!(
            Params::parse("opacity=500 length=1 minspeed=900", base),
            Params {
                opacity: 100,
                length: MIN_LENGTH,
                min_speed: 200,
                ..base
            }
        );
        assert_eq!(Params::parse("length=999", base).length, MAX_LENGTH);
        // a newer parent's extra word and a broken number leave the rest alone
        assert_eq!(
            Params::parse("colour=red opacity=abc length=8\r\n", base),
            Params {
                length: MIN_LENGTH,
                ..base
            }
        );
        assert_eq!(Params::parse("opacity=0", base).opacity, 0);
    }

    #[test]
    fn params_pack_round_trips() {
        let p = Params {
            opacity: 100,
            length: 32,
            min_speed: 200,
            hide: true,
            hide_speed: 120,
            blur: false,
            shake: true,
        };
        assert_eq!(Params::unpack(p.pack()), p);
    }

    #[test]
    fn threshold_follows_dpi() {
        // 29 cm/s at 100 %: about 1096 px/s; twice that at 200 %
        let t = threshold_px_per_s(29.0, 96);
        assert!((t - 1096.0).abs() < 1.0, "{t}");
        assert!((threshold_px_per_s(29.0, 192) - 2.0 * t).abs() < 0.01);
        assert_eq!(threshold_px_per_s(0.0, 96), 0.0);
    }

    #[test]
    fn slow_movement_draws_nothing() {
        let mut t = Trail::default();
        let thr = threshold_px_per_s(29.0, 96);
        // 10 px a frame at 60 Hz = 600 px/s, under the start speed
        for i in 0..20 {
            assert!(!t.step((i * 10, 0), 1.0 / 60.0, thr, 160), "frame {i}");
        }
    }

    #[test]
    fn fast_movement_draws_then_fades_when_stopped() {
        let mut t = Trail::default();
        let thr = threshold_px_per_s(29.0, 96);
        assert!(
            !t.step((0, 0), 1.0 / 60.0, thr, 160),
            "no speed on the first frame"
        );
        // 40 px a frame at 60 Hz = 2400 px/s
        for i in 1..6 {
            assert!(t.step((i * 40, 0), 1.0 / 60.0, thr, 160));
        }
        assert_eq!(t.fade(), 1.0);
        // stopped: the trail shrinks and fades within `length` (160 ms: under 10 frames at 60 Hz), then the loop may sleep
        let mut frames = 0;
        while t.step((200, 0), 1.0 / 60.0, thr, 160) {
            frames += 1;
            assert!(frames <= 10);
        }
        assert!(t.still() && !t.visible());
    }

    /// A 125 Hz mouse on a 300 Hz screen: the pointer moves on one frame of three. The frames between reports must neither read as a
    /// stop nor make a report's step look three times as fast.
    #[test]
    fn frames_between_reports_neither_stop_nor_speed_up_the_trail() {
        let thr = threshold_px_per_s(29.0, 96);
        let dt = 1.0 / 300.0;
        // 16 px each 10 ms = 1600 px/s, over the start speed: the trail shows and stays at full strength between reports
        let mut t = Trail::default();
        let mut shown = 0;
        for f in 0..60 {
            if t.step(((f / 3) * 16, 0), dt, thr, 160) {
                shown += 1;
                assert_eq!(t.fade(), 1.0, "frame {f}");
            }
        }
        assert!(shown > 50, "{shown}");
        // 8 px each 10 ms = 800 px/s, under it: nothing, although one frame's time would make each step 2400 px/s
        let mut t = Trail::default();
        for f in 0..60 {
            assert!(!t.step(((f / 3) * 8, 0), dt, thr, 160), "frame {f}");
        }
    }

    #[test]
    fn trail_keeps_the_last_length_milliseconds() {
        let mut t = Trail::default();
        for i in 0..50 {
            t.step((i * 100, 0), 1.0 / 60.0, 0.0, 67);
        }
        // 67 ms = 4 frames back at 60 Hz: 400 px of path
        assert!((t.arc() - 400.0).abs() < 0.01, "{}", t.arc());
        // the same time on a 300 Hz screen is as long a path for the same hand speed
        let mut t = Trail::default();
        for i in 0..250 {
            t.step((i * 20, 0), 1.0 / 300.0, 0.0, 67);
        }
        assert!((t.arc() - 400.0).abs() < 0.01, "{}", t.arc());
    }

    #[test]
    fn copies_are_capped_and_strongest_behind_the_pointer() {
        // 1000 px in 10 frames of 1/600 s: 17 ms of path, inside a 25 ms window
        let mut t = Trail::default();
        for i in 0..11 {
            t.step((i * 100, 0), 1.0 / 600.0, 0.0, 25);
        }
        let mut out = Vec::new();
        t.copies(0.025, 10.0, 0.5, 0.0, MAX_COPIES, &mut out);
        assert!(
            !out.is_empty() && out.len() <= 2 * MAX_COPIES,
            "{}",
            out.len()
        );
        // oldest first: the far end first, the newest (next to the pointer at 1000) last and on top
        assert!(out.windows(2).all(|w| w[0].x <= w[1].x));
        let newest = out.last().unwrap();
        assert!(
            newest.x > 980.0 && (newest.a - 0.5).abs() < 0.01,
            "{newest:?}"
        );
        // 1 - age²: still most of the strength a third of the window back (x = 500 is 8 of 25 ms)
        let mid = out.iter().find(|g| g.x >= 500.0).unwrap();
        assert!(mid.a > 0.4, "{mid:?}");
        // dense copies on a short trail are each faint, so that together they come to the opacity and no more
        let mut t = Trail::default();
        t.step((0, 0), 1.0 / 600.0, 0.0, 25);
        t.step((30, 0), 1.0 / 600.0, 0.0, 25);
        t.copies(0.025, 10.0, 0.5, 0.0, MAX_COPIES, &mut out);
        assert_eq!(out.len(), 30);
        let n = out.last().unwrap().a;
        assert!((n - (1.0 - 0.5f32.powf(0.1))).abs() < 0.01, "{n}");
        // with the pointer hidden the head is stronger, and fades into the plain blur
        let mut t = Trail::default();
        for i in 0..11 {
            t.step((i * 100, 0), 1.0 / 600.0, 0.0, 25);
        }
        t.copies(0.025, 10.0, 0.5, HEAD_STRENGTH, MAX_COPIES, &mut out);
        let newest = out.last().unwrap();
        assert!((newest.a - HEAD_STRENGTH).abs() < 0.01, "{newest:?}");
        let mid = out.iter().find(|g| g.x >= 500.0).unwrap();
        assert!(mid.a > 0.4 && mid.a < 0.6, "{mid:?}");
        let mut t = Trail::default();
        t.step((0, 0), 1.0 / 600.0, 0.0, 25);
        t.step((30, 0), 1.0 / 600.0, 0.0, 25);
        // nothing older than the window (0.1 ms of a 1.7 ms step: the last 1.8 px of it)
        t.copies(0.000_1, 10.0, 0.5, 0.0, MAX_COPIES, &mut out);
        assert!(out.iter().all(|g| g.x > 28.0));
    }

    #[test]
    fn strength_is_full_at_the_pointer_and_falls_to_the_tail() {
        assert_eq!(strength_at(0.0), 1.0);
        assert!((strength_at(0.5) - 0.75).abs() < 1e-6);
        assert_eq!(strength_at(1.0), 0.0);
        assert_eq!(strength_at(2.0), 0.0);
    }

    #[test]
    fn the_pointer_hides_when_fast_and_comes_back_when_slow_or_still() {
        let thr = 1000.0;
        let mut t = Trail::default();
        // 10 ms steps, a 25 ms trail: the speed is over the last 20 ms
        let mut at = |t: &mut Trail, x: i32| t.step((x, 0), 0.01, 0.0, 25);
        at(&mut t, 0);
        at(&mut t, 20); // 2000 px/s
        assert!(t.hide_wanted(false, thr));
        at(&mut t, 32); // 32 px in 20 ms: 1600
        at(&mut t, 40); // 20 px in 20 ms: 1000, not over the line, but over half of it
        assert!(!t.hide_wanted(false, thr) && t.hide_wanted(true, thr));
        at(&mut t, 44); // 600: stays hidden
        assert!(t.hide_wanted(true, thr));
        at(&mut t, 46); // 300: back
        assert!(!t.hide_wanted(true, thr));
        // fast, then still for longer than a report's gap: back
        at(&mut t, 90);
        assert!(t.hide_wanted(true, thr));
        t.step((90, 0), 0.04, 0.0, 25);
        assert!(!t.hide_wanted(true, thr));
    }

    #[test]
    fn one_uneven_report_does_not_flip_the_pointer() {
        // a steady 800 px/s sweep whose reports come 4 ms and 16 ms apart in turn: each move alone reads 400 or 1600 px/s
        let thr = 1000.0;
        let mut t = Trail::default();
        let (mut x, mut flips, mut hidden) = (0.0f32, 0, false);
        for i in 0..40 {
            let dt = if i % 2 == 0 { 0.004 } else { 0.016 };
            x += 800.0 * dt;
            t.step((x as i32, 0), dt, 0.0, 25);
            let h = t.hide_wanted(hidden, thr);
            flips += usize::from(i > 4 && h != hidden);
            hidden = h;
        }
        assert_eq!(flips, 0);
    }

    #[test]
    fn a_quick_shake_is_found_and_a_fling_or_slow_wander_is_not() {
        // 100 px legs, 50 ms each, back and forth: a shake by the sixth turn
        let mut s = Shake::default();
        let mut found = None;
        for f in 0..60 {
            let leg = (f / 5) as i32;
            let into = (f % 5) as i32 * 20;
            let x = if leg % 2 == 0 { into } else { 100 - into };
            if s.step((x, 0), 0.01, 96) && found.is_none() {
                found = Some(f);
            }
        }
        assert!(found.is_some_and(|f| f < 40), "{found:?}");
        // the same stopped after four turns (a quick wiggle): not a shake
        let mut s = Shake::default();
        assert!((0..25).all(|f| {
            let (leg, into) = ((f / 5) as i32, (f % 5) as i32 * 20);
            !s.step((if leg % 2 == 0 { into } else { 100 - into }, 0), 0.01, 96)
        }));
        // the same with 45 px legs, which set it off before: not a shake now
        let mut s = Shake::default();
        assert!((0..40).all(|f| {
            let (leg, into) = ((f / 5) as i32, (f % 5) as i32 * 9);
            !s.step((if leg % 2 == 0 { into } else { 45 - into }, 0), 0.01, 96)
        }));
        // one long fling: no turns
        let mut s = Shake::default();
        assert!((0..60).all(|f| !s.step((f * 30, 0), 0.01, 96)));
        // to and fro slowly (60 px legs of 0.5 s): turns, but slow legs
        let mut s = Shake::default();
        assert!((0..400).all(|f| {
            let leg = f / 50;
            let into = (f % 50) * 60 / 50;
            !s.step((if leg % 2 == 0 { into } else { 60 - into }, 0), 0.01, 96)
        }));
        // short wiggles (10 px): not a shake
        let mut s = Shake::default();
        assert!((0..100).all(|f| !s.step(
            (
                if (f / 2) % 2 == 0 {
                    (f % 2) * 5
                } else {
                    10 - (f % 2) * 5
                },
                0
            ),
            0.01,
            96
        )));
    }

    #[test]
    fn the_pointer_springs_up_holds_and_springs_back() {
        let mut g = Grow::default();
        assert!(!g.active());
        // springs up past the size, then settles on it
        let peak = (0..50).map(|_| g.step(0.01, true)).fold(0.0, f32::max);
        assert!(
            peak > SHAKE_SCALE + 0.1 && peak < SHAKE_SCALE + 0.5,
            "{peak}"
        );
        assert!((g.step(0.01, true) - SHAKE_SCALE).abs() < 0.02);
        // held a moment after the shaking
        assert!((g.step(0.2, false) - SHAKE_SCALE).abs() < 0.02);
        // springs back, dipping under its size, and comes to rest at it
        let low = (0..150)
            .map(|_| g.step(0.01, false))
            .fold(f32::MAX, f32::min);
        assert!(low < 0.95 && low > 0.6, "{low}");
        assert_eq!(g.step(0.01, false), 1.0);
        assert!(!g.active());
        // a slow frame does not throw it off
        let mut g = Grow::default();
        let v = g.step(0.1, true);
        assert!(v.is_finite() && v > 1.0 && v < SHAKE_SCALE + 1.0, "{v}");
    }

    #[test]
    fn resample_scales_size_hotspot_and_keeps_colours() {
        let mut src = img(4, 4, 0xFF20_4060);
        src.hot_x = 1;
        src.hot_y = 2;
        let mut out = CursorImage::default();
        resample(&src, 2.5, &mut out);
        assert_eq!((out.w, out.h, out.hot_x, out.hot_y), (10, 10, 3, 5));
        assert!(out.px.iter().all(|&p| p == 0xFF20_4060));
        resample(&src, 0.5, &mut out);
        assert_eq!((out.w, out.h), (2, 2));
    }

    #[test]
    fn the_picture_is_cut_to_its_visible_shape() {
        let mut i = img(32, 32, 0);
        for y in 4..23 {
            for x in 2..14 {
                i.px[y * 32 + x] = 0xFF00_0000;
            }
        }
        assert!(img(8, 8, 0).visible().is_none());
        let mut i = i;
        i.hot_x = 3;
        i.hot_y = 5;
        let c = i.cropped();
        assert_eq!((c.w, c.h, c.hot_x, c.hot_y), (12, 19, 1, 1));
        assert!(c.px.iter().all(|&p| p == 0xFF00_0000));
    }

    fn img(w: usize, h: usize, px: u32) -> CursorImage {
        CursorImage {
            w,
            h,
            hot_x: 0,
            hot_y: 0,
            px: vec![px; w * h],
        }
    }

    #[test]
    fn layout_boxes_the_copies_with_negative_coordinates() {
        let i = CursorImage {
            hot_x: 2,
            hot_y: 3,
            ..img(32, 32, 0xFF00_0000)
        };
        let copies = [
            Ghost {
                x: -100.0,
                y: -50.0,
                a: 0.5,
            },
            Ghost {
                x: -20.0,
                y: 10.0,
                a: 1.0,
            },
        ];
        let mut out = Vec::new();
        let r = layout(&copies, &i, MAX_BOX, 1.0, &mut out).unwrap();
        assert_eq!(
            r,
            BoxRect {
                left: -102,
                top: -53,
                w: 112,
                h: 92
            }
        );
        assert_eq!(
            out,
            vec![
                Placed {
                    x: 0,
                    y: 0,
                    alpha: 128
                },
                Placed {
                    x: 80,
                    y: 60,
                    alpha: 255
                }
            ]
        );
    }

    #[test]
    fn layout_drops_the_far_copies_to_stay_within_the_cap() {
        let i = img(32, 32, 0xFF00_0000);
        let copies: Vec<Ghost> = (0..16)
            .map(|k| Ghost {
                x: k as f32 * 200.0,
                y: 0.0,
                a: 1.0,
            })
            .collect();
        let mut out = Vec::new();
        let r = layout(&copies, &i, MAX_BOX, 1.0, &mut out).unwrap();
        assert!(r.w <= MAX_BOX && r.h <= MAX_BOX);
        // the newest (the last ones) are kept: 2200 to 3000 plus the pointer's 32 px is 832 wide; 2000 would make it 1032
        assert_eq!(out.len(), 5);
        assert_eq!(r.left, 2200);
        assert!(
            layout(&copies, &i, MAX_BOX, 0.0, &mut out).is_none(),
            "nothing at zero strength"
        );
    }

    #[test]
    fn blend_scales_and_composites() {
        // a white opaque 2x2 pointer at half alpha over a cleared box
        let i = img(2, 2, 0xFFFF_FFFF);
        let mut dst = vec![0xDEAD_BEEFu32; 4 * 3];
        render(
            &mut dst,
            4,
            3,
            3,
            &i,
            &[Placed {
                x: 1,
                y: 1,
                alpha: 128,
            }],
        );
        assert_eq!(dst[0], 0, "cleared");
        assert_eq!(dst[3], 0xDEAD_BEEF, "outside the box (stride) untouched");
        let p = dst[4 + 1];
        assert_eq!(p >> 24, 128);
        assert_eq!((p >> 16) & 0xFF, 128);
        // full alpha over that: opaque white
        render(
            &mut dst,
            4,
            3,
            3,
            &i,
            &[
                Placed {
                    x: 1,
                    y: 1,
                    alpha: 128,
                },
                Placed {
                    x: 1,
                    y: 1,
                    alpha: 255,
                },
            ],
        );
        assert_eq!(dst[4 + 1], 0xFFFF_FFFF);
        // clipped at the box's edges, no panic
        render(
            &mut dst,
            4,
            3,
            3,
            &i,
            &[
                Placed {
                    x: -1,
                    y: -1,
                    alpha: 255,
                },
                Placed {
                    x: 2,
                    y: 2,
                    alpha: 255,
                },
            ],
        );
        assert_eq!(dst[0], 0xFFFF_FFFF);
        assert_eq!(dst[4 * 2 + 2], 0xFFFF_FFFF);
    }

    #[test]
    fn blend_stays_premultiplied() {
        // half-transparent red twice over nothing: alpha 0x80 then 0x80 + 0x80 * (1 - 0x80/0x100) = 0xC0, red the same, nothing spills
        // into the next channel
        let i = img(1, 1, 0x8080_0000);
        let mut dst = vec![0u32; 1];
        render(
            &mut dst,
            1,
            1,
            1,
            &i,
            &[
                Placed {
                    x: 0,
                    y: 0,
                    alpha: 255,
                },
                Placed {
                    x: 0,
                    y: 0,
                    alpha: 255,
                },
            ],
        );
        assert_eq!(dst[0], 0xC0C0_0000);
    }

    #[test]
    fn two_backgrounds_give_alpha_colour_and_inverted_grey() {
        let black = [
            0xFF00_0000,
            0xFF00_0000,
            0xFFFF_FFFF,
            0xFF40_0000,
            0xFFFF_FFFF,
        ];
        let white = [
            0xFFFF_FFFF,
            0xFF00_0000,
            0xFFFF_FFFF,
            0xFFBF_7F7F,
            0xFF00_0000,
        ];
        let mut out = [0u32; 5];
        from_two_backgrounds(&black, &white, &mut out);
        assert_eq!(out[0], 0, "transparent");
        assert_eq!(out[1], 0xFF00_0000, "opaque black");
        assert_eq!(out[2], 0xFFFF_FFFF, "opaque white");
        // half-transparent red: 0x80 alpha, red 0x40 premultiplied
        assert_eq!(out[3], 0x8040_0000);
        assert_eq!(out[4], 0xFF80_8080, "inverting pixel");
    }
}
