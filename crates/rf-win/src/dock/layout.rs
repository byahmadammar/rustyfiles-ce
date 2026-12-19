//! Where the three islands go. Pure arithmetic: a work area (device px) and a scale in, three rectangles out.
//!
//! All the design numbers are logical px and are scaled by the monitor's DPI only here, with one rounding rule (round half up per
//! number, never per sum), so the same inputs give the same rectangles on every machine and a test can pin them.
//!
//! THE `scale` OF EVERY FUNCTION HERE IS THE DOCK UNIT: device px per design number, which is the monitor's DPI scale times the dock's
//! size factor (`size::unit`). At the default size the factor is 1.0 and the unit is the DPI scale itself, so the numbers below are
//! the dock the way it always was; the size setting multiplies every length of the dock by passing a different unit, nothing else.

pub use rf_shellguard::tbwork::DockEdge;

/// A rectangle in device px, `right` and `bottom` exclusive (the same shape as Win32's `RECT`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn from_xywh(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        }
    }

    pub const fn width(&self) -> i32 {
        self.right - self.left
    }

    pub const fn height(&self) -> i32 {
        self.bottom - self.top
    }

    /// Whether `self` covers every pixel of `other` (an empty `other` is covered by anything that is not itself inverted).
    pub const fn covers(&self, other: &Rect) -> bool {
        self.left <= other.left
            && self.top <= other.top
            && self.right >= other.right
            && self.bottom >= other.bottom
    }

    pub const fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

/// Convert between screen coordinates and the dock's along-edge/inward axes.
/// The right edge's along-edge coordinate is screen Y. This conversion is its own inverse.
pub fn edge_axes(rect: Rect, edge: DockEdge) -> Rect {
    match edge {
        DockEdge::Bottom => rect,
        DockEdge::Right => Rect::new(rect.top, rect.left, rect.bottom, rect.right),
    }
}

/// Distance of every island's bottom edge from the bottom of the work area, logical px. The same room is kept above the middle island
/// (`RESERVED_HEIGHT`), so this is both gaps a maximized window's user sees: under the dock and between the dock and the window.
/// (10, then 6, until a user asked twice for less room above and below the dock.)
pub const MARGIN_BOTTOM: f32 = 4.0;
/// Distance of the left and the right island from the work area's left and right edge, logical px.
pub const MARGIN_SIDE: f32 = 12.0;
/// The least gap kept between two neighbouring islands, logical px (the middle island gives way when the screen is too narrow).
pub const MIN_GAP: f32 = 8.0;
/// The middle island (the dock).
pub const MIDDLE_HEIGHT: f32 = 72.0;
/// The left and the right island.
pub const SIDE_HEIGHT: f32 = 48.0;
/// Corner radius of every island (a capsule for the 48 px ones).
/// The islands' corner radius in logical px when nothing else is chosen.
pub const DEFAULT_RADIUS: f32 = 24.0;

static RADIUS_BITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x41C0_0000); // 24.0

/// The islands' corner radius in logical px: Settings > Dock > Corner roundness (issue 463), 24 unless chosen.
pub fn radius() -> f32 {
    f32::from_bits(RADIUS_BITS.load(std::sync::atomic::Ordering::Relaxed))
}

/// Sets the islands' corner radius (logical px, 0 to 32).
pub fn set_radius(r: f32) {
    RADIUS_BITS.store(
        r.clamp(0.0, 32.0).to_bits(),
        std::sync::atomic::Ordering::Relaxed,
    );
}
/// An icon at rest, the padding inside the middle island and the gap between two items of it, logical px.
pub const ICON_REST: f32 = 44.0;
pub const DOCK_PADDING: f32 = 12.0;
pub const ICON_GAP: f32 = 10.0;
/// Width of the thin separator in the middle island.
pub const SEPARATOR_WIDTH: f32 = 1.0;
/// What the application desktop toolbar reserves above the bottom of the work area: the middle island's height and a margin above
/// it as big as the one below it, so a maximised window does not touch the dock. Logical px.
pub const RESERVED_HEIGHT: f32 = MIDDLE_HEIGHT + 2.0 * MARGIN_BOTTOM;

/// Room kept around every island's glass inside its window, logical px: the glass's anti aliased edge and the pixel the window region
/// keeps beyond it must lie inside the window, and nothing more. This is all a window has by default, because of what the region does
/// (see `hit`): the system shows nothing of a window outside its region, so room for a shadow would be paid for and never seen.
pub const EDGE_MARGIN: f32 = 4.0;
/// The middle island's room above its glass: an icon grown 1.55 times and standing 12 px above the island's bottom reaches 8 px over
/// the glass's top edge, and the region keeps a pixel beyond the icon.
pub const HEADROOM: f32 = 12.0;
/// The middle island's WINDOW room above its glass, which is more than [`HEADROOM`] (what counts as near the dock or on it stays that):
/// the biggest grown icon stands a line (13 px) higher when the names are shown under the icons, reaching 21.2 px over the glass, and
/// a start bounces it 10 px more. With only `HEADROOM` the bounce of a hovered icon hit the window's top edge and was cut there
/// (issue 190), and a grown icon with names did not fit at all. 21.2 + 10, the region's pixel and a little over.
pub const WINDOW_HEADROOM: f32 = 34.0;

/// The middle island's window room above its glass, logical px, with or without the shadow's margin.
pub fn window_headroom(shadow: bool) -> f32 {
    if shadow {
        SHADOW_MARGIN.max(WINDOW_HEADROOM)
    } else {
        WINDOW_HEADROOM
    }
}
/// Room around every glass when the dock's shadow is switched on (`shadow_on`): the shadow falls 4 px down and up to 22 px out, and a
/// little over. It also holds the middle island's headroom.
pub const SHADOW_MARGIN: f32 = 28.0;
/// What the middle island's window keeps beyond its side margin on each side, for the glass widening while icons grow, logical px.
/// `magnify::the_widest_the_glass_ever_gets_fits_the_reserve` keeps it honest.
pub const MIDDLE_RESERVE: f32 = 40.0;
/// The space between Start and the apps when the two are centred together, logical px, unless the user chose another (issue 971): the
/// least gap and the middle island's whole reserve, so the glass widens on that side as much as on the other.
pub const LEFT_CENTRE_SPACE: f32 = MIN_GAP + MIDDLE_RESERVE;

/// Whether the dock draws its soft shadow (`RUSTYFILES_DOCK_SHADOW=1`; off otherwise). WHY AN EXPERIMENT AND NOT A SETTING: the
/// islands' windows have a window region so that the pointer passes through what is not the island's, and Windows' documentation
/// says the region is where the system permits drawing; the shadow lies outside the region by design (a shadow that took clicks
/// would be a dead band over the taskbar and over the windows above the dock). So the shadow is expected to be clipped away, and this
/// switch lets the first live run see whether it is. It decides the windows' margins (`placements`) and the glass's shadow.
pub fn shadow_on() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("RUSTYFILES_DOCK_SHADOW").is_ok_and(|v| v == "1"))
}

/// Logical px to device px.
pub fn px(logical: f32, scale: f32) -> i32 {
    (logical * scale).round() as i32
}

/// The logical widths of the three islands' contents (what the app measured or computed): see [`middle_width`] for the middle one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Widths {
    pub left: f32,
    pub middle: f32,
    pub right: f32,
}

/// The three islands' rectangles, device px, screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Islands {
    pub left: Rect,
    pub middle: Rect,
    pub right: Rect,
}

/// The rectangles for a work area. All three bottoms are `MARGIN_BOTTOM` above the work area's bottom; the left island sits
/// `MARGIN_SIDE` from the work area's left edge, the right one the same from the right edge, the middle one is centred on the work
/// area. When the three do not fit (a narrow screen, a long search field) the middle one is squeezed (its width shrinks and it is
/// shifted off the centre as far as needed) so that `MIN_GAP` stays between neighbours; the side ones are never squeezed. The
/// middle island's width is never negative.
pub fn islands(work: Rect, scale: f32, widths: Widths) -> Islands {
    islands_with(work, scale, widths, SIDE_HEIGHT)
}

/// The side islands' height for the setting "Yan adalar Dock kadar y�ksek olsun" (`side_tall`): the middle island's, or their own.
/// It is the height of their glass AT REST with the dock at its full height; while the dock is thin a tall side island is as low as
/// the middle one (`thin::glass_height_px`, the app lowers the glass inside the window that this height made).
pub fn side_height(tall: bool) -> f32 {
    if tall { MIDDLE_HEIGHT } else { SIDE_HEIGHT }
}

/// [`islands`] with side islands `side_height` units high (see [`side_height`]). Nothing else moves: the bottoms stay on one line, the
/// widths and the gaps are the same, so a taller side island only reaches higher.
pub fn islands_with(work: Rect, scale: f32, widths: Widths, side_height: f32) -> Islands {
    let bottom = work.bottom - px(MARGIN_BOTTOM, scale);
    let (lw, mw, rw) = (
        px(widths.left, scale).max(0),
        px(widths.middle, scale).max(0),
        px(widths.right, scale).max(0),
    );
    let (sh, mh) = (px(side_height, scale), px(MIDDLE_HEIGHT, scale));
    let side = px(MARGIN_SIDE, scale);
    let gap = px(MIN_GAP, scale);

    let left = Rect::from_xywh(work.left + side, bottom - sh, lw, sh);
    let right = Rect::from_xywh(work.right - side - rw, bottom - sh, rw, sh);

    let room_l = left.right + gap;
    let room_r = right.left - gap;
    let room = (room_r - room_l).max(0);
    let w = mw.min(room);
    let centred = work.left + (work.width() - w) / 2;
    let x = centred.clamp(room_l, (room_r - w).max(room_l));
    let middle = Rect::from_xywh(x, bottom - mh, w, mh);
    Islands {
        left,
        middle,
        right,
    }
}

fn islands_sized_cross(
    work: Rect,
    scale: f32,
    side_scale: f32,
    widths: Widths,
    side_tall: bool,
    side_base: f32,
    apps_left: bool,
    left_centred: Option<f32>,
) -> Islands {
    let bottom = work.bottom - px(MARGIN_BOTTOM, scale);
    let (lw, mw, rw) = (
        px(widths.left, side_scale).max(0),
        px(widths.middle, scale).max(0),
        px(widths.right, side_scale).max(0),
    );
    let mh = px(MIDDLE_HEIGHT, scale);
    let own_sh = px(side_base, side_scale);
    let sh = if side_tall { own_sh.max(mh) } else { own_sh };
    let side = px(MARGIN_SIDE, scale);
    let gap = px(MIN_GAP, scale);

    let left = Rect::from_xywh(work.left + side, bottom - sh, lw, sh);
    let right = Rect::from_xywh(work.right - side - rw, bottom - sh, rw, sh);

    let room_l = left.right + gap;
    let room_r = right.left - gap;
    let room = (room_r - room_l).max(0);
    let w = mw.min(room);
    let centred = work.left + (work.width() - w) / 2;
    // The apps beside Start and search, as Windows 10 had them (issue 2004). Not right against the left island: the glass widens on
    // both sides while the icons grow under the pointer (`growth_room` takes the smaller side), so it keeps the room its window
    // reserves for that, as far as the screen allows; a centred island has it on both sides anyway.
    let x = if apps_left {
        room_l + px(MIDDLE_RESERVE, scale).min((room_r - w - room_l).max(0))
    } else {
        centred.clamp(room_l, (room_r - w).max(room_l))
    };
    // Start and search right before the apps, the two centred together as one group, as Windows 11 has them (issue 971), with the
    // space between them that the user chose, never less than the least gap. The default (`LEFT_CENTRE_SPACE`) keeps the room the
    // glass widens into while the icons grow (as the apps on the left do); a smaller space leaves the icons less of it, because
    // `growth_room` takes the smaller side. As far as the screen allows: on a screen too narrow to centre the group the left island
    // stays at its usual margin and the apps give way as they always do.
    let (left, x) = if let Some(space) = left_centred.filter(|_| !apps_left) {
        let extra = px((space - MIN_GAP).max(0.0), scale).min((room_r - room_l - w).max(0));
        let group = lw + gap + extra + w;
        let start = (work.left + (work.width() - group) / 2)
            .clamp(left.left, (room_r - group).max(left.left));
        (
            Rect::from_xywh(start, left.top, lw, sh),
            start + lw + gap + extra,
        )
    } else {
        (left, x)
    };
    let middle = Rect::from_xywh(x, bottom - mh, w, mh);
    Islands {
        left,
        middle,
        right,
    }
}

/// [`islands_with`] with an independent dock unit `side_scale` for the left and right islands.
///
/// The middle island, baseline, outer side margins and neighbour gaps keep `scale`; the left and right islands scale their widths
/// and heights by `side_scale`. When `side_tall` is true, side islands are at least as tall as the middle island
/// (`px(MIDDLE_HEIGHT, scale)`) while never shrinking below their own scaled height (`px(SIDE_HEIGHT, side_scale)`). When
/// `side_scale == scale`, this matches [`islands_with`] pixel for pixel.
pub fn islands_sized(
    work: Rect,
    scale: f32,
    side_scale: f32,
    widths: Widths,
    side_tall: bool,
) -> Islands {
    islands_sized_cross(
        work,
        scale,
        side_scale,
        widths,
        side_tall,
        SIDE_HEIGHT,
        false,
        None,
    )
}

/// Place the three islands along an edge. Widths are lengths along that edge.
pub fn islands_on_edge(
    work: Rect,
    scale: f32,
    widths: Widths,
    side_height: f32,
    edge: DockEdge,
) -> Islands {
    let layout = islands_with(edge_axes(work, edge), scale, widths, side_height);
    Islands {
        left: edge_axes(layout.left, edge),
        middle: edge_axes(layout.middle, edge),
        right: edge_axes(layout.right, edge),
    }
}

/// Place the three islands along an edge with an independent dock unit `side_scale` for the side islands.
/// On `DockEdge::Right` with `side_tall`, side islands keep their own scaled column width (`px(MIDDLE_HEIGHT, side_scale)`) so
/// vertical content like the clock never gets squeezed into a narrow `SIDE_HEIGHT` column when `side_scale > scale`.
/// `apps_left`: the middle island stands right beside the left one instead of in the middle of the edge (the bottom edge only; issue 2004).
/// `left_centred`: the left island stands this many design units before the middle one and the two are centred together (the bottom
/// edge only, and not with `apps_left`, which already puts the two side by side; issue 971). `None`: the left island at the edge.
pub fn islands_sized_on_edge(
    work: Rect,
    scale: f32,
    side_scale: f32,
    widths: Widths,
    side_tall: bool,
    edge: DockEdge,
    apps_left: bool,
    left_centred: Option<f32>,
) -> Islands {
    let side_base = if edge == DockEdge::Right && side_tall {
        MIDDLE_HEIGHT
    } else {
        SIDE_HEIGHT
    };
    // A vertical dock's side columns are as wide as their OWN size makes them, not at least the middle island: smaller side islands
    // kept the dock's width and only their text got smaller (cheyckit on Discord, 2026-12-13).
    let at_least_middle = side_tall && edge != DockEdge::Right;
    let bottom = edge == DockEdge::Bottom;
    let layout = islands_sized_cross(
        edge_axes(work, edge),
        scale,
        side_scale,
        widths,
        at_least_middle,
        side_base,
        apps_left && bottom,
        left_centred.filter(|_| bottom),
    );
    Islands {
        left: edge_axes(layout.left, edge),
        middle: edge_axes(layout.middle, edge),
        right: edge_axes(layout.right, edge),
    }
}

/// An island's window and the glass inside it, device px, screen coordinates. The window is bigger than the glass: the margin holds the
/// shadow and, for the middle island, what grows out of the glass and the room for it to widen. The margin is transparent and lets
/// the pointer through (see `hit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub window: Rect,
    /// The glass at rest: exactly the rectangle `islands` gave.
    pub glass: Rect,
}

impl Placement {
    /// Distances from the window's edges to the glass: left, top, right, bottom.
    pub fn margins(&self) -> [i32; 4] {
        [
            self.glass.left - self.window.left,
            self.glass.top - self.window.top,
            self.window.right - self.glass.right,
            self.window.bottom - self.glass.bottom,
        ]
    }

    /// The glass in the window's own coordinates: x, y, w, h.
    pub fn glass_in_window(&self) -> [f32; 4] {
        let [l, t, ..] = self.margins();
        [
            l as f32,
            t as f32,
            self.glass.width() as f32,
            self.glass.height() as f32,
        ]
    }
}

/// The three windows with their glass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placements {
    pub left: Placement,
    pub middle: Placement,
    pub right: Placement,
}

/// Grows `glass` by `margin` on every side but keeps it inside `monitor` (a margin that would stick out of the screen holds nothing
/// that could be seen, and a window must not reach into the neighbouring monitor).
fn inflate_within(
    glass: Rect,
    left: i32,
    right: i32,
    top: i32,
    bottom: i32,
    monitor: Rect,
) -> Rect {
    Rect {
        left: (glass.left - left).max(monitor.left.min(glass.left)),
        top: (glass.top - top).max(monitor.top.min(glass.top)),
        right: (glass.right + right).min(monitor.right.max(glass.right)),
        bottom: (glass.bottom + bottom).min(monitor.bottom.max(glass.bottom)),
    }
}

/// The windows for these glass rectangles: every glass keeps `EDGE_MARGIN` around it (`SHADOW_MARGIN` with `shadow`; less where the
/// screen ends), the middle one `HEADROOM` above it for the icons that grow out of it and `MIDDLE_RESERVE` more on the left and the
/// right. The glass stays exactly where `islands` put it, so the gaps, the bottom margin and the band the toolbar reserves are
/// untouched: only the windows are bigger.
pub fn placements(islands: &Islands, monitor: Rect, scale: f32, shadow: bool) -> Placements {
    let edge = px(if shadow { SHADOW_MARGIN } else { EDGE_MARGIN }, scale);
    let (head, reserve) = (
        px(window_headroom(shadow), scale),
        px(MIDDLE_RESERVE, scale),
    );
    let make = |glass: Rect, side: i32, top: i32| Placement {
        window: inflate_within(glass, side, side, top, edge, monitor),
        glass,
    };
    Placements {
        left: make(islands.left, edge, edge),
        middle: make(islands.middle, edge + reserve, head),
        right: make(islands.right, edge, edge),
    }
}

/// On the right edge, transparent headroom extends inward while the widening room runs vertically.
pub fn placements_on_edge(
    islands: &Islands,
    monitor: Rect,
    scale: f32,
    shadow: bool,
    edge: DockEdge,
) -> Placements {
    let logical = Islands {
        left: edge_axes(islands.left, edge),
        middle: edge_axes(islands.middle, edge),
        right: edge_axes(islands.right, edge),
    };
    let p = placements(&logical, edge_axes(monitor, edge), scale, shadow);
    let physical = |p: Placement| Placement {
        window: edge_axes(p.window, edge),
        glass: edge_axes(p.glass, edge),
    };
    Placements {
        left: physical(p.left),
        middle: physical(p.middle),
        right: physical(p.right),
    }
}

/// How far the middle island's glass may widen on each side, device px: what its window reserves, and what the neighbouring islands
/// leave (their least gap is kept), never negative.
pub fn growth_room(islands: &Islands, scale: f32) -> i32 {
    let reserve = px(MIDDLE_RESERVE, scale);
    let gap = px(MIN_GAP, scale);
    let (to_left, to_right) = (
        islands.middle.left - (islands.left.right + gap),
        (islands.right.left - gap) - islands.middle.right,
    );
    reserve.min(to_left).min(to_right).max(0)
}

pub fn growth_room_on_edge(islands: &Islands, scale: f32, edge: DockEdge) -> i32 {
    growth_room(
        &Islands {
            left: edge_axes(islands.left, edge),
            middle: edge_axes(islands.middle, edge),
            right: edge_axes(islands.right, edge),
        },
        scale,
    )
}

/// The width of the middle island for these item sizes (logical px, icons only, in order) and this many thin separators: the
/// padding on both sides, the items and a gap between every two neighbouring items (separators are items).
pub fn middle_width(icon_sizes: &[f32], separators: usize) -> f32 {
    let items = icon_sizes.len() + separators;
    if items == 0 {
        return 2.0 * DOCK_PADDING;
    }
    2.0 * DOCK_PADDING
        + icon_sizes.iter().sum::<f32>()
        + separators as f32 * SEPARATOR_WIDTH
        + (items - 1) as f32 * ICON_GAP
}

/// The band the application desktop toolbar asks for, device px thick.
pub fn reserved_thickness(scale: f32) -> i32 {
    px(RESERVED_HEIGHT, scale)
}

/// The area the islands are placed in: the primary monitor's work area with the band our own toolbar took out of it put back (the
/// islands float inside that band, so they must not be placed relative to the work area it left, or they would climb a band's
/// height up the screen and then again at every re-registration). `band` is the rectangle the toolbar reserved, if it did.
pub fn placement_area(work: Rect, band: Option<Rect>, monitor: Rect) -> Rect {
    match band {
        Some(b) if b.bottom > work.bottom && b.bottom <= monitor.bottom => Rect {
            bottom: b.bottom,
            ..work
        },
        _ => work,
    }
}

pub fn placement_area_on_edge(
    work: Rect,
    band: Option<Rect>,
    monitor: Rect,
    edge: DockEdge,
) -> Rect {
    edge_axes(
        placement_area(
            edge_axes(work, edge),
            band.map(|b| edge_axes(b, edge)),
            edge_axes(monitor, edge),
        ),
        edge,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: Widths = Widths {
        left: 330.0,
        middle: 600.0,
        right: 280.0,
    };

    #[test]
    fn bottom_apps_can_start_next_to_the_left_island() {
        // (issue 2004; after vtinev's test in pull request 2021)
        for width in [1920, 900] {
            let work = Rect::from_xywh(-1920, 0, width, 1080);
            let place =
                |edge, left| islands_sized_on_edge(work, 1.25, 1.0, W, false, edge, left, None);
            let centred = place(DockEdge::Bottom, false);
            let aligned = place(DockEdge::Bottom, true);
            assert_eq!(aligned.left, centred.left);
            assert_eq!(aligned.right, centred.right);
            assert_eq!(aligned.middle.width(), centred.middle.width());
            assert!(aligned.middle.right <= aligned.right.left - px(MIN_GAP, 1.25));
            if width == 1920 {
                assert!(aligned.middle.left < centred.middle.left);
                // the room the glass widens into while the icons grow is kept on the left side too
                assert_eq!(
                    aligned.middle.left,
                    aligned.left.right + px(MIN_GAP, 1.25) + px(MIDDLE_RESERVE, 1.25)
                );
                assert_eq!(growth_room(&aligned, 1.25), px(MIDDLE_RESERVE, 1.25));
            } else {
                // a narrow screen: the island takes what is left, never over its neighbours
                assert!(aligned.middle.left >= aligned.left.right + px(MIN_GAP, 1.25));
            }
            assert_eq!(place(DockEdge::Right, true), place(DockEdge::Right, false));
        }
    }

    #[test]
    fn start_and_the_apps_can_be_centred_together() {
        // (issue 971)
        for width in [1920, 900] {
            let work = Rect::from_xywh(-1920, 0, width, 1080);
            let place = |edge, apps_left, centred_left| {
                islands_sized_on_edge(work, 1.25, 1.0, W, false, edge, apps_left, centred_left)
            };
            let usual = place(DockEdge::Bottom, false, None);
            let moved = place(DockEdge::Bottom, false, Some(LEFT_CENTRE_SPACE));
            // the right island stays, every island keeps its size and height, and nothing comes closer than the least gap
            assert_eq!(moved.right, usual.right);
            assert_eq!(
                (moved.left.width(), moved.left.top, moved.left.bottom),
                (usual.left.width(), usual.left.top, usual.left.bottom)
            );
            assert_eq!(moved.middle.width(), usual.middle.width());
            assert_eq!(
                (moved.middle.top, moved.middle.bottom),
                (usual.middle.top, usual.middle.bottom)
            );
            assert!(moved.left.left >= work.left + px(MARGIN_SIDE, 1.25));
            assert!(moved.left.right + px(MIN_GAP, 1.25) <= moved.middle.left);
            assert!(moved.middle.right + px(MIN_GAP, 1.25) <= moved.right.left);
            if width == 1920 {
                // Start right before the apps, keeping the room the glass widens into while the icons grow
                assert_eq!(
                    moved.left.right,
                    moved.middle.left - px(MIN_GAP, 1.25) - px(MIDDLE_RESERVE, 1.25)
                );
                assert_eq!(growth_room(&moved, 1.25), px(MIDDLE_RESERVE, 1.25));
                // and the two centred together on the screen
                assert!(
                    ((moved.left.left + moved.middle.right) - (work.left + work.right)).abs() <= 1
                );
            } else {
                // a narrow screen: no room to centre anything, so the Dock is laid out as usual
                assert_eq!(moved, usual);
            }
            // no effect on the right edge, and the apps on the left already stand beside the left island
            assert_eq!(
                place(DockEdge::Right, false, Some(LEFT_CENTRE_SPACE)),
                place(DockEdge::Right, false, None)
            );
            assert_eq!(
                place(DockEdge::Bottom, true, Some(LEFT_CENTRE_SPACE)),
                place(DockEdge::Bottom, true, None)
            );
        }
    }

    #[test]
    fn the_space_between_start_and_the_apps_is_the_chosen_one() {
        // (issue 971: "their gap should be just 20px")
        let work = Rect::from_xywh(-1920, 0, 1920, 1080);
        let place = |space| {
            islands_sized_on_edge(
                work,
                1.25,
                1.0,
                W,
                false,
                DockEdge::Bottom,
                false,
                Some(space),
            )
        };
        let close = place(20.0);
        assert_eq!(close.middle.left - close.left.right, px(20.0, 1.25));
        assert!(
            ((close.left.left + close.middle.right) - (work.left + work.right)).abs() <= 1,
            "still centred together"
        );
        // a smaller space leaves the icons less room to grow on that side, and so on both (the smaller side counts)
        assert_eq!(
            growth_room(&close, 1.25),
            px(20.0, 1.25) - px(MIN_GAP, 1.25)
        );
        // never closer than the least gap between two islands
        let closest = place(0.0);
        assert_eq!(closest.middle.left - closest.left.right, px(MIN_GAP, 1.25));
        assert_eq!(growth_room(&closest, 1.25), 0);
    }

    #[test]
    fn right_edge_uses_the_same_geometry_without_overlap_or_coordinate_drift() {
        let work = Rect::new(-1920, 100, 0, 1540);
        let widths = Widths {
            left: 120.0,
            middle: 600.0,
            right: 200.0,
        };
        for scale in [0.85, 1.0, 1.25, 1.5] {
            let i = islands_on_edge(work, scale, widths, SIDE_HEIGHT, DockEdge::Right);
            assert_eq!(i.left.right, -px(MARGIN_BOTTOM, scale));
            assert_eq!(i.middle.right, i.left.right);
            assert_eq!(i.right.right, i.left.right);
            assert_eq!(i.middle.width(), px(MIDDLE_HEIGHT, scale));
            assert!(i.left.bottom + px(MIN_GAP, scale) <= i.middle.top);
            assert!(i.middle.bottom + px(MIN_GAP, scale) <= i.right.top);
            let p = placements_on_edge(&i, work, scale, false, DockEdge::Right);
            assert!(p.middle.window.covers(&i.middle));
            assert!(work.covers(&p.middle.window));
            assert!(p.middle.window.left < i.middle.left);
            assert_eq!(
                edge_axes(edge_axes(i.middle, DockEdge::Right), DockEdge::Right),
                i.middle
            );
            assert_eq!(
                growth_room_on_edge(&i, scale, DockEdge::Right),
                growth_room(
                    &islands_with(edge_axes(work, DockEdge::Right), scale, widths, SIDE_HEIGHT),
                    scale
                )
            );
        }
        let reserve = Rect::new(-80, 100, 0, 1540);
        let usable = Rect::new(-1920, 100, -80, 1540);
        assert_eq!(
            placement_area_on_edge(usable, Some(reserve), work, DockEdge::Right),
            work
        );
    }

    #[test]
    fn bottom_edge_layout_is_exactly_the_existing_layout() {
        let work = Rect::new(-2560, 0, 0, 1440);
        for scale in [1.0, 1.25, 1.5] {
            let old = islands_with(work, scale, W, SIDE_HEIGHT);
            let next = islands_on_edge(work, scale, W, SIDE_HEIGHT, DockEdge::Bottom);
            assert_eq!(next, old);
            assert_eq!(
                placements_on_edge(&next, work, scale, false, DockEdge::Bottom),
                placements(&old, work, scale, false)
            );
            assert_eq!(
                growth_room_on_edge(&next, scale, DockEdge::Bottom),
                growth_room(&old, scale)
            );
        }
    }

    #[test]
    fn rounding_is_per_number() {
        assert_eq!(px(10.0, 1.25), 13); // 12.5 rounds up
        assert_eq!(px(12.0, 1.5), 18);
        assert_eq!(px(72.0, 1.0), 72);
        assert_eq!(px(0.0, 3.0), 0);
    }

    /// The setting for side islands as tall as the dock: they reach as high as the middle one and nothing else moves.
    #[test]
    fn tall_side_islands_reach_as_high_as_the_middle_one_and_nothing_else_moves() {
        assert_eq!(
            (side_height(false), side_height(true)),
            (SIDE_HEIGHT, MIDDLE_HEIGHT)
        );
        for (work, scale) in [
            (Rect::new(0, 0, 1920, 1032), 1.0f32),
            (Rect::new(0, 0, 2560, 1392), 1.25),
            (Rect::new(-1920, 0, 0, 1040), 1.5),
            (Rect::new(0, 0, 1366, 728), 0.9),
        ] {
            let usual = islands(work, scale, W);
            assert_eq!(
                islands_with(work, scale, W, side_height(false)),
                usual,
                "the usual height is the layout as it was"
            );
            let tall = islands_with(work, scale, W, side_height(true));
            assert_eq!(tall.middle, usual.middle);
            for (t, u) in [(tall.left, usual.left), (tall.right, usual.right)] {
                assert_eq!((t.left, t.right, t.bottom), (u.left, u.right, u.bottom));
                assert_eq!(
                    (t.top, t.height()),
                    (tall.middle.top, tall.middle.height()),
                    "one height, one line"
                );
            }
        }
    }

    #[test]
    fn full_hd_at_100_percent() {
        // a 1920x1080 monitor with the Windows taskbar (48 px) visible: the work area ends at 1032
        let work = Rect::new(0, 0, 1920, 1032);
        let i = islands(work, 1.0, W);
        assert_eq!(i.left, Rect::new(12, 1032 - 4 - 48, 12 + 330, 1032 - 4));
        assert_eq!(
            i.right,
            Rect::new(1920 - 12 - 280, 1032 - 4 - 48, 1920 - 12, 1032 - 4)
        );
        assert_eq!(i.middle, Rect::new(660, 1032 - 4 - 72, 1260, 1032 - 4));
        for r in [i.left, i.middle, i.right] {
            assert_eq!(
                r.bottom, 1028,
                "every bottom is 4 px above the work area's bottom"
            );
        }
        assert_eq!(
            (i.left.height(), i.middle.height(), i.right.height()),
            (48, 72, 48)
        );
        // centred
        assert_eq!(i.middle.left + i.middle.right, work.left + work.right);
    }

    #[test]
    fn scales_with_the_dpi_and_follows_an_offset_work_area() {
        // a second work area origin (a monitor to the left of the primary can make others negative; here the work area starts at 100)
        let work = Rect::new(100, 50, 100 + 2880, 50 + 1580);
        let i = islands(work, 1.5, W);
        assert_eq!(i.left.left, 100 + 18);
        assert_eq!(i.left.height(), 72);
        assert_eq!(i.middle.height(), 108);
        assert_eq!(i.right.right, 100 + 2880 - 18);
        assert_eq!(i.middle.bottom, 50 + 1580 - 6);
        assert_eq!(i.left.width(), 495);
        assert_eq!(i.middle.width(), 900);
    }

    #[test]
    fn auto_hide_taskbar_means_the_work_area_is_the_monitor() {
        let i = islands(Rect::new(0, 0, 2560, 1440), 1.0, W);
        assert_eq!(i.middle.bottom, 1436);
    }

    #[test]
    fn a_narrow_screen_squeezes_only_the_middle() {
        let work = Rect::new(0, 0, 1000, 700);
        let i = islands(work, 1.0, W);
        // 12 + 330 + 8 .. 1000 - 12 - 280 - 8 = 350 .. 700: 350 px of room
        assert_eq!(i.left.width(), 330);
        assert_eq!(i.right.width(), 280);
        assert_eq!(i.middle.left, 350);
        assert_eq!(i.middle.right, 700);
        assert!(i.middle.left >= i.left.right + 8 && i.right.left >= i.middle.right + 8);
    }

    #[test]
    fn a_middle_that_cannot_be_centred_is_shifted_not_overlapped() {
        // the left island is much wider than the right one: the centred middle would run into it
        let work = Rect::new(0, 0, 1400, 800);
        let i = islands(
            work,
            1.0,
            Widths {
                left: 700.0,
                middle: 500.0,
                right: 100.0,
            },
        );
        assert!(i.middle.left >= i.left.right + 8, "{i:?}");
        assert!(i.middle.right <= i.right.left - 8, "{i:?}");
        assert_eq!(i.middle.width(), 500);
        // and nothing fits at all: the middle shrinks to nothing rather than going negative
        let tiny = islands(
            Rect::new(0, 0, 500, 300),
            1.0,
            Widths {
                left: 400.0,
                middle: 500.0,
                right: 400.0,
            },
        );
        assert_eq!(tiny.middle.width(), 0);
    }

    #[test]
    fn middle_width_counts_padding_items_and_gaps() {
        assert_eq!(middle_width(&[], 0), 24.0);
        assert_eq!(middle_width(&[44.0], 0), 24.0 + 44.0);
        // three icons, one separator, two more icons: 6 items, 5 gaps
        let sizes = [44.0; 5];
        assert_eq!(middle_width(&sizes, 1), 24.0 + 220.0 + 1.0 + 50.0);
    }

    #[test]
    fn the_band_is_put_back_into_the_placement_area() {
        let monitor = Rect::new(0, 0, 1920, 1080);
        let band = Rect::new(0, 940, 1920, 1032); // we took 92 px above a 48 px taskbar
        let work_after = Rect::new(0, 0, 1920, 940);
        let a = placement_area(work_after, Some(band), monitor);
        assert_eq!(a.bottom, 1032);
        assert_eq!(
            placement_area(Rect::new(0, 0, 1920, 1032), None, monitor).bottom,
            1032
        );
        // a band that does not belong to this work area (stale, below the monitor) is ignored
        assert_eq!(
            placement_area(work_after, Some(Rect::new(0, 990, 1920, 1200)), monitor),
            work_after
        );
        // the work area has not shrunk yet (registered but not applied): nothing to put back
        assert_eq!(
            placement_area(Rect::new(0, 0, 1920, 1032), Some(band), monitor).bottom,
            1032
        );
    }

    #[test]
    fn the_islands_sit_on_the_monitors_bottom_edge_while_the_host_owns_it() {
        // the host hid Explorer's taskbar (48 px strip) and took the edge: its band is the bottom strip of the monitor
        let monitor = Rect::new(0, 0, 2560, 1440);
        let edge = Rect::new(0, 1362, 2560, 1440);
        // the work area still has the hidden taskbar's strip, then the host's own work area, then none at all (dock_reserve off)
        for work in [
            Rect::new(0, 0, 2560, 1392),
            Rect::new(0, 0, 2560, 1362),
            Rect::new(0, 0, 2560, 1314),
        ] {
            assert_eq!(
                placement_area(work, Some(edge), monitor).bottom,
                1440,
                "{work:?}"
            );
        }
        // dock_reserve off: an empty strip at the very bottom; the work area is the monitor or still the strip's
        let none = Rect::new(0, 1440, 2560, 1440);
        assert_eq!(
            placement_area(Rect::new(0, 0, 2560, 1392), Some(none), monitor).bottom,
            1440
        );
        assert_eq!(placement_area(monitor, Some(none), monitor).bottom, 1440);
        // the islands' glass then ends 4 px above the screen's bottom, as it does on a monitor with an auto-hiding taskbar
        let i = islands(
            placement_area(Rect::new(0, 0, 2560, 1392), Some(edge), monitor),
            1.0,
            W,
        );
        assert_eq!(i.middle.bottom, 1436);
    }

    #[test]
    fn reserved_band_is_the_dock_plus_its_margins() {
        assert_eq!(reserved_thickness(1.0), 80);
        assert_eq!(reserved_thickness(2.0), 160);
    }

    const MONITOR: Rect = Rect::new(0, 0, 1920, 1080);

    #[test]
    fn the_glass_stays_exactly_where_it_was_and_only_the_windows_grow() {
        for shadow in [false, true] {
            for (work, scale) in [
                (Rect::new(0, 0, 1920, 1032), 1.0),
                (Rect::new(100, 50, 2980, 1630), 1.5),
                (Rect::new(0, 0, 2560, 1440), 1.0),
            ] {
                let i = islands(work, scale, W);
                let monitor = Rect::new(
                    work.left.min(0),
                    work.top.min(0),
                    work.right,
                    work.bottom + 48,
                );
                let p = placements(&i, monitor, scale, shadow);
                assert_eq!(
                    (p.left.glass, p.middle.glass, p.right.glass),
                    (i.left, i.middle, i.right),
                    "the visible glass is where it always was"
                );
                for pl in [p.left, p.middle, p.right] {
                    assert!(pl.window.covers(&pl.glass));
                    assert_eq!(pl.glass_in_window()[2] as i32, pl.glass.width());
                    let [l, t, r, b] = pl.margins();
                    assert!(l >= 0 && t >= 0 && r >= 0 && b >= 0);
                    assert_eq!(pl.window.width(), l + pl.glass.width() + r);
                }
                // the bottom of every glass is still 10 px above the work area's bottom
                assert_eq!(
                    p.middle.glass.bottom,
                    work.bottom - px(MARGIN_BOTTOM, scale)
                );
            }
        }
    }

    #[test]
    fn the_windows_keep_a_little_room_and_the_middle_one_the_headroom_and_the_widening() {
        let work = Rect::new(0, 0, 1920, 1032);
        let i = islands(work, 1.0, W);
        let p = placements(&i, MONITOR, 1.0, false);
        // the left island is 12 px from the screen's edge: its window stops at the edge, the other sides keep the edge margin
        assert_eq!(p.left.margins(), [4, 4, 4, 4]);
        assert_eq!(p.right.margins(), [4, 4, 4, 4]);
        // the middle: the edge margin and 40 for the widening on each side, 34 above (growing and bouncing icons), 4 below
        assert_eq!(p.middle.margins(), [44, 34, 44, 4]);
        assert_eq!(
            p.middle.window,
            Rect::new(660 - 44, 1028 - 72 - 34, 1260 + 44, 1028 + 4)
        );
        // at 150 % the margins scale like everything else
        let i15 = islands(Rect::new(0, 0, 2880, 1548), 1.5, W);
        let p15 = placements(&i15, Rect::new(0, 0, 2880, 1620), 1.5, false);
        assert_eq!(p15.middle.margins(), [66, 51, 66, 6]);
        // with the shadow switched on every side keeps room for it, the middle one the reserve on top
        let s = placements(&i, MONITOR, 1.0, true);
        assert_eq!(
            s.left.margins(),
            [12, 28, 28, 28],
            "12 px from the screen's edge: the window stops there"
        );
        assert_eq!(s.right.margins(), [28, 28, 12, 28]);
        assert_eq!(s.middle.margins(), [68, 34, 68, 28]);
        // a window with a margin is much smaller than one that holds a shadow: what the default saves
        let area = |r: Rect| r.width() * r.height();
        assert!(
            area(p.left.window) * 2 < area(s.left.window),
            "{} vs {}",
            area(p.left.window),
            area(s.left.window)
        );
    }

    #[test]
    fn a_margin_never_reaches_past_the_monitor() {
        // an auto-hiding taskbar: the work area is the monitor, the glass is 4 px above its bottom
        let monitor = Rect::new(0, 0, 2560, 1440);
        for shadow in [false, true] {
            let p = placements(&islands(monitor, 1.0, W), monitor, 1.0, shadow);
            for pl in [p.left, p.middle, p.right] {
                assert!(monitor.covers(&pl.window), "{pl:?}");
            }
            let want = if shadow { 28 } else { 4 };
            assert_eq!(
                p.middle.margins()[3],
                want.min(4),
                "the margin below is at most the 4 px the glass floats above the screen's edge"
            );
        }
        // a monitor that is not at the origin
        let second = Rect::new(-1920, 0, 0, 1080);
        let q = placements(
            &islands(Rect::new(-1920, 0, 0, 1032), 1.0, W),
            second,
            1.0,
            true,
        );
        assert!(
            second.covers(&q.left.window)
                && second.covers(&q.middle.window)
                && second.covers(&q.right.window)
        );
    }

    #[test]
    fn the_headroom_holds_the_biggest_icon_and_the_reserve_holds_the_widening() {
        // an icon at 1.55 stands 12 px (the baseline) above the island's bottom: how far does it reach over the glass's top edge?
        let over = 12.0 + ICON_REST * 1.55 - MIDDLE_HEIGHT;
        assert!(
            over > 0.0 && over + 1.0 <= HEADROOM,
            "{over} px over the glass (and a pixel of the region's slack), the headroom is {HEADROOM}"
        );
        // the glass's edge and the region's slack fit the edge margin
        const { assert!(EDGE_MARGIN >= 2.0 && HEADROOM <= SHADOW_MARGIN) };
        // the shadow: 4 px down and 22 px of fall-off
        const { assert!(SHADOW_MARGIN >= 4.0 + 22.0) };
    }

    /// Issue 190: the window holds the biggest icon with the names under it AND the first bounce of a start on top, with and without
    /// the shadow (the bounce's height and the label line are the dock view's: 10 and 13).
    #[test]
    fn the_window_holds_a_grown_icon_with_names_bouncing() {
        let over = 12.0 + 13.0 + ICON_REST * 1.55 + 10.0 - MIDDLE_HEIGHT;
        for shadow in [false, true] {
            assert!(
                over + 1.0 <= window_headroom(shadow),
                "{over} px over the glass, the window has {}",
                window_headroom(shadow)
            );
        }
    }

    #[test]
    fn the_glass_widens_only_into_free_room() {
        let i = islands(Rect::new(0, 0, 1920, 1032), 1.0, W);
        assert_eq!(
            growth_room(&i, 1.0),
            40,
            "plenty of room: what the window reserves"
        );
        assert_eq!(
            growth_room(&islands(Rect::new(0, 0, 2880, 1548), 1.5, W), 1.5),
            60,
            "the reserve scales with the monitor"
        );
        // a squeezed middle island has no room to widen
        let tight = islands(Rect::new(0, 0, 1000, 700), 1.0, W);
        assert_eq!(growth_room(&tight, 1.0), 0);
        // a little room is a little growth
        let some = islands(
            Rect::new(0, 0, 1000, 700),
            1.0,
            Widths {
                left: 330.0,
                middle: 280.0,
                right: 280.0,
            },
        );
        let room = growth_room(&some, 1.0);
        assert_eq!(room, 10);
        assert!(
            some.middle.left - room >= some.left.right + 8
                && some.middle.right + room <= some.right.left - 8,
            "never closer than the least gap"
        );
    }

    #[test]
    fn rect_helpers() {
        let r = Rect::from_xywh(10, 20, 30, 40);
        assert_eq!((r.width(), r.height()), (30, 40));
        assert!(r.contains(10, 20) && !r.contains(40, 20) && !r.contains(10, 60));
        assert!(Rect::new(0, 0, 100, 100).covers(&r));
        assert!(!r.covers(&Rect::new(0, 0, 100, 100)));
    }

    #[test]
    fn islands_sized_scales_side_islands_independently_and_matches_when_equal() {
        let work = Rect::new(0, 0, 1920, 1080);
        for edge in [DockEdge::Bottom, DockEdge::Right] {
            for tall in [false, true] {
                assert_eq!(
                    islands_sized_on_edge(work, 1.25, 1.25, W, tall, edge, false, None),
                    islands_on_edge(work, 1.25, W, side_height(tall), edge),
                    "equal scales must match islands_on_edge ({edge:?}, tall={tall})"
                );
            }
        }
        // middle at 75%, side islands at 125%: middle stays 75%, sides grow to 125%, all share the same baseline
        let scaled = islands_sized(work, 0.75, 1.25, W, false);
        let base = islands(work, 0.75, W);
        assert_eq!(scaled.middle.height(), base.middle.height());
        assert_eq!(scaled.middle.width(), base.middle.width());
        assert_eq!(scaled.left.bottom, scaled.middle.bottom);
        assert_eq!(scaled.right.bottom, scaled.middle.bottom);
        assert_eq!(scaled.left.height(), px(SIDE_HEIGHT, 1.25));
        assert_eq!(scaled.left.width(), px(W.left, 1.25));
        assert_eq!(scaled.right.width(), px(W.right, 1.25));
        assert!(
            scaled.left.height() > scaled.middle.height(),
            "125% sides (60 px) exceed 75% middle (54 px)"
        );
        // with side_tall on, side islands never shrink below their own scaled height
        let tall_scaled = islands_sized(work, 0.75, 1.25, W, true);
        assert_eq!(tall_scaled.left.height(), px(SIDE_HEIGHT, 1.25));
        // when middle (100% = 72 px) is taller than side (125% = 60 px), side_tall grows side islands to 72 px
        let tall_grown = islands_sized(work, 1.0, 1.25, W, true);
        assert_eq!(tall_grown.left.height(), px(MIDDLE_HEIGHT, 1.0));
        // right edge (vertical dock): unequal scales align along the right edge without overlap, and enlarged side islands keep full
        // MIDDLE_HEIGHT width in their own scale so vertical content (like the clock) is never squeezed into a narrow 48-unit column
        let right_edge = islands_sized_on_edge(
            work,
            0.75,
            1.25,
            Widths {
                left: 120.0,
                middle: 400.0,
                right: 120.0,
            },
            true,
            DockEdge::Right,
            false,
            None,
        );
        assert_eq!(right_edge.left.right, right_edge.middle.right);
        assert_eq!(right_edge.right.right, right_edge.middle.right);
        assert_eq!(right_edge.left.width(), px(MIDDLE_HEIGHT, 1.25));
        assert_eq!(right_edge.right.width(), px(MIDDLE_HEIGHT, 1.25));
        assert_eq!(right_edge.left.height(), px(120.0, 1.25));
        assert_eq!(right_edge.right.height(), px(120.0, 1.25));
        assert!(right_edge.left.bottom + px(MIN_GAP, 0.75) <= right_edge.middle.top);
        assert!(right_edge.middle.bottom + px(MIN_GAP, 0.75) <= right_edge.right.top);
        // smaller side islands are narrower columns, at their own size, still against the edge
        let right_smaller_sides = islands_sized_on_edge(
            work,
            1.25,
            0.75,
            Widths {
                left: 120.0,
                middle: 400.0,
                right: 120.0,
            },
            true,
            DockEdge::Right,
            false,
            None,
        );
        assert_eq!(right_smaller_sides.left.width(), px(MIDDLE_HEIGHT, 0.75));
        assert_eq!(right_smaller_sides.right.width(), px(MIDDLE_HEIGHT, 0.75));
        assert_eq!(
            right_smaller_sides.left.right,
            right_smaller_sides.middle.right
        );
        // secondary monitor (offset, narrower): side islands scale independently and never overlap the middle
        let secondary = Rect::new(1920, 0, 1920 + 1366, 768);
        let sec = islands_sized(
            secondary,
            0.85,
            1.25,
            Widths {
                left: 260.0,
                middle: 500.0,
                right: 120.0,
            },
            false,
        );
        assert!(sec.left.left >= secondary.left && sec.right.right <= secondary.right);
        assert!(sec.left.right + px(MIN_GAP, 0.85) <= sec.middle.left);
        assert!(sec.middle.right + px(MIN_GAP, 0.85) <= sec.right.left);
    }
}
